//! Built-in SQLite scalar functions, `LIKE` / `GLOB` pattern matcher, and aggregate accumulators
//! ported from `sqlite/src/func.c`.
#![forbid(unsafe_code)]

use std::cell::Cell;
use std::collections::{HashSet, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

thread_local! {
    static TEST_FUNCTIONS_ENABLED: Cell<bool> = const { Cell::new(false) };
}

/// Sets the C testfixture localtime mode for SQL test functions on the calling thread
/// (`SQLITE_TESTCTRL_LOCALTIME_FAULT`, see `date.rs`).
#[doc(hidden)]
pub fn set_test_localtime_fault(mode: i32) -> i32 {
    crate::date::set_localtime_fault(mode)
}

/// RAII guard enabling `testfixture` SQL functions (`randstr`) during `prepare` on connections
/// configured with `enable_test_functions`.
pub struct TestFunctionsScope {
    prev: bool,
}

impl TestFunctionsScope {
    pub fn enter(enabled: bool) -> Self {
        let prev = TEST_FUNCTIONS_ENABLED.with(|c| c.replace(enabled));
        Self { prev }
    }
}

impl Drop for TestFunctionsScope {
    fn drop(&mut self) {
        TEST_FUNCTIONS_ENABLED.with(|c| c.set(self.prev));
    }
}

use sqliters_types::json::{JsonGroupAccum, call_json_function_cached};

/// Calls the built-in JSON function `upper` (json.c), with the parse cache of the statement.
fn call_json(upper: &str, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    match call_json_function_cached(upper, args) {
        Some(r) => r,
        None => Err(SqliteError::new(ErrorCode::Error, format!("no such function: {upper}"))),
    }
}
use sqliters_types::{
    AggregateStepId, Collation, ErrorCode, FunctionFlags, Result, RuntimeValue, SQLITE_SOURCE_ID,
    SQLITE_VERSION, SqliteError, TextEncoding, Value, enforce_result_subtype_contract, extended,
    strip_unsubscribed_subtypes,
};

/// Connection-level execution metadata exposed to SQL functions (`last_insert_rowid()`, `changes()`,
/// and statement-consistent UTC timestamp `stmt_timestamp_ms`).
#[derive(Debug, Clone, Copy, Default)]
pub struct VmRuntimeContext {
    pub last_insert_rowid: i64,
    pub last_changes: u64,
    pub total_changes: u64,
    /// Rows changed by the nested statements of virtual-table modules (the statements a C
    /// module steps on the host connection). Part of `total_changes()`; kept apart from
    /// `total_changes` because C does not take these rows back when the statement that
    /// caused them fails.
    pub nested_changes: u64,
    /// UTC Unix epoch milliseconds captured at the start of statement execution (`sqlite3StmtCurrentTime`).
    pub stmt_timestamp_ms: Option<i64>,
    /// Enables `testfixture` SQL functions (`randstr`, `sqlite/src/test_func.c`).
    pub enable_test_functions: bool,
    /// Text encoding of the database (`sqlite3.enc`): `hex()` and `octet_length()` see the
    /// stored bytes of a TEXT value, which are UTF-16 in a UTF-16 database.
    pub text_encoding: sqliters_types::TextEncoding,
    /// Connection's SQLITE_LIMIT_LENGTH override, if one has been set.
    pub length_limit: Option<i32>,
    /// Connection's SQLITE_LIMIT_LIKE_PATTERN_LENGTH override, if one has been set.
    pub like_pattern_limit: Option<i32>,
    /// Opt-in Unicode case-insensitive `LIKE` (`PRAGMA x_unicode_like = ON`).
    #[cfg(feature = "x-unicode")]
    pub unicode_like: bool,
}

impl VmRuntimeContext {
    pub fn effective_length_limit(&self) -> i32 {
        self.length_limit.unwrap_or(sqliters_types::SQLITE_MAX_LENGTH as i32)
    }

    /// `likeFunc()`: a pattern longer than SQLITE_LIMIT_LIKE_PATTERN_LENGTH bytes (as
    /// `sqlite3_value_bytes()` counts them) is an error, checked before anything else.
    pub fn check_like_pattern(&self, pattern: &Value) -> Result<()> {
        let limit = self
            .like_pattern_limit
            .unwrap_or(sqliters_types::SQLITE_MAX_LIKE_PATTERN_LENGTH as i32);
        let n_pat = match pattern {
            Value::Null => 0,
            Value::Blob(b) => b.len(),
            Value::Text(t) => t.len(),
            Value::Real(r) if r.is_nan() => 0,
            other => other.to_text_lossy().len(),
        };
        if n_pat > usize::try_from(limit).unwrap_or(0) {
            return Err(SqliteError::new(ErrorCode::Error, "LIKE or GLOB pattern too complex"));
        }
        Ok(())
    }

    /// The Variable opcode checks the stored size using the database encoding.
    pub fn check_bound_value_limit(&self, value: &Value, encoding: TextEncoding) -> Result<()> {
        if self.bound_value_exceeds_length_limit(value, encoding) {
            return Err(SqliteError::new(ErrorCode::TooBig, "string or blob too big"));
        }
        Ok(())
    }

    pub fn bound_value_exceeds_length_limit(&self, value: &Value, encoding: TextEncoding) -> bool {
        let Some(limit) = self.length_limit else {
            return false;
        };
        let bytes = match value {
            Value::Text(text) => encoding.encoded_byte_len(text),
            Value::Blob(blob) => blob.len(),
            _ => 0,
        };
        bytes > limit as usize
    }

    /// Returns the statement's frozen UTC timestamp in Unix epoch milliseconds,
    /// falling back to `SystemTime::now()` if not explicitly initialized.
    #[inline]
    pub fn effective_timestamp_ms(&self) -> i64 {
        self.stmt_timestamp_ms.unwrap_or_else(system_utc_millis)
    }
}

/// Current OS UTC clock in Unix epoch milliseconds.
pub fn system_utc_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Converts Unix epoch seconds into proleptic Gregorian `(year, month 1..=12, day 1..=31, hour, min, sec)` in UTC
/// (Howard Hinnant's `civil_from_days` algorithm, matching SQLite `computeYMD` / `computeHMS` in `date.c`).
pub fn utc_ymdhms_from_unix_ms(unix_ms: i64) -> (i32, u32, u32, u32, u32, u32) {
    let total_secs = unix_ms.div_euclid(1_000);
    let days = total_secs.div_euclid(86_400);
    let sec_of_day = total_secs.rem_euclid(86_400) as u32;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let mut y = i64::from(yoe) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    if m <= 2 {
        y += 1;
    }

    let hh = sec_of_day / 3_600;
    let mm = (sec_of_day % 3_600) / 60;
    let ss = sec_of_day % 60;
    (y as i32, m, d, hh, mm, ss)
}

pub fn format_utc_date(unix_ms: i64) -> String {
    let (year, month, day, _, _, _) = utc_ymdhms_from_unix_ms(unix_ms);
    format_calendar_date(i64::from(year), month, day)
}

fn format_calendar_date(y: i64, m: u32, d: u32) -> String {
    let sign = if y < 0 { "-" } else { "" };
    let year = y.unsigned_abs();
    format!("{sign}{year:04}-{m:02}-{d:02}")
}

pub fn format_utc_time(unix_ms: i64) -> String {
    let (_, _, _, hh, mm, ss) = utc_ymdhms_from_unix_ms(unix_ms);
    format!("{hh:02}:{mm:02}:{ss:02}")
}

pub fn format_utc_timestamp(unix_ms: i64) -> String {
    let (y, m, d, hh, mm, ss) = utc_ymdhms_from_unix_ms(unix_ms);
    let sign = if y < 0 { "-" } else { "" };
    let year = y.unsigned_abs();
    format!("{sign}{year:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}")
}

#[inline]
fn with_ascii_upper<R>(name: &str, f: impl FnOnce(&str) -> R) -> R {
    let bytes = name.as_bytes();
    if bytes.iter().all(|b| !b.is_ascii_lowercase()) {
        return f(name);
    }
    if bytes.len() <= 64 {
        let mut buf = [0u8; 64];
        for (dst, &src) in buf[..bytes.len()].iter_mut().zip(bytes) {
            *dst = src.to_ascii_uppercase();
        }
        let s = std::str::from_utf8(&buf[..bytes.len()]).unwrap_or(name);
        return f(s);
    }
    let owned = name.to_ascii_uppercase();
    f(&owned)
}

#[inline]
fn builtin_scalar_flags_upper(upper: &str, enable_test_functions: bool) -> Option<FunctionFlags> {
    match upper {
        "SUBTYPE" => {
            Some(FunctionFlags::DETERMINISTIC | FunctionFlags::INNOCUOUS | FunctionFlags::SUBTYPE)
        }
        "COALESCE" | "IFNULL" | "NULLIF" | "IIF" | "IF" | "MIN" | "MAX" | "LIKELY" | "UNLIKELY"
        | "LIKELIHOOD" => Some(
            FunctionFlags::DETERMINISTIC
                | FunctionFlags::INNOCUOUS
                | FunctionFlags::SUBTYPE
                | FunctionFlags::RESULT_SUBTYPE,
        ),
        // JFUNCTION() of json.c: bRS*SQLITE_SUBTYPE | bWS*SQLITE_RESULT_SUBTYPE
        _ if let Some((result_subtype, reads_subtype)) = sqliters_types::json::json_subtype_flags(upper) => {
            let mut flags = FunctionFlags::DETERMINISTIC | FunctionFlags::INNOCUOUS;
            if reads_subtype {
                flags |= FunctionFlags::SUBTYPE;
            }
            if result_subtype {
                flags |= FunctionFlags::RESULT_SUBTYPE;
            }
            Some(flags)
        }
        "TEST_SET_SUBTYPE" if enable_test_functions => Some(
            FunctionFlags::DETERMINISTIC | FunctionFlags::SUBTYPE | FunctionFlags::RESULT_SUBTYPE,
        ),
        "TEST_BAD_SUBTYPE" if enable_test_functions => {
            Some(FunctionFlags::DETERMINISTIC | FunctionFlags::SUBTYPE)
        }
        "TEST_PLAIN_ARG_SUBTYPE" if enable_test_functions => {
            Some(FunctionFlags::DETERMINISTIC | FunctionFlags::INNOCUOUS)
        }
        "RANDSTR" | "TEST_ERROR" if enable_test_functions => Some(FunctionFlags::INNOCUOUS),
        "RANDOM" | "RANDOMBLOB" | "LAST_INSERT_ROWID" | "CHANGES" | "TOTAL_CHANGES"
        | "SQLITE_COMPILEOPTION_GET" | "SQLITE_COMPILEOPTION_USED" => {
            Some(FunctionFlags::INNOCUOUS)
        }
        "CURRENT_DATE" | "CURRENT_TIME" | "CURRENT_TIMESTAMP" | "DATE" | "TIME" | "DATETIME"
        | "UNIXEPOCH" | "JULIANDAY" | "STRFTIME" | "TIMEDIFF" => Some(FunctionFlags::INNOCUOUS),
        "UNKNOWN" if sqliters_types::unknown_sql_function_enabled() => {
            Some(FunctionFlags::INNOCUOUS)
        }
        _ => scalar_function_arity_with_flag(upper, enable_test_functions)
            .map(|_| FunctionFlags::DETERMINISTIC | FunctionFlags::INNOCUOUS),
    }
}

/// Returns the [`FunctionFlags`] metadata for a built-in scalar SQL function (`func.c`), or
/// `None` if `name` is not a recognized built-in scalar function.
pub fn builtin_scalar_flags(name: &str, enable_test_functions: bool) -> Option<FunctionFlags> {
    with_ascii_upper(name, |upper| {
        builtin_scalar_flags_upper(upper, enable_test_functions)
    })
}

/// Evaluates a built-in SQLite scalar function with [`RuntimeValue`] subtype semantics and strict
/// `SQLITE_STRICT_SUBTYPE` checking enabled (`func.c`, `vdbeapi.c`).
pub fn eval_scalar_function_rt(
    name: &str,
    args: &[RuntimeValue],
    ctx: &VmRuntimeContext,
) -> Result<RuntimeValue> {
    eval_scalar_function_rt_with_strict(name, args, ctx, true)
}

/// Evaluates a built-in SQLite scalar function with [`RuntimeValue`] subtype semantics and
/// configurable `strict_subtype` checking.
pub fn eval_scalar_function_rt_with_strict(
    name: &str,
    args: &[RuntimeValue],
    ctx: &VmRuntimeContext,
    strict_subtype: bool,
) -> Result<RuntimeValue> {
    with_ascii_upper(name, |upper| {
        let out = eval_scalar_function_rt_upper(name, upper, args, ctx, strict_subtype)?;
        check_function_result_length(upper, &out.value, args, ctx)?;
        Ok(out)
    })
}

/// SQLITE_LIMIT_LENGTH for the value a built-in function returns: `sqlite3_result_text()` /
/// `_blob()` / `_zeroblob()` reject more than the limit (`sqlite3VdbeMemTooBig`: `n>limit`) and
/// `contextMalloc()` (hex) counts the terminator. The functions that build their result in a `StrAccum`
/// (printf, format, quote, strftime) decide inside that accumulator and have no check here.
fn check_function_result_length(
    upper: &str,
    value: &Value,
    args: &[RuntimeValue],
    ctx: &VmRuntimeContext,
) -> Result<()> {
    let Some(limit) = ctx.length_limit else { return Ok(()) };
    let limit = usize::try_from(limit).unwrap_or(0);
    let n = match value {
        Value::Text(t) => t.len(),
        Value::Blob(b) => b.len(),
        _ => return Ok(()),
    };
    let too_big = match upper {
        "HEX" => {
            let n_in = args.first().map_or(0, |a| match &a.value {
                Value::Blob(b) => b.len(),
                Value::Null => 0,
                other => other.to_text_lossy().len(),
            });
            n_in * 2 + 1 > limit
        }
        _ => n > limit,
    };
    if too_big {
        return Err(SqliteError::new(ErrorCode::TooBig, "string or blob too big"));
    }
    Ok(())
}

fn eval_scalar_function_rt_upper(
    name: &str,
    upper: &str,
    args: &[RuntimeValue],
    ctx: &VmRuntimeContext,
    strict_subtype: bool,
) -> Result<RuntimeValue> {
    let flags = builtin_scalar_flags_upper(upper, ctx.enable_test_functions)
        .ok_or_else(|| SqliteError::new(ErrorCode::Error, format!("no such function: {name}")))?;
    let mut scratch = Vec::new();
    let filtered = strip_unsubscribed_subtypes(flags, args, &mut scratch);

    let raw_out = match upper {
        "SUBTYPE" => {
            check_arity_rt(name, filtered, 1, 1)?;
            RuntimeValue::plain(Value::Integer(i64::from(filtered[0].subtype)))
        }
        "TEST_SET_SUBTYPE" if ctx.enable_test_functions => {
            check_arity_rt(name, filtered, 2, 2)?;
            let sub = filtered[1].value.to_integer_lossy() as u32;
            RuntimeValue::with_subtype(filtered[0].value.clone(), sub)
        }
        "TEST_BAD_SUBTYPE" if ctx.enable_test_functions => {
            check_arity_rt(name, filtered, 2, 2)?;
            let sub = filtered[1].value.to_integer_lossy() as u32;
            RuntimeValue::with_subtype(filtered[0].value.clone(), sub)
        }
        "TEST_PLAIN_ARG_SUBTYPE" if ctx.enable_test_functions => {
            check_arity_rt(name, filtered, 1, 1)?;
            RuntimeValue::plain(Value::Integer(i64::from(filtered[0].subtype)))
        }
        "TEST_ERROR" if ctx.enable_test_functions => {
            check_arity_rt(name, filtered, 1, 2)?;
            let raw_code = filtered.get(1).map(|arg| arg.value.to_integer_lossy() as i32);
            let message = match (&filtered[0].value, raw_code) {
                // sqlite3_result_error_code replaces a NULL result with sqlite3ErrStr(rc).
                (Value::Null, Some(code)) => match code {
                    extended::SQLITE_ABORT_ROLLBACK => "abort due to ROLLBACK",
                    100 => ErrorCode::Row.as_str(),
                    101 => ErrorCode::Done.as_str(),
                    _ => match code & 0xff {
                        2 | 16 | 22 | 24 | 29..=255 => "unknown error",
                        primary => ErrorCode::from_raw_primary(primary).as_str(),
                    },
                }.to_owned(),
                (Value::Null, None) => String::new(),
                (value, _) => {
                    let mut text = value.to_text_lossy();
                    if let Some(end) = text.find('\0') {
                        text.truncate(end);
                    }
                    text
                }
            };
            return match raw_code {
                Some(code) if code <= 0 => Ok(Value::Text(message).into()),
                Some(code) => Err(SqliteError::with_extended(code, message)),
                None => Err(SqliteError::new(ErrorCode::Error, message)),
            };
        }
        "COALESCE" | "IFNULL" => {
            let min = 2;
            let max = if upper == "IFNULL" { 2 } else { usize::MAX };
            check_arity_rt(name, filtered, min, max)?;
            filtered
                .iter()
                .find(|rv| !rv.value.is_null())
                .cloned()
                .unwrap_or_else(RuntimeValue::null)
        }
        "NULLIF" => {
            check_arity_rt(name, filtered, 2, 2)?;
            if filtered[0]
                .value
                .cmp_sqlite(&filtered[1].value, Collation::Binary)
                .is_eq()
            {
                RuntimeValue::null()
            } else {
                filtered[0].clone()
            }
        }
        "IIF" | "IF" => {
            check_arity_rt(name, filtered, 2, usize::MAX)?;
            let mut idx = 0;
            let mut matched = None;
            while idx + 1 < filtered.len() {
                if filtered[idx].value.truthiness() == Some(true) {
                    matched = Some(filtered[idx + 1].clone());
                    break;
                }
                idx += 2;
            }
            matched.unwrap_or_else(|| {
                if idx < filtered.len() {
                    filtered[idx].clone()
                } else {
                    RuntimeValue::null()
                }
            })
        }
        "LIKELY" | "UNLIKELY" => {
            check_arity_rt(name, filtered, 1, 1)?;
            filtered[0].clone()
        }
        "LIKELIHOOD" => {
            check_arity_rt(name, filtered, 2, 2)?;
            match filtered[1].value {
                Value::Real(p) if (0.0..=1.0).contains(&p) => {}
                _ => {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        "second argument to likelihood() must be a constant between 0.0 and 1.0",
                    ));
                }
            }
            filtered[0].clone()
        }
        "MAX" => {
            check_arity_rt(name, filtered, 2, usize::MAX)?;
            let mut best = &filtered[0];
            let mut has_null = false;
            for rv in filtered {
                if rv.value.is_null() {
                    has_null = true;
                    break;
                }
                if rv.value.cmp_sqlite(&best.value, Collation::Binary).is_gt() {
                    best = rv;
                }
            }
            if has_null {
                RuntimeValue::null()
            } else {
                best.clone()
            }
        }
        "MIN" => {
            check_arity_rt(name, filtered, 2, usize::MAX)?;
            let mut best = &filtered[0];
            let mut has_null = false;
            for rv in filtered {
                if rv.value.is_null() {
                    has_null = true;
                    break;
                }
                // minmaxFunc (func.c): min() moves to the later argument on a tie.
                if rv.value.cmp_sqlite(&best.value, Collation::Binary).is_le() {
                    best = rv;
                }
            }
            if has_null {
                RuntimeValue::null()
            } else {
                best.clone()
            }
        }
        // json.c: the JSON functions (sqlite3RegisterJsonFunctions); the arity is checked by
        // the registration table of JFUNCTION().
        "->" | "->>" | "JSON_PATCH" | "JSONB_PATCH" => {
            check_arity_rt(name, filtered, 2, 2)?;
            call_json(upper, filtered)?
        }
        "JSON" | "JSONB" | "JSON_QUOTE" | "JSON_ERROR_POSITION" => {
            check_arity_rt(name, filtered, 1, 1)?;
            call_json(upper, filtered)?
        }
        "JSON_ARRAY_LENGTH" | "JSON_TYPE" | "JSON_VALID" | "JSON_PRETTY" => {
            check_arity_rt(name, filtered, 1, 2)?;
            call_json(upper, filtered)?
        }
        "JSON_ARRAY" | "JSONB_ARRAY" | "JSON_OBJECT" | "JSONB_OBJECT" | "JSON_EXTRACT"
        | "JSONB_EXTRACT" | "JSON_INSERT" | "JSONB_INSERT" | "JSON_REPLACE" | "JSONB_REPLACE"
        | "JSON_SET" | "JSONB_SET" | "JSON_ARRAY_INSERT" | "JSONB_ARRAY_INSERT" | "JSON_REMOVE"
        | "JSONB_REMOVE" => {
            check_arity_rt(name, filtered, 0, usize::MAX)?;
            call_json(upper, filtered)?
        }
        "HEX" if ctx.text_encoding == sqliters_types::TextEncoding::Utf8
            && let [arg] = filtered && let Some(bytes) = arg.raw_utf8_text() =>
        {
            if bytes.len().saturating_mul(2).saturating_add(1) > ctx.effective_length_limit() as usize {
                return Err(SqliteError::new(ErrorCode::TooBig, "string or blob too big"));
            }
            RuntimeValue::plain(Value::Text(crate::func_c::hex_bytes(bytes)))
        }
        _ => {
            // (sqlite3_value_text() hands the stored bytes over: TEXT that is not valid UTF-8 keeps them)
            let plain_vals: Vec<Value> = filtered
                .iter()
                .map(RuntimeValue::value_with_raw_text)
                .collect();
            match eval_scalar_function_plain(name, upper, &plain_vals, ctx)? {
                Value::RawText(bytes) => RuntimeValue::from_utf8_text(bytes),
                v => RuntimeValue::plain(v),
            }
        }
    };

    if raw_out.subtype != 0 && !flags.contains(FunctionFlags::RESULT_SUBTYPE) && strict_subtype {
        let canonical = name.to_ascii_lowercase();
        return enforce_result_subtype_contract(&canonical, flags, strict_subtype, raw_out);
    }
    Ok(raw_out)
}

/// Evaluates a built-in SQLite scalar function (`func.c`), discarding any ephemeral result subtype.
pub fn eval_scalar_function(name: &str, args: &[Value], ctx: &VmRuntimeContext) -> Result<Value> {
    let rt_args: Vec<RuntimeValue> = args.iter().cloned().map(RuntimeValue::plain).collect();
    eval_scalar_function_rt(name, &rt_args, ctx).map(|rv| rv.value)
}

fn eval_scalar_function_plain(
    name: &str,
    upper: &str,
    args: &[Value],
    ctx: &VmRuntimeContext,
) -> Result<Value> {
    // Byte-exact ports of func.c; `None` = not ported or wrong argument count (the arms below
    // then report the arity error).
    if matches!(
        upper.as_bytes().first(),
        Some(b'C' | b'F' | b'G' | b'H' | b'I' | b'L' | b'M' | b'O' | b'Q' | b'R' | b'S' | b'T' | b'U')
    ) && let Some(r) = crate::func_c::eval(upper, args, ctx)
    {
        return r;
    }
    match upper {
        "CONCAT" | "CONCAT_WS" | "UNISTR" | "UNISTR_QUOTE"
        | "SQLITE_COMPILEOPTION_GET" | "SQLITE_COMPILEOPTION_USED" => Err(SqliteError::new(
            ErrorCode::Error,
            format!("wrong number of arguments to function {name}()"),
        )),
        "TYPEOF" => {
            check_arity(name, args, 1, 1)?;
            Ok(Value::Text(args[0].storage_class().typeof_str().to_owned()))
        }
        "ABS" => {
            check_arity(name, args, 1, 1)?;
            match &args[0] {
                Value::Null => Ok(Value::Null),
                Value::Integer(i) => i
                    .checked_abs()
                    .map(Value::Integer)
                    .ok_or_else(|| SqliteError::new(ErrorCode::Error, "integer overflow")),
                other => Ok(Value::real(other.to_real_lossy().abs())),
            }
        }
        "SIGN" => {
            check_arity(name, args, 1, 1)?;
            match &args[0] {
                Value::Null => Ok(Value::Null),
                Value::Integer(i) => Ok(Value::Integer(i.signum())),
                Value::Real(r) => {
                    let s = if *r > 0.0 {
                        1
                    } else if *r < 0.0 {
                        -1
                    } else {
                        0
                    };
                    Ok(Value::Integer(s))
                }
                Value::Text(s) => {
                    if let Some(num) = sqliters_types::parse_numeric_text(s) {
                        eval_scalar_function("SIGN", &[num], ctx)
                    } else {
                        Ok(Value::Null)
                    }
                }
                Value::Blob(_) | Value::RawText(_) => Ok(Value::Null),
            }
        }
        "COALESCE" | "IFNULL" => {
            let min = 2;
            let max = if upper == "IFNULL" { 2 } else { usize::MAX };
            check_arity(name, args, min, max)?;
            for v in args {
                if !v.is_null() {
                    return Ok(v.clone());
                }
            }
            Ok(Value::Null)
        }
        "NULLIF" => {
            check_arity(name, args, 2, 2)?;
            if args[0].cmp_sqlite(&args[1], Collation::Binary).is_eq() {
                Ok(Value::Null)
            } else {
                Ok(args[0].clone())
            }
        }
        "IIF" | "IF" => {
            check_arity(name, args, 2, usize::MAX)?;
            let mut idx = 0;
            while idx + 1 < args.len() {
                if args[idx].truthiness() == Some(true) {
                    return Ok(args[idx + 1].clone());
                }
                idx += 2;
            }
            if idx < args.len() {
                Ok(args[idx].clone())
            } else {
                Ok(Value::Null)
            }
        }
        "LENGTH" => {
            check_arity(name, args, 1, 1)?;
            match &args[0] {
                Value::Null => Ok(Value::Null),
                Value::Blob(b) => Ok(Value::Integer(b.len() as i64)),
                other => {
                    let s = other.to_text_lossy();
                    let before_nul = s.split('\0').next().unwrap_or("");
                    Ok(Value::Integer(before_nul.chars().count() as i64))
                }
            }
        }
        "OCTET_LENGTH" => {
            check_arity(name, args, 1, 1)?;
            match &args[0] {
                Value::Null => Ok(Value::Null),
                Value::Blob(b) => Ok(Value::Integer(b.len() as i64)),
                other => Ok(Value::Integer(other.to_text_lossy().len() as i64)),
            }
        }
        "LOWER" => {
            check_arity(name, args, 1, 1)?;
            if args[0].is_null() {
                Ok(Value::Null)
            } else {
                Ok(Value::Text(args[0].to_text_lossy().to_ascii_lowercase()))
            }
        }
        "UPPER" => {
            check_arity(name, args, 1, 1)?;
            if args[0].is_null() {
                Ok(Value::Null)
            } else {
                Ok(Value::Text(args[0].to_text_lossy().to_ascii_uppercase()))
            }
        }
        "TRIM" | "LTRIM" | "RTRIM" => {
            check_arity(name, args, 1, 2)?;
            if args[0].is_null() || (args.len() == 2 && args[1].is_null()) {
                return Ok(Value::Null);
            }
            let s = args[0].to_text_lossy();
            let cutset: Vec<char> = if args.len() == 2 {
                args[1].to_text_lossy().chars().collect()
            } else {
                vec![' ']
            };
            let trimmed = match upper {
                "LTRIM" => s.trim_start_matches(cutset.as_slice()),
                "RTRIM" => s.trim_end_matches(cutset.as_slice()),
                _ => s.trim_matches(cutset.as_slice()),
            };
            Ok(Value::Text(trimmed.to_owned()))
        }
        "SUBSTR" | "SUBSTRING" => {
            check_arity(name, args, 2, 3)?;
            if args.iter().any(Value::is_null) {
                return Ok(Value::Null);
            }
            let chars: Vec<char> = args[0].to_text_lossy().chars().collect();
            let total = chars.len() as i64;
            let raw_start = args[1].to_integer_lossy();
            let raw_len = args.get(2).map_or(total, Value::to_integer_lossy);

            // SQLite 1-based substr indexing rules (including 0 and negative offsets!)
            let (start_idx, count) = if raw_start > 0 {
                ((raw_start - 1), raw_len)
            } else if raw_start == 0 {
                (0, raw_len - 1)
            } else {
                let s = total + raw_start;
                if s < 0 {
                    (0, raw_len + s)
                } else {
                    (s, raw_len)
                }
            };
            if count <= 0 || start_idx >= total {
                return Ok(Value::Text(String::new()));
            }
            let st = start_idx.max(0) as usize;
            let en = ((start_idx + count).min(total)) as usize;
            Ok(Value::Text(chars[st..en].iter().collect()))
        }
        "REPLACE" => {
            check_arity(name, args, 3, 3)?;
            if args.iter().any(Value::is_null) {
                return Ok(Value::Null);
            }
            let hay = args[0].to_text_lossy();
            let needle = args[1].to_text_lossy();
            if needle.is_empty() {
                return Ok(Value::Text(hay));
            }
            let rep = args[2].to_text_lossy();
            Ok(Value::Text(hay.replace(&needle, &rep)))
        }
        "INSTR" => {
            check_arity(name, args, 2, 2)?;
            if args[0].is_null() || args[1].is_null() {
                return Ok(Value::Null);
            }
            let hay = args[0].to_text_lossy();
            let needle = args[1].to_text_lossy();
            if needle.is_empty() {
                return Ok(Value::Integer(1));
            }
            let pos = hay
                .find(&needle)
                .map_or(0, |byte_off| hay[..byte_off].chars().count() as i64 + 1);
            Ok(Value::Integer(pos))
        }
        "HEX" => {
            check_arity(name, args, 1, 1)?;
            if args[0].is_null() {
                return Ok(Value::Null);
            }
            const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
            let write_hex = |src: &[u8]| -> String {
                let mut out = String::with_capacity(src.len() * 2);
                for &b in src {
                    out.push(HEX_UPPER[(b >> 4) as usize] as char);
                    out.push(HEX_UPPER[(b & 0x0f) as usize] as char);
                }
                out
            };
            let out = match &args[0] {
                Value::Blob(b) => write_hex(b),
                Value::Text(s) => write_hex(s.as_bytes()),
                Value::Integer(i) => {
                    let mut buf = [0u8; 24];
                    write_hex(format_i64_into_stack(*i, &mut buf))
                }
                other => write_hex(other.to_text_lossy().as_bytes()),
            };
            Ok(Value::Text(out))
        }
        "UNHEX" => {
            check_arity(name, args, 1, 2)?;
            if args[0].is_null() || (args.len() == 2 && args[1].is_null()) {
                return Ok(Value::Null);
            }
            let s = args[0].to_text_lossy();
            if args.len() == 1 {
                if !s.len().is_multiple_of(2) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Ok(Value::Null);
                }
                let mut out = Vec::with_capacity(s.len() / 2);
                for pair in s.as_bytes().as_chunks::<2>().0 {
                    let byte = u8::from_str_radix(std::str::from_utf8(pair).unwrap_or("00"), 16)
                        .unwrap_or(0);
                    out.push(byte);
                }
                Ok(Value::Blob(out))
            } else {
                let ignore = args[1].to_text_lossy();
                let mut out = Vec::with_capacity(s.len() / 2);
                let mut chars = s.chars().peekable();
                while let Some(c) = chars.next() {
                    if ignore.contains(c) {
                        continue;
                    }
                    let Some(hi) = c.to_digit(16) else {
                        return Ok(Value::Null);
                    };
                    let Some(c2) = chars.next() else {
                        return Ok(Value::Null);
                    };
                    let Some(lo) = c2.to_digit(16) else {
                        return Ok(Value::Null);
                    };
                    out.push(((hi << 4) | lo) as u8);
                }
                Ok(Value::Blob(out))
            }
        }
        "UNICODE" => {
            check_arity(name, args, 1, 1)?;
            if args[0].is_null() {
                return Ok(Value::Null);
            }
            let s = args[0].to_text_lossy();
            Ok(s.chars()
                .next()
                .map_or(Value::Null, |c| Value::Integer(u32::from(c) as i64)))
        }
        "CHAR" => {
            let mut s = String::with_capacity(args.len());
            for a in args {
                if !a.is_null() {
                    let cp = a.to_integer_lossy() as u32;
                    s.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                }
            }
            Ok(Value::Text(s))
        }
        "QUOTE" => {
            check_arity(name, args, 1, 1)?;
            let lim = usize::try_from(ctx.effective_length_limit()).unwrap_or(0);
            let b = crate::func_c::quote_value(&args[0], false, TextEncoding::Utf8, lim)?;
            Ok(Value::from_utf8_or_raw(b))
        }
        "ZEROBLOB" => {
            check_arity(name, args, 1, 1)?;
            let raw_n = args[0].to_integer_lossy().max(0);
            if raw_n > 1_000_000_000 {
                return Err(SqliteError::new(
                    ErrorCode::TooBig,
                    "string or blob too big",
                ));
            }
            Ok(Value::Blob(vec![0u8; raw_n as usize]))
        }
        "RANDOM" => {
            // randomFunc(): a negative value has its sign bit masked off, then is negated
            check_arity(name, args, 0, 0)?;
            let mut r = sqliters_vfs::prng::random_i64();
            if r < 0 {
                r = -(r & i64::MAX);
            }
            Ok(Value::Integer(r))
        }
        "RANDOMBLOB" => {
            check_arity(name, args, 1, 1)?;
            let raw_n = args[0].to_integer_lossy().max(1);
            if raw_n > 1_000_000_000 {
                return Err(SqliteError::new(
                    ErrorCode::TooBig,
                    "string or blob too big",
                ));
            }
            let mut buf = vec![0u8; raw_n as usize];
            sqliters_vfs::prng::randomness(&mut buf);
            Ok(Value::Blob(buf))
        }
        "RANDSTR" if ctx.enable_test_functions => {
            check_arity(name, args, 2, 2)?;
            const Z_SRC: &[u8] =
                b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789.-!,:*^+=_|?/<> ";
            let mut i_min = args[0].to_integer_lossy().clamp(0, 999) as usize;
            let mut i_max = args[1].to_integer_lossy();
            if i_max < i_min as i64 {
                i_max = i_min as i64;
            }
            let i_max = i_max.min(999) as usize;
            if i_min > i_max {
                i_min = i_max;
            }
            let mut n = i_min;
            // test_func.c randStr(): sqlite3_randomness(4) for the length, then n bytes
            if i_max > i_min {
                let r = (sqliters_vfs::prng::random_u32() as i32) & 0x7fff_ffff;
                n += (r as usize) % (i_max + 1 - i_min);
            }
            let mut buf = vec![0u8; n];
            // test_func.c:68: sqlite3_randomness(n, zBuf) with n==0 resets the generator
            sqliters_vfs::prng::randomness(&mut buf);
            Ok(Value::Text(buf.iter().map(|&b| Z_SRC[(b as usize) % Z_SRC.len()] as char).collect()))
        }
        "ROUND" => {
            check_arity(name, args, 1, 2)?;
            if args[0].is_null() || (args.len() == 2 && args[1].is_null()) {
                return Ok(Value::Null);
            }
            let x = args[0].to_real_lossy();
            let digits = args
                .get(1)
                .map_or(0, Value::to_integer_lossy)
                .clamp(-30, 30);
            if digits <= 0 {
                // SQLite rounds half away from zero:
                let r = if x >= 0.0 {
                    (x + 0.5).floor()
                } else {
                    (x - 0.5).ceil()
                };
                Ok(Value::real(r))
            } else {
                let scale = 10_f64.powi(digits as i32);
                let scaled = x * scale;
                let r = if scaled >= 0.0 {
                    (scaled + 0.5).floor() / scale
                } else {
                    (scaled - 0.5).ceil() / scale
                };
                Ok(Value::real(r))
            }
        }
        "MAX" => {
            // Multi-argument scalar MAX(x, y, ...): returns NULL if ANY argument is NULL in SQLite!
            check_arity(name, args, 2, usize::MAX)?;
            let mut best = &args[0];
            for v in args {
                if v.is_null() {
                    return Ok(Value::Null);
                }
                if v.cmp_sqlite(best, Collation::Binary).is_gt() {
                    best = v;
                }
            }
            Ok(best.clone())
        }
        "MIN" => {
            // Multi-argument scalar MIN(x, y, ...): returns NULL if ANY argument is NULL in SQLite!
            check_arity(name, args, 2, usize::MAX)?;
            let mut best = &args[0];
            for v in args {
                if v.is_null() {
                    return Ok(Value::Null);
                }
                if v.cmp_sqlite(best, Collation::Binary).is_lt() {
                    best = v;
                }
            }
            Ok(best.clone())
        }
        "PRINTF" | "FORMAT" => {
            // func.c printfFunc: no arguments or a NULL format give NULL.
            if args.is_empty() || args[0].is_null() {
                return Ok(Value::Null);
            }
            let fmt_owned;
            let fmt: &[u8] = match &args[0] {
                Value::Text(s) => s.as_bytes(),
                Value::Blob(b) | Value::RawText(b) => b.as_slice(),
                other => {
                    fmt_owned = other.to_text_lossy();
                    fmt_owned.as_bytes()
                }
            };
            match crate::printf::sqlite_printf_limited(fmt, &args[1..], usize::try_from(ctx.effective_length_limit()).unwrap_or(0)) {
                Ok(bytes) => Ok(match String::from_utf8(bytes) {
                    Ok(s) => Value::Text(s),
                    Err(e) => Value::RawText(e.into_bytes()),
                }),
                Err(crate::printf::PrintfError::NoMem) => Err(SqliteError::new(
                    ErrorCode::NoMem,
                    "out of memory",
                )),
                Err(crate::printf::PrintfError::TooBig) => Err(SqliteError::new(
                    ErrorCode::TooBig,
                    "string or blob too big",
                )),
            }
        }
        "LIKE" => {
            check_arity(name, args, 2, 3)?;
            ctx.check_like_pattern(&args[0])?;
            // Note: SQLite's function form is LIKE(pattern, string [, escape])!
            if args[0].is_null() || args[1].is_null() {
                return Ok(Value::Null);
            }
            let esc = if args.len() == 3 {
                if args[2].is_null() {
                    return Ok(Value::Null);
                }
                Some(parse_escape_char(&args[2].to_text_lossy())?)
            } else {
                None
            };
            note_like_compare();
            #[cfg(feature = "x-unicode")]
            let matched = if ctx.unicode_like {
                crate::unicode::like_compare_unicode(
                    &value_bytes_c(&args[0]),
                    &value_bytes_c(&args[1]),
                    esc.map_or(0, u32::from),
                )
            } else {
                crate::func_c::like_compare(
                    &value_bytes_c(&args[0]),
                    &value_bytes_c(&args[1]),
                    esc.map_or(0, u32::from),
                )
            };
            #[cfg(not(feature = "x-unicode"))]
            let matched = crate::func_c::like_compare(
                &value_bytes_c(&args[0]),
                &value_bytes_c(&args[1]),
                esc.map_or(0, u32::from),
            );
            Ok(Value::Integer(i64::from(matched)))
        }
        "GLOB" => {
            check_arity(name, args, 2, 2)?;
            ctx.check_like_pattern(&args[0])?;
            if args[0].is_null() || args[1].is_null() {
                return Ok(Value::Null);
            }
            note_like_compare();
            let matched = crate::func_c::glob_compare(&value_bytes_c(&args[0]), &value_bytes_c(&args[1]));
            Ok(Value::Integer(i64::from(matched)))
        }
        "SQLITE_VERSION" => {
            check_arity(name, args, 0, 0)?;
            Ok(Value::Text(SQLITE_VERSION.to_owned()))
        }
        "SQLITE_LOG" => {
            // errlogFunc(): sqlite3_log(sqlite3_value_int(argv[0]), "%s", sqlite3_value_text(argv[1]))
            check_arity(name, args, 2, 2)?;
            sqliters_types::log::log(args[0].to_integer_lossy() as i32, || match &args[1] {
                Value::Null => String::new(),
                v => v.to_text_lossy(),
            });
            Ok(Value::Null)
        }
        "SQLITE_SOURCE_ID" => {
            check_arity(name, args, 0, 0)?;
            let source_id = SQLITE_SOURCE_ID
                .strip_suffix(" (sqliters)")
                .unwrap_or(SQLITE_SOURCE_ID);
            Ok(Value::Text(source_id.to_owned()))
        }
        "LAST_INSERT_ROWID" => {
            check_arity(name, args, 0, 0)?;
            Ok(Value::Integer(ctx.last_insert_rowid))
        }
        "CHANGES" => {
            check_arity(name, args, 0, 0)?;
            Ok(Value::Integer(ctx.last_changes as i64))
        }
        "TOTAL_CHANGES" => {
            check_arity(name, args, 0, 0)?;
            Ok(Value::Integer(
                (ctx.total_changes + ctx.nested_changes) as i64,
            ))
        }
        "CURRENT_DATE" | "CURRENT_TIME" | "CURRENT_TIMESTAMP" => {
            check_arity(name, args, 0, 0)?;
            crate::date::call_date_function(upper, args, ctx, None)
        }
        "DATE" | "TIME" | "DATETIME" | "UNIXEPOCH" | "JULIANDAY" | "STRFTIME" => {
            crate::date::call_date_function(upper, args, ctx, None)
        }
        "TIMEDIFF" => {
            check_arity(name, args, 2, 2)?;
            crate::date::call_date_function(upper, args, ctx, None)
        }
        "PI" => {
            check_arity(name, args, 0, 0)?;
            Ok(Value::real(std::f64::consts::PI))
        }
        "CEIL" | "CEILING" | "FLOOR" | "TRUNC" => {
            check_arity(name, args, 1, 1)?;
            let Some(nv) = math_numeric_value(&args[0]) else {
                return Ok(Value::Null);
            };
            match nv {
                Value::Integer(i) => Ok(Value::Integer(i)),
                Value::Real(r) => {
                    let res = match upper {
                        "CEIL" | "CEILING" => r.ceil(),
                        "FLOOR" => r.floor(),
                        _ => r.trunc(),
                    };
                    Ok(Value::real(res))
                }
                _ => Ok(Value::Null),
            }
        }
        "ACOS" | "ACOSH" | "ASIN" | "ASINH" | "ATAN" | "ATANH" | "COS" | "COSH" | "DEGREES"
        | "EXP" | "LN" | "LOG10" | "LOG2" | "RADIANS" | "SIN" | "SINH" | "SQRT" | "TAN"
        | "TANH" => {
            check_arity(name, args, 1, 1)?;
            let Some(x) = math_real_arg(&args[0]) else {
                return Ok(Value::Null);
            };
            let res = match upper {
                "ACOS" => x.acos(),
                "ACOSH" => x.acosh(),
                "ASIN" => x.asin(),
                "ASINH" => x.asinh(),
                "ATAN" => x.atan(),
                "ATANH" => x.atanh(),
                "COS" => x.cos(),
                "COSH" => x.cosh(),
                "DEGREES" => x.to_degrees(),
                "EXP" => x.exp(),
                "LN" => x.ln(),
                "LOG10" => x.log10(),
                "LOG2" => x.log2(),
                "RADIANS" => x.to_radians(),
                "SIN" => x.sin(),
                "SINH" => x.sinh(),
                "SQRT" => x.sqrt(),
                "TAN" => x.tan(),
                _ => x.tanh(),
            };
            Ok(Value::real(res))
        }
        "LOG" => {
            check_arity(name, args, 1, 2)?;
            if args.len() == 1 {
                let Some(x) = math_real_arg(&args[0]) else {
                    return Ok(Value::Null);
                };
                Ok(Value::real(x.log10()))
            } else {
                let (Some(b), Some(x)) = (math_real_arg(&args[0]), math_real_arg(&args[1])) else {
                    return Ok(Value::Null);
                };
                if b <= 0.0 || b == 1.0 || x <= 0.0 {
                    Ok(Value::Null)
                } else if b == 2.0 {
                    Ok(Value::real(x.log2()))
                } else if b == 10.0 {
                    Ok(Value::real(x.log10()))
                } else {
                    Ok(Value::real(x.log(b)))
                }
            }
        }
        "POW" | "POWER" | "ATAN2" | "MOD" => {
            check_arity(name, args, 2, 2)?;
            let (Some(a), Some(b)) = (math_real_arg(&args[0]), math_real_arg(&args[1])) else {
                return Ok(Value::Null);
            };
            let res = match upper {
                "POW" | "POWER" => a.powf(b),
                "ATAN2" => a.atan2(b),
                _ => a % b,
            };
            Ok(Value::real(res))
        }
        _ => Err(SqliteError::new(
            ErrorCode::Error,
            format!("no such function: {name}"),
        )),
    }
}

fn check_arity_rt(name: &str, args: &[RuntimeValue], min: usize, max: usize) -> Result<()> {
    if args.len() < min || args.len() > max {
        Err(SqliteError::new(
            ErrorCode::Error,
            format!("wrong number of arguments to function {name}()"),
        ))
    } else {
        Ok(())
    }
}

fn check_arity(name: &str, args: &[Value], min: usize, max: usize) -> Result<()> {
    if args.len() < min || args.len() > max {
        Err(SqliteError::new(
            ErrorCode::Error,
            format!("wrong number of arguments to function {name}()"),
        ))
    } else {
        Ok(())
    }
}

fn scalar_function_arity(upper: &str) -> Option<(usize, usize)> {
    scalar_function_arity_with_flag(upper, TEST_FUNCTIONS_ENABLED.with(Cell::get))
}

fn scalar_function_arity_with_flag(
    upper: &str,
    enable_test_functions: bool,
) -> Option<(usize, usize)> {
    match upper {
        "TYPEOF"
        | "SQLITE_COMPILEOPTION_GET"
        | "SQLITE_COMPILEOPTION_USED"
        | "SUBTYPE"
        | "ABS"
        | "SIGN"
        | "LENGTH"
        | "OCTET_LENGTH"
        | "LOWER"
        | "UPPER"
        | "HEX"
        | "UNICODE"
        | "QUOTE"
        | "ZEROBLOB"
        | "RANDOMBLOB"
        | "LIKELY"
        | "UNLIKELY"
        | "JSON"
        | "JSONB"
        | "JSON_QUOTE"
        | "JSON_ERROR_POSITION"
        | "ACOS"
        | "ACOSH"
        | "ASIN"
        | "ASINH"
        | "ATAN"
        | "ATANH"
        | "CEIL"
        | "CEILING"
        | "COS"
        | "COSH"
        | "DEGREES"
        | "EXP"
        | "FLOOR"
        | "LN"
        | "LOG10"
        | "LOG2"
        | "RADIANS"
        | "SIN"
        | "SINH"
        | "SQRT"
        | "TAN"
        | "TANH"
        | "TRUNC" => Some((1, 1)),
        "RANDOM" | "SQLITE_VERSION" | "SQLITE_SOURCE_ID" | "LAST_INSERT_ROWID" | "CHANGES"
        | "TOTAL_CHANGES" | "CURRENT_DATE" | "CURRENT_TIME" | "CURRENT_TIMESTAMP" | "PI" => {
            Some((0, 0))
        }
        "COALESCE" | "IIF" | "IF" => Some((2, usize::MAX)),
        "IFNULL" | "NULLIF" | "INSTR" | "GLOB" | "LIKELIHOOD" | "->" | "->>" | "JSON_PATCH"
        | "JSONB_PATCH" | "POW" | "POWER" | "ATAN2" | "MOD" | "TIMEDIFF" | "SQLITE_LOG" => Some((2, 2)),
        "RANDSTR" | "TEST_SET_SUBTYPE" | "TEST_BAD_SUBTYPE" if enable_test_functions => {
            Some((2, 2))
        }
        "TEST_ERROR" if enable_test_functions => Some((1, 2)),
        "TEST_PLAIN_ARG_SUBTYPE" if enable_test_functions => Some((1, 1)),
        "REPLACE" => Some((3, 3)),
        // func.c:3521 `#ifdef SQLITE_DEBUG`
        "FPDECODE" if sqliters_types::debug_enabled() => Some((3, 3)),
        // func.c:3630 `#ifdef SQLITE_ENABLE_UNKNOWN_SQL_FUNCTION`
        "UNKNOWN" if sqliters_types::unknown_sql_function_enabled() => Some((0, usize::MAX)),
        "UNISTR" | "UNISTR_QUOTE" => Some((1, 1)),
        "CONCAT" => Some((1, usize::MAX)),
        "CONCAT_WS" => Some((2, usize::MAX)),
        "TRIM" | "LTRIM" | "RTRIM" | "ROUND" | "UNHEX" | "LOG" | "JSON_ARRAY_LENGTH"
        | "JSON_TYPE" | "JSON_VALID" | "JSON_PRETTY" => Some((1, 2)),
        "SUBSTR" | "SUBSTRING" | "LIKE" => Some((2, 3)),
        "CHAR" | "DATE" | "TIME" | "DATETIME" | "UNIXEPOCH" | "JULIANDAY" | "STRFTIME"
        | "JSON_ARRAY" | "JSONB_ARRAY" | "JSON_OBJECT" | "JSONB_OBJECT" | "JSON_EXTRACT"
        | "JSONB_EXTRACT" => Some((0, usize::MAX)),
        "PRINTF" | "FORMAT" | "JSON_INSERT" | "JSONB_INSERT" | "JSON_REPLACE" | "JSONB_REPLACE"
        | "JSON_SET" | "JSONB_SET" | "JSON_REMOVE" | "JSONB_REMOVE" | "JSON_ARRAY_INSERT"
        | "JSONB_ARRAY_INSERT" => Some((0, usize::MAX)),
        _ => None,
    }
}

/// Returns `(min_args, max_args)` if `upper` is one of SQLite's 11 built-in window-only functions
/// (`SQLITE_FUNC_WINDOW` in `sqlite/src/window.c:614-630`).
pub fn builtin_window_arity(name: &str) -> Option<(usize, usize)> {
    match name.to_ascii_uppercase().as_str() {
        "ROW_NUMBER" | "RANK" | "DENSE_RANK" | "PERCENT_RANK" | "CUME_DIST" => Some((0, 0)),
        "NTILE" | "FIRST_VALUE" | "LAST_VALUE" => Some((1, 1)),
        "NTH_VALUE" => Some((2, 2)),
        "LEAD" | "LAG" => Some((1, 3)),
        _ => None,
    }
}

/// Returns `true` if `name` (ASCII case-insensitive) is one of SQLite's 11 built-in window-only
/// functions (`row_number`..`nth_value`).
#[inline]
pub fn is_builtin_window_only_function(name: &str) -> bool {
    builtin_window_arity(&name.to_ascii_uppercase()).is_some()
}

/// Validates a SQL function call (`name`, `*` vs `arg_count`, `DISTINCT`, `FILTER`, and whether
/// aggregate functions are permitted in the enclosing SQL clause) at `prepare` time.
pub fn validate_function_call(
    name: &str,
    star_args: bool,
    arg_count: usize,
    distinct: bool,
    has_filter: bool,
    allow_aggregates: bool,
) -> Result<()> {
    let upper = name.to_ascii_uppercase();
    if let Some((min, max)) = builtin_window_arity(&upper) {
        let bad_arity = if max == 0 {
            !star_args && arg_count != 0
        } else {
            star_args || arg_count < min || arg_count > max
        };
        if bad_arity {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("wrong number of arguments to function {name}()"),
            ));
        }
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("misuse of window function {name}()"),
        ));
    }
    match upper.as_str() {
        "COUNT" => {
            if !star_args && arg_count > 1 {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("wrong number of arguments to function {name}()"),
                ));
            }
            if (star_args || arg_count == 0) && distinct {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "DISTINCT aggregates must have exactly one argument",
                ));
            }
            if !allow_aggregates {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("misuse of aggregate function {name}()"),
                ));
            }
            Ok(())
        }
        "SUM" | "TOTAL" | "AVG" | "JSON_GROUP_ARRAY" | "JSONB_GROUP_ARRAY" => {
            if star_args || arg_count != 1 {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("wrong number of arguments to function {name}()"),
                ));
            }
            if !allow_aggregates {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("misuse of aggregate function {name}()"),
                ));
            }
            Ok(())
        }
        "JSON_GROUP_OBJECT" | "JSONB_GROUP_OBJECT" => {
            if star_args || arg_count != 2 {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("wrong number of arguments to function {name}()"),
                ));
            }
            if distinct {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "DISTINCT aggregates must have exactly one argument",
                ));
            }
            if !allow_aggregates {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("misuse of aggregate function {name}()"),
                ));
            }
            Ok(())
        }
        "GROUP_CONCAT" | "STRING_AGG" => {
            if star_args || arg_count == 0 || arg_count > 2 {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("wrong number of arguments to function {name}()"),
                ));
            }
            if distinct && arg_count != 1 {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "DISTINCT aggregates must have exactly one argument",
                ));
            }
            if !allow_aggregates {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("misuse of aggregate function {name}()"),
                ));
            }
            Ok(())
        }
        "MIN" | "MAX" => {
            if star_args || arg_count == 0 {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("wrong number of arguments to function {name}()"),
                ));
            }
            if arg_count == 1 {
                if !allow_aggregates {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        format!("misuse of aggregate function {name}()"),
                    ));
                }
                Ok(())
            } else {
                if distinct {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        "DISTINCT aggregates must have exactly one argument",
                    ));
                }
                if has_filter {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        format!("FILTER may not be used with non-aggregate {name}()"),
                    ));
                }
                Ok(())
            }
        }
        _ => {
            let Some((min, max)) = scalar_function_arity(&upper) else {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("no such function: {name}"),
                ));
            };
            // parse.y builds fn(*) with an empty argument list.
            let argc = if star_args { 0 } else { arg_count };
            if argc < min || argc > max {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("wrong number of arguments to function {name}()"),
                ));
            }
            if has_filter {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("FILTER may not be used with non-aggregate {name}()"),
                ));
            }
            if distinct {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("{name}() is not an aggregate function"),
                ));
            }
            Ok(())
        }
    }
}

// The date and time functions are date.rs (a port of date.c). The helpers below are used by
// the core's checks of clock-dependent defaults.

/// A date function called as `OP_PureFunc` (in a CHECK constraint, a generated column or an
/// index): date.c's `sqlite3NotPureFunc()` checks make "now", "localtime" and "utc" an error
/// there. None for any other function.
#[doc(hidden)]
pub fn eval_pure_datetime(
    name: &str,
    args: &[RuntimeValue],
    ctx: &VmRuntimeContext,
    location: &str,
) -> Option<Result<RuntimeValue>> {
    let upper = name.to_ascii_uppercase();
    if !crate::date::is_date_function(&upper) {
        return None;
    }
    let values: Vec<Value> = args.iter().map(|arg| arg.value.clone()).collect();
    Some(crate::date::call_date_function(&upper, &values, ctx, Some(location)).map(RuntimeValue::plain))
}

fn decode_datetime_blob(value: &Value, encoding: TextEncoding) -> Option<String> {
    let Value::Blob(bytes) = value else {
        return None;
    };
    if encoding != TextEncoding::Utf8 && !bytes.len().is_multiple_of(2) {
        return None;
    }
    Some(encoding.decode_bytes(bytes))
}

fn datetime_input_value(value: &Value, encoding: TextEncoding) -> std::borrow::Cow<'_, Value> {
    match value {
        Value::Text(text) => {
            if let Some((prefix, _)) = text.split_once('\0') {
                return std::borrow::Cow::Owned(Value::Text(prefix.to_owned()));
            }
        }
        Value::Blob(_) => {
            if let Some(mut text) = decode_datetime_blob(value, encoding) {
                let length = datetime_c_string(&text).len();
                text.truncate(length);
                if text.is_ascii() {
                    return std::borrow::Cow::Owned(Value::Text(text));
                }
            }
        }
        _ => {}
    }
    std::borrow::Cow::Borrowed(value)
}

/// Recognizes a clock-dependent date input after SQLite's text conversion.
#[doc(hidden)]
pub fn is_datetime_current_value(value: &Value, encoding: TextEncoding) -> bool {
    matches!(datetime_input_value(value, encoding).as_ref(), Value::Text(text)
        if is_datetime_current_text(text))
}

fn datetime_c_string(text: &str) -> &str {
    text.split_once('\0').map_or(text, |(prefix, _)| prefix)
}

/// Recognizes the explicit current-time input used by the date functions.
#[doc(hidden)]
pub fn is_datetime_now_text(text: &str) -> bool {
    text.eq_ignore_ascii_case("now")
}

fn is_datetime_subsec_text(text: &str) -> bool {
    text.eq_ignore_ascii_case("subsec") || text.eq_ignore_ascii_case("subsecond")
}

#[doc(hidden)]
pub fn is_datetime_current_text(text: &str) -> bool {
    is_datetime_now_text(text) || is_datetime_subsec_text(text)
}

pub fn parse_escape_char(s: &str) -> Result<char> {
    let mut chars = s.chars();
    let Some(c) = chars.next() else {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "ESCAPE expression must be a single character",
        ));
    };
    if chars.next().is_some() {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "ESCAPE expression must be a single character",
        ));
    }
    Ok(c)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LikeToken {
    Star,
    AnyOne,
    Literal(char),
}

#[derive(Debug, Clone)]
enum CompiledLikeKind {
    NeverMatch,
    MatchAll,
    ExactAscii(Box<[u8]>),
    PrefixAscii(Box<[u8]>),
    SuffixAscii(Box<[u8]>),
    PrefixSuffixAscii {
        prefix: Box<[u8]>,
        suffix: Box<[u8]>,
    },
    ContainsAsciiOne(u8),
    ContainsAsciiBmh {
        needle: Box<[u8]>,
        skip: Box<[usize; 256]>,
    },
    General(Box<[LikeToken]>),
}

/// Pre-compiled SQLite `LIKE` pattern with zero-allocation byte-slice matching and a pure
/// safe-Rust Boyer-Moore-Horspool `[usize; 256]` skip table for `%<ascii_literal>%`.
#[derive(Debug, Clone)]
pub struct CompiledLikePattern {
    kind: CompiledLikeKind,
    case_sensitive: bool,
}

impl CompiledLikePattern {
    pub fn compile(pattern: &str, escape: Option<char>, case_sensitive: bool) -> Self {
        let mut tokens: Vec<LikeToken> = Vec::with_capacity(pattern.len());
        let mut chars = pattern.chars();
        while let Some(ch) = chars.next() {
            if Some(ch) == escape {
                if let Some(escaped) = chars.next() {
                    tokens.push(LikeToken::Literal(escaped));
                } else {
                    // Trailing dangling escape char in SQLite LIKE (`func.c:patternCompare`) never matches.
                    return Self {
                        kind: CompiledLikeKind::NeverMatch,
                        case_sensitive,
                    };
                }
            } else if ch == '%' {
                if tokens.last() != Some(&LikeToken::Star) {
                    tokens.push(LikeToken::Star);
                }
            } else if ch == '_' {
                tokens.push(LikeToken::AnyOne);
            } else {
                tokens.push(LikeToken::Literal(ch));
            }
        }

        if tokens.as_slice() == [LikeToken::Star] {
            return Self {
                kind: CompiledLikeKind::MatchAll,
                case_sensitive,
            };
        }

        let fold_ascii = |b: u8| -> u8 {
            if case_sensitive {
                b
            } else {
                b.to_ascii_lowercase()
            }
        };

        let extract_ascii_lit = |slice: &[LikeToken]| -> Option<Box<[u8]>> {
            let mut out = Vec::with_capacity(slice.len());
            for tok in slice {
                match tok {
                    LikeToken::Literal(c) if c.is_ascii() => out.push(fold_ascii(*c as u8)),
                    _ => return None,
                }
            }
            Some(out.into_boxed_slice())
        };

        // `ExactAscii`: `lit` (including empty pattern `""`)
        if let Some(exact) = extract_ascii_lit(&tokens) {
            return Self {
                kind: CompiledLikeKind::ExactAscii(exact),
                case_sensitive,
            };
        }

        // `ContainsAscii`: `%lit%`
        if tokens.len() >= 3
            && tokens.first() == Some(&LikeToken::Star)
            && tokens.last() == Some(&LikeToken::Star)
            && let Some(needle) = extract_ascii_lit(&tokens[1..tokens.len() - 1])
        {
            if needle.len() == 1 {
                return Self {
                    kind: CompiledLikeKind::ContainsAsciiOne(needle[0]),
                    case_sensitive,
                };
            }
            let m = needle.len();
            let mut skip = Box::new([m; 256]);
            for i in 0..(m - 1) {
                let b = needle[i];
                let shift = m - 1 - i;
                skip[b as usize] = shift;
                if !case_sensitive && b.is_ascii_lowercase() {
                    skip[b.to_ascii_uppercase() as usize] = shift;
                }
            }
            return Self {
                kind: CompiledLikeKind::ContainsAsciiBmh { needle, skip },
                case_sensitive,
            };
        }

        // `PrefixAscii`: `lit%`
        if tokens.len() >= 2
            && tokens.last() == Some(&LikeToken::Star)
            && let Some(prefix) = extract_ascii_lit(&tokens[..tokens.len() - 1])
        {
            return Self {
                kind: CompiledLikeKind::PrefixAscii(prefix),
                case_sensitive,
            };
        }

        // `SuffixAscii`: `%lit`
        if tokens.len() >= 2
            && tokens.first() == Some(&LikeToken::Star)
            && let Some(suffix) = extract_ascii_lit(&tokens[1..])
        {
            return Self {
                kind: CompiledLikeKind::SuffixAscii(suffix),
                case_sensitive,
            };
        }

        // `PrefixSuffixAscii`: `pre%suf`
        if let Some((pre_toks, suf_toks)) = tokens.split_once(|t| *t == LikeToken::Star)
            && !pre_toks.is_empty()
            && !suf_toks.is_empty()
            && let (Some(prefix), Some(suffix)) = (
                extract_ascii_lit(pre_toks),
                extract_ascii_lit(suf_toks),
            )
        {
            return Self {
                kind: CompiledLikeKind::PrefixSuffixAscii { prefix, suffix },
                case_sensitive,
            };
        }

        Self {
            kind: CompiledLikeKind::General(tokens.into_boxed_slice()),
            case_sensitive,
        }
    }

    #[inline]
    fn eq_slice_folded(hay: &[u8], lower_needle: &[u8], case_sensitive: bool) -> bool {
        if hay.len() != lower_needle.len() {
            return false;
        }
        if case_sensitive {
            hay == lower_needle
        } else {
            for i in 0..lower_needle.len() {
                if hay[i].to_ascii_lowercase() != lower_needle[i] {
                    return false;
                }
            }
            true
        }
    }

    /// Evaluates this pre-compiled `LIKE` pattern directly on UTF-8 bytes with zero heap allocation
    /// for all ASCII fast-path shapes and valid UTF-8 general patterns.
    #[inline]
    pub fn matches_utf8_bytes(&self, haystack: &[u8]) -> bool {
        let cs = self.case_sensitive;
        match &self.kind {
            CompiledLikeKind::NeverMatch => false,
            CompiledLikeKind::MatchAll => true,
            CompiledLikeKind::ExactAscii(lit) => Self::eq_slice_folded(haystack, lit, cs),
            CompiledLikeKind::PrefixAscii(pre) => {
                haystack.len() >= pre.len()
                    && Self::eq_slice_folded(&haystack[..pre.len()], pre, cs)
            }
            CompiledLikeKind::SuffixAscii(suf) => {
                haystack.len() >= suf.len()
                    && Self::eq_slice_folded(&haystack[haystack.len() - suf.len()..], suf, cs)
            }
            CompiledLikeKind::PrefixSuffixAscii { prefix, suffix } => {
                haystack.len() >= prefix.len() + suffix.len()
                    && Self::eq_slice_folded(&haystack[..prefix.len()], prefix, cs)
                    && Self::eq_slice_folded(&haystack[haystack.len() - suffix.len()..], suffix, cs)
            }
            CompiledLikeKind::ContainsAsciiOne(target) => {
                let t = *target;
                if cs || !t.is_ascii_lowercase() {
                    haystack.contains(&t)
                } else {
                    let upper = t.to_ascii_uppercase();
                    for &b in haystack {
                        if b == t || b == upper {
                            return true;
                        }
                    }
                    false
                }
            }
            CompiledLikeKind::ContainsAsciiBmh { needle, skip } => {
                let m = needle.len();
                let n = haystack.len();
                if n < m {
                    return false;
                }
                let last_idx = m - 1;
                let last_b = needle[last_idx];
                let limit = n - m;
                let mut pos = 0usize;
                if !cs {
                    while pos <= limit {
                        let win = &haystack[pos..pos + m];
                        let hb = win[last_idx];
                        if hb.to_ascii_lowercase() == last_b {
                            let mut ok = true;
                            for k in 0..last_idx {
                                if win[k].to_ascii_lowercase() != needle[k] {
                                    ok = false;
                                    break;
                                }
                            }
                            if ok {
                                return true;
                            }
                        }
                        pos += skip[hb as usize];
                    }
                } else {
                    while pos <= limit {
                        let win = &haystack[pos..pos + m];
                        let hb = win[last_idx];
                        if hb == last_b && win[..last_idx] == needle[..last_idx] {
                            return true;
                        }
                        pos += skip[hb as usize];
                    }
                }
                false
            }
            CompiledLikeKind::General(tokens) => {
                if let Ok(s) = std::str::from_utf8(haystack) {
                    like_tokens_str(tokens, s, cs)
                } else {
                    let lossy = String::from_utf8_lossy(haystack);
                    like_tokens_str(tokens, &lossy, cs)
                }
            }
        }
    }

    #[inline]
    pub fn matches_str(&self, text: &str) -> bool {
        match &self.kind {
            CompiledLikeKind::General(tokens) => like_tokens_str(tokens, text, self.case_sensitive),
            _ => self.matches_utf8_bytes(text.as_bytes()),
        }
    }

    /// Evaluates this pre-compiled `LIKE` pattern directly on a borrowed [`sqliters_types::RawField`]
    /// inside a 4 KiB B-tree page buffer with zero heap allocation on UTF-8 text, blobs, and integers.
    #[inline]
    pub fn matches_raw_field(
        &self,
        field: sqliters_types::RawField<'_>,
        enc: TextEncoding,
    ) -> Option<bool> {
        match field {
            sqliters_types::RawField::Null => None,
            sqliters_types::RawField::Text(bytes) => {
                if enc == TextEncoding::Utf8 {
                    Some(self.matches_utf8_bytes(bytes))
                } else {
                    let decoded = enc.decode_bytes(bytes);
                    Some(self.matches_str(&decoded))
                }
            }
            sqliters_types::RawField::Blob(bytes) => Some(self.matches_utf8_bytes(bytes)),
            sqliters_types::RawField::Int(i) => {
                let mut buf = [0u8; 24];
                let slice = format_i64_into_stack(i, &mut buf);
                Some(self.matches_utf8_bytes(slice))
            }
            sqliters_types::RawField::Float(f) => {
                let s = sqliters_types::format_sqlite_real(f);
                Some(self.matches_str(&s))
            }
        }
    }
}

#[inline]
pub fn format_i64_into_stack(val: i64, buf: &mut [u8; 24]) -> &[u8] {
    if val == 0 {
        buf[23] = b'0';
        return &buf[23..24];
    }
    let neg = val < 0;
    let mut mag = val.unsigned_abs();
    let mut pos = 24usize;
    while mag > 0 {
        pos -= 1;
        buf[pos] = b'0' + (mag % 10) as u8;
        mag /= 10;
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    &buf[pos..24]
}

fn like_tokens_str(pat: &[LikeToken], mut txt: &str, case_sensitive: bool) -> bool {
    let mut pi = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_txt: &str = "";

    loop {
        if pi < pat.len() {
            match pat[pi] {
                LikeToken::Star => {
                    star_pi = Some(pi + 1);
                    star_txt = txt;
                    pi += 1;
                    continue;
                }
                LikeToken::AnyOne => {
                    let mut chars = txt.chars();
                    if chars.next().is_some() {
                        txt = chars.as_str();
                        pi += 1;
                        continue;
                    }
                }
                LikeToken::Literal(pc) => {
                    let mut chars = txt.chars();
                    if let Some(tc) = chars.next() {
                        let eq = if case_sensitive {
                            pc == tc
                        } else {
                            ascii_eq_nocase(pc, tc)
                        };
                        if eq {
                            txt = chars.as_str();
                            pi += 1;
                            continue;
                        }
                    }
                }
            }
        } else if txt.is_empty() {
            return true;
        }

        if let Some(spi) = star_pi {
            let mut chars = star_txt.chars();
            if chars.next().is_some() {
                star_txt = chars.as_str();
                txt = star_txt;
                pi = spi;
                continue;
            }
        }
        return false;
    }
}

/// SQLite `LIKE` matcher (`%` = 0+ chars, `_` = 1 char, ASCII case-insensitive).
/// `sqlite3_value_text()` of an argument as bytes: TEXT keeps the bytes it holds.
fn value_bytes_c(v: &Value) -> Vec<u8> {
    match v {
        Value::Text(s) => s.as_bytes().to_vec(),
        Value::RawText(b) | Value::Blob(b) => b.clone(),
        other => other.to_text_lossy().into_bytes(),
    }
}

pub fn sqlite_like_match(pattern: &str, text: &str, escape: Option<char>) -> bool {
    crate::func_c::like_compare(pattern.as_bytes(), text.as_bytes(), escape.map_or(0, u32::from))
}



#[inline]
fn ascii_eq_nocase(a: char, b: char) -> bool {
    if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(&b)
    } else {
        a == b
    }
}

/// SQLite `GLOB` matcher (`*` = 0+ chars, `?` = 1 char, `[abc]`/`[a-z]`/`[^a]` character classes, case-sensitive).
pub fn sqlite_glob_match(pattern: &str, text: &str) -> bool {
    crate::func_c::glob_compare(pattern.as_bytes(), text.as_bytes())
}


fn math_numeric_value(v: &Value) -> Option<Value> {
    match v {
        Value::Integer(i) => Some(Value::Integer(*i)),
        Value::Real(r) => Some(Value::Real(*r)),
        Value::Text(s) => sqliters_types::parse_numeric_text(s),
        Value::RawText(b) => sqliters_types::parse_numeric_text(&String::from_utf8_lossy(b)),
        Value::Null | Value::Blob(_) => None,
    }
}

fn math_real_arg(v: &Value) -> Option<f64> {
    match math_numeric_value(v)? {
        Value::Integer(i) => Some(i as f64),
        Value::Real(r) => Some(r),
        _ => None,
    }
}

// ============================================================================
// Aggregate Functions (`COUNT`, `SUM`, `TOTAL`, `AVG`, `MIN`, `MAX`, `GROUP_CONCAT`)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregateKind {
    CountStar,
    Count,
    Sum,
    Total,
    Avg,
    Min,
    Max,
    GroupConcat,
    JsonGroupArray,
    JsonbGroupArray,
    JsonGroupObject,
    JsonbGroupObject,
}

impl AggregateKind {
    pub fn from_name(name: &str, star_args: bool) -> Option<Self> {
        match name.to_ascii_uppercase().as_str() {
            "COUNT" if star_args => Some(Self::CountStar),
            "COUNT" => Some(Self::Count),
            "SUM" => Some(Self::Sum),
            "TOTAL" => Some(Self::Total),
            "AVG" => Some(Self::Avg),
            "MIN" => Some(Self::Min),
            "MAX" => Some(Self::Max),
            "GROUP_CONCAT" | "STRING_AGG" => Some(Self::GroupConcat),
            "JSON_GROUP_ARRAY" => Some(Self::JsonGroupArray),
            "JSONB_GROUP_ARRAY" => Some(Self::JsonbGroupArray),
            "JSON_GROUP_OBJECT" => Some(Self::JsonGroupObject),
            "JSONB_GROUP_OBJECT" => Some(Self::JsonbGroupObject),
            _ => None,
        }
    }

    #[inline]
    pub fn function_flags(self) -> FunctionFlags {
        match self {
            // WAGGREGATE() of json.c: SQLITE_SUBTYPE|SQLITE_RESULT_SUBTYPE for all four
            Self::JsonGroupArray
            | Self::JsonGroupObject
            | Self::JsonbGroupArray
            | Self::JsonbGroupObject => {
                FunctionFlags::DETERMINISTIC
                    | FunctionFlags::INNOCUOUS
                    | FunctionFlags::SUBTYPE
                    | FunctionFlags::RESULT_SUBTYPE
            }
            _ => FunctionFlags::DETERMINISTIC | FunctionFlags::INNOCUOUS,
        }
    }
}

/// `SumCtx` (func.c:1944, trunk 13c5b82): the sum of the integer inputs is `i_hi * 2^64 + i_lo`
/// (cannot overflow), `n_non_int` counts the non-integer inputs. The element count `nAll` is
/// kept by the owner (`AggregateAccumulator::count`, `FastSumAccum::count`).
#[derive(Debug, Clone, Default)]
pub(crate) struct SumCtx {
    r_sum: f64,
    r_err: f64,
    i_lo: i64,
    i_hi: i64,
    n_non_int: i64,
}

#[derive(Debug, Clone, Copy)]
enum SumNumeric {
    Int(i64),
    Float(f64),
}

impl SumCtx {
    #[inline]
    fn kbn_step(&mut self, r: f64) {
        let s = self.r_sum;
        let t = s + r;
        if s.abs() > r.abs() {
            self.r_err += (s - t) + r;
        } else {
            self.r_err += (r - t) + s;
        }
        self.r_sum = t;
    }

    #[inline]
    fn kbn_step_i64(&mut self, i_val: i64) {
        const SPLIT_LIMIT: i64 = 4_503_599_627_370_496; // 2^52
        if i_val <= -SPLIT_LIMIT || i_val >= SPLIT_LIMIT {
            let i_sm = i_val % 16_384;
            let i_big = i_val - i_sm;
            self.kbn_step(i_big as f64);
            self.kbn_step(i_sm as f64);
        } else {
            self.kbn_step(i_val as f64);
        }
    }

    #[inline]
    fn kbn_init(&mut self, i_val: i64) {
        const SPLIT_LIMIT: i64 = 4_503_599_627_370_496; // 2^52
        if i_val <= -SPLIT_LIMIT || i_val >= SPLIT_LIMIT {
            let i_sm = i_val % 16_384;
            self.r_sum = (i_val - i_sm) as f64;
            self.r_err = i_sm as f64;
        } else {
            self.r_sum = i_val as f64;
            self.r_err = 0.0;
        }
    }

    #[inline]
    fn classify_numeric(v: &Value, encoding: TextEncoding) -> Option<SumNumeric> {
        match v {
            Value::Null => None,
            Value::Integer(i) => Some(SumNumeric::Int(*i)),
            Value::Real(r) => Some(SumNumeric::Float(*r)),
            Value::RawText(_) => Some(SumNumeric::Float(v.to_real_lossy())),
            Value::Text(s) => match sqliters_types::parse_numeric_text(s) {
                Some(Value::Integer(i)) => Some(SumNumeric::Int(i)),
                Some(Value::Real(r)) => Some(SumNumeric::Float(r)),
                _ => Some(SumNumeric::Float(v.to_real_lossy())),
            },
            // sqlite3_value_numeric_type leaves BLOB intact. sumStep calls
            // sqlite3_value_double with this cell's encoding in its REAL arm.
            Value::Blob(bytes) => Some(SumNumeric::Float(
                sqliters_types::fp::sqlite_atof_with_encoding(bytes, encoding).0,
            )),
        }
    }

    /// `sumAddInt128()` (func.c:2014).
    #[inline]
    fn add_int128(&mut self, i_val: i64) {
        let x = match self.i_lo.checked_add(i_val) {
            Some(x) => x,
            None => {
                self.i_hi += if i_val > 0 { 1 } else { -1 };
                self.i_lo.wrapping_add(i_val)
            }
        };
        self.i_lo = x;
    }

    /// `sumSubInt128()` (func.c:2023).
    #[inline]
    fn sub_int128(&mut self, i_val: i64) {
        let x = match self.i_lo.checked_sub(i_val) {
            Some(x) => x,
            None => {
                self.i_hi -= if i_val > 0 { 1 } else { -1 };
                self.i_lo.wrapping_sub(i_val)
            }
        };
        self.i_lo = x;
    }

    /// `sumInt128ToDouble()` (func.c:2043): the double nearest to `i_hi * 2^64 + i_lo`.
    fn int128_to_double(&self) -> f64 {
        let mut h = (self.i_hi as u64).wrapping_sub((self.i_lo < 0) as u64);
        let mut l = self.i_lo as u64;
        let neg = (h as i64) < 0;
        if neg {
            l = (!l).wrapping_add(1);
            h = (!h).wrapping_add((l == 0) as u64);
        }
        let mut r = 1.0f64;
        while h != 0 {
            l = (l >> 1) | (h << 63) | (l & 1);
            h >>= 1;
            r *= 2.0;
        }
        r *= l as f64;
        if neg { -r } else { r }
    }

    /// `sumInitApprox()` (func.c:2067).
    fn init_approx(&mut self) {
        self.kbn_init(self.i_lo);
        if self.i_hi != 0 {
            self.kbn_step(self.i_hi as f64 * 18446744073709551616.0);
        }
    }

    /// `sumAsDouble()` (func.c:2076).
    fn as_double(&self) -> f64 {
        if self.n_non_int != 0 {
            let mut r = self.r_sum;
            if self.r_err.is_finite() {
                r += self.r_err;
            }
            r
        } else if self.i_hi == 0 {
            self.i_lo as f64
        } else {
            self.int128_to_double()
        }
    }

    /// `sumStep()` (func.c:2095) after `sqlite3_value_numeric_type()`.
    fn step_val(&mut self, v: &Value, encoding: TextEncoding) {
        let Some(num) = Self::classify_numeric(v, encoding) else {
            return;
        };
        match num {
            SumNumeric::Int(i) => {
                self.add_int128(i);
                if self.n_non_int != 0 {
                    self.kbn_step_i64(i);
                }
            }
            SumNumeric::Float(f) => {
                if self.n_non_int == 0 {
                    self.init_approx();
                }
                self.n_non_int += 1;
                self.kbn_step(f);
            }
        }
    }

    /// `sumInverse()` (func.c:2117) after `sqlite3_value_numeric_type()`.
    fn inverse_val(&mut self, v: &Value, encoding: TextEncoding) {
        let Some(num) = Self::classify_numeric(v, encoding) else {
            return;
        };
        match num {
            SumNumeric::Int(i) => {
                self.sub_int128(i);
                if self.n_non_int != 0 {
                    if i != i64::MIN {
                        self.kbn_step_i64(-i);
                    } else {
                        self.kbn_step_i64(i64::MAX);
                        self.kbn_step_i64(1);
                    }
                }
            }
            SumNumeric::Float(f) => {
                // Once the last non-integer value is removed, the result comes from the exact
                // integer sum again.
                debug_assert!(self.n_non_int > 0);
                self.n_non_int -= 1;
                self.kbn_step(-f);
            }
        }
    }

    /// `sumStep()` directly on a VDBE `Mem` register (zero allocation for `INT`/`REAL`).
    #[inline]
    pub(crate) fn step_mem(&mut self, m: &crate::vdbemem::Mem, encoding: TextEncoding) -> bool {
        let f = m.flags;
        if (f & crate::vdbemem::MEM_NULL) != 0 {
            return false;
        }
        if (f & crate::vdbemem::MEM_INT) != 0 {
            self.add_int128(m.i);
            if self.n_non_int != 0 {
                self.kbn_step_i64(m.i);
            }
            return true;
        }
        if (f & (crate::vdbemem::MEM_REAL | crate::vdbemem::MEM_INT_REAL)) != 0 {
            let r = if (f & crate::vdbemem::MEM_INT_REAL) != 0 { m.i as f64 } else { m.r };
            if self.n_non_int == 0 {
                self.init_approx();
            }
            self.n_non_int += 1;
            self.kbn_step(r);
            return true;
        }
        let v = m.to_value();
        self.step_val(&v, encoding);
        true
    }

    /// `sumInverse()` directly on a VDBE `Mem` register (zero allocation for `INT`/`REAL`).
    #[inline]
    pub(crate) fn inverse_mem(&mut self, m: &crate::vdbemem::Mem, encoding: TextEncoding) -> bool {
        let f = m.flags;
        if (f & crate::vdbemem::MEM_NULL) != 0 {
            return false;
        }
        if (f & crate::vdbemem::MEM_INT) != 0 {
            self.sub_int128(m.i);
            if self.n_non_int != 0 {
                if m.i != i64::MIN {
                    self.kbn_step_i64(-m.i);
                } else {
                    self.kbn_step_i64(i64::MAX);
                    self.kbn_step_i64(1);
                }
            }
            return true;
        }
        if (f & (crate::vdbemem::MEM_REAL | crate::vdbemem::MEM_INT_REAL)) != 0 {
            let r = if (f & crate::vdbemem::MEM_INT_REAL) != 0 { m.i as f64 } else { m.r };
            debug_assert!(self.n_non_int > 0);
            self.n_non_int -= 1;
            self.kbn_step(-r);
            return true;
        }
        let v = m.to_value();
        self.inverse_val(&v, encoding);
        true
    }

    /// `sumFinalize()` (func.c:2152) for `n_all > 0`.
    pub(crate) fn finalize_sum(&self, n_all: i64) -> Value {
        if n_all == 0 {
            Value::Null
        } else if self.n_non_int == 0 && self.i_hi == 0 {
            Value::Integer(self.i_lo)
        } else {
            Value::real(self.as_double())
        }
    }

    /// `avgFinalize()` (func.c:2165).
    pub(crate) fn finalize_avg(&self, n_all: i64) -> Value {
        if n_all == 0 {
            Value::Null
        } else {
            Value::real(self.as_double() / (n_all as f64))
        }
    }

    /// `totalFinalize()` (func.c:2173).
    pub(crate) fn finalize_total(&self) -> Value {
        Value::real(self.as_double())
    }
}

/// Zero-allocation streaming `SUM` / `TOTAL` / `AVG` accumulator sharing exact SQLite `SumCtx`
/// overflow and Kahan-Babuška-Neumaier floating-point semantics.
#[derive(Debug, Clone, Default)]
pub struct FastSumAccum {
    count: i64,
    ctx: SumCtx,
    encoding: TextEncoding,
}

impl FastSumAccum {
    #[inline]
    pub const fn new() -> Self {
        Self {
            count: 0,
            encoding: TextEncoding::Utf8,
            ctx: SumCtx {
                r_sum: 0.0,
                r_err: 0.0,
                i_lo: 0,
                i_hi: 0,
                n_non_int: 0,
            },
        }
    }

    #[inline]
    pub fn with_encoding(mut self, encoding: TextEncoding) -> Self {
        self.encoding = encoding;
        self
    }

    #[inline(always)]
    pub const fn count(&self) -> i64 {
        self.count
    }

    #[inline(always)]
    pub fn step_i64(&mut self, i: i64) {
        self.count += 1;
        self.ctx.add_int128(i);
        if self.ctx.n_non_int != 0 {
            self.ctx.kbn_step_i64(i);
        }
    }

    #[inline]
    pub fn step_f64(&mut self, f: f64) {
        if f.is_nan() {
            return;
        }
        self.count += 1;
        if self.ctx.n_non_int == 0 {
            self.ctx.init_approx();
        }
        self.ctx.n_non_int += 1;
        self.ctx.kbn_step(f);
    }

    #[inline]
    pub fn step_value(&mut self, v: &Value) {
        if v.is_null() {
            return;
        }
        self.count += 1;
        self.ctx.step_val(v, self.encoding);
    }

    #[inline]
    pub fn inverse_value(&mut self, v: &Value) {
        if v.is_null() {
            return;
        }
        self.count -= 1;
        self.ctx.inverse_val(v, self.encoding);
    }

    #[inline]
    pub fn step_raw_field(&mut self, field: sqliters_types::RawField<'_>, enc: TextEncoding) {
        match field {
            sqliters_types::RawField::Null => {}
            sqliters_types::RawField::Int(i) => self.step_i64(i),
            sqliters_types::RawField::Float(f) => self.step_f64(f),
            sqliters_types::RawField::Blob(bytes) => {
                self.step_f64(sqliters_types::fp::sqlite_atof_with_encoding(bytes, enc).0);
            }
            sqliters_types::RawField::Text(b) => {
                if enc == TextEncoding::Utf8
                    && let Ok(s) = std::str::from_utf8(b)
                {
                    match sqliters_types::parse_numeric_text(s) {
                        Some(Value::Integer(i)) => self.step_i64(i),
                        Some(Value::Real(r)) => self.step_f64(r),
                        _ => self.step_f64(sqliters_types::parse_leading_f64(s)),
                    }
                } else {
                    let owned = field.to_owned_value(enc);
                    self.step_value(&owned);
                }
            }
        }
    }

    #[inline]
    pub fn finalize_sum(&self) -> Result<Value> {
        Ok(self.ctx.finalize_sum(self.count))
    }

    #[inline]
    pub fn finalize_total(&self) -> Value {
        self.ctx.finalize_total()
    }

    #[inline]
    pub fn finalize_avg(&self) -> Value {
        self.ctx.finalize_avg(self.count)
    }
}

#[derive(Debug, Clone)]
pub struct AggregateAccumulator {
    kind: AggregateKind,
    distinct: bool,
    collation: Collation,
    encoding: TextEncoding,
    seen: HashSet<Vec<u8>>,
    seen_collated: Vec<Value>,
    count: i64,
    sum_ctx: SumCtx,
    best: Option<Value>,
    /// `GroupConcatCtx.str` (func.c:2270): a `StrAccum` whose `mxAlloc` is zero until the first step
    concat_buf: crate::printf::StrAccum,
    concat_count: usize,
    concat_sep_lens: VecDeque<usize>,
    json_accum: Option<Box<JsonGroupAccum>>,
}

/// Key under which `agg(DISTINCT x)` remembers a value with the BINARY collation. C keeps the
/// values in an index, where an INTEGER and a REAL of the same numeric value are one key
/// (`sqlite3VdbeRecordCompare`), so `1` and `1.0` are one distinct value.
fn distinct_binary_key(v: &Value) -> Vec<u8> {
    if let Value::Real(r) = v
        && *r >= -9_223_372_036_854_775_808.0
        && *r < 9_223_372_036_854_775_808.0
    {
        let i = *r as i64;
        if (i as f64) == *r && sqliters_types::cmp_int_float(i, *r).is_eq() {
            return sqliters_types::encode_record(&[Value::Integer(i)]);
        }
    }
    sqliters_types::encode_record(std::slice::from_ref(v))
}

#[inline]
fn value_to_text_bytes_in_encoding<'a>(v: &'a Value, encoding: TextEncoding) -> std::borrow::Cow<'a, [u8]> {
    match v {
        Value::Text(s) => std::borrow::Cow::Borrowed(s.as_bytes()),
        Value::RawText(b) => std::borrow::Cow::Borrowed(b.as_slice()),
        Value::Blob(b) if encoding == TextEncoding::Utf8 => std::borrow::Cow::Borrowed(b.as_slice()),
        Value::Blob(b) => std::borrow::Cow::Owned(encoding.decode_bytes(b).into_bytes()),
        other => std::borrow::Cow::Owned(other.to_text_lossy().into_bytes()),
    }
}

impl AggregateAccumulator {
    pub fn new(kind: AggregateKind, distinct: bool) -> Self {
        Self::new_with_collation(kind, distinct, Collation::Binary)
    }

    pub fn new_with_collation(kind: AggregateKind, distinct: bool, collation: Collation) -> Self {
        let json_accum = match kind {
            AggregateKind::JsonGroupArray => Some(Box::new(JsonGroupAccum::new_array(false))),
            AggregateKind::JsonbGroupArray => Some(Box::new(JsonGroupAccum::new_array(true))),
            AggregateKind::JsonGroupObject => Some(Box::new(JsonGroupAccum::new_object(false))),
            AggregateKind::JsonbGroupObject => Some(Box::new(JsonGroupAccum::new_object(true))),
            _ => None,
        };
        Self {
            kind,
            distinct,
            collation,
            encoding: TextEncoding::Utf8,
            seen: HashSet::new(),
            seen_collated: Vec::new(),
            count: 0,
            sum_ctx: SumCtx::default(),
            best: None,
            concat_buf: crate::printf::StrAccum::new(0, 0),
            concat_count: 0,
            concat_sep_lens: VecDeque::new(),
            json_accum,
        }
    }

    #[inline]
    pub fn with_encoding(mut self, encoding: TextEncoding) -> Self {
        self.encoding = encoding;
        self
    }

    #[inline]
    pub fn kind(&self) -> AggregateKind {
        self.kind
    }

    /// Returns `true` if this accumulator supports O(1) sliding-frame row removal via
    /// [`Self::inverse`] (`xInverse` in `sqlite/src/func.c` / `json.c`).
    #[inline]
    pub fn supports_inverse(&self) -> bool {
        !self.distinct
            && matches!(
                self.kind,
                AggregateKind::CountStar
                    | AggregateKind::Count
                    | AggregateKind::Sum
                    | AggregateKind::Total
                    | AggregateKind::Avg
                    | AggregateKind::GroupConcat
                    | AggregateKind::JsonGroupArray
                    | AggregateKind::JsonbGroupArray
                    | AggregateKind::JsonGroupObject
                    | AggregateKind::JsonbGroupObject
            )
    }

    /// Feeds one row with [`RuntimeValue`] subtype tags preserved (`JSON_SUBTYPE = 74`).
    pub fn step_rt(&mut self, args: &[RuntimeValue]) -> Result<()> {
        let coll = self.collation;
        let enc = self.encoding;
        self.step_rt_with_cmp(args, |a, b| Ok(a.cmp_sqlite_with_encoding(b, coll, enc)))
    }

    /// Feeds one row with [`RuntimeValue`] subtype tags preserved and a fallible comparator.
    pub fn step_rt_with_cmp<F>(&mut self, args: &[RuntimeValue], cmp_fn: F) -> Result<()>
    where
        F: FnOnce(&Value, &Value) -> Result<std::cmp::Ordering>,
    {
        if let Some(jacc) = &mut self.json_accum {
            if self.distinct {
                let Some(first) = args.first().map(|rv| &rv.value) else {
                    return Ok(());
                };
                if self.collation == Collation::Binary {
                    let key = distinct_binary_key(first);
                    if !self.seen.insert(key) {
                        return Ok(());
                    }
                } else {
                    let already = if first.is_null() {
                        self.seen_collated.iter().any(Value::is_null)
                    } else {
                        self.seen_collated
                            .iter()
                            .any(|v| !v.is_null() && v.cmp_sqlite(first, self.collation).is_eq())
                    };
                    if already {
                        return Ok(());
                    }
                    self.seen_collated.push(first.clone());
                }
            }
            return jacc.step(args);
        }
        let plain: Vec<Value> = args.iter().map(RuntimeValue::value_with_raw_text).collect();
        self.step_with_cmp(&plain, cmp_fn)
    }

    pub fn step(&mut self, args: &[Value]) -> Result<()> {
        let coll = self.collation;
        let enc = self.encoding;
        self.step_with_cmp(args, |a, b| Ok(a.cmp_sqlite_with_encoding(b, coll, enc)))
    }

    /// Feeds one row into this accumulator using a fallible value comparator `cmp_fn`
    /// (supporting custom connection collations on `MIN` / `MAX`).
    pub fn step_with_cmp<F>(&mut self, args: &[Value], cmp_fn: F) -> Result<()>
    where
        F: FnOnce(&Value, &Value) -> Result<std::cmp::Ordering>,
    {
        if self.json_accum.is_some() {
            let rt_args: Vec<RuntimeValue> =
                args.iter().cloned().map(RuntimeValue::plain).collect();
            return self.step_rt_with_cmp(&rt_args, cmp_fn);
        }
        if self.kind == AggregateKind::CountStar {
            self.count += 1;
            return Ok(());
        }
        let Some(first) = args.first() else {
            return Ok(());
        };
        if first.is_null() {
            return Ok(());
        }
        if self.distinct {
            if self.collation == Collation::Binary {
                let key = distinct_binary_key(first);
                if !self.seen.insert(key) {
                    return Ok(());
                }
            } else {
                if self
                    .seen_collated
                    .iter()
                    .any(|v| v.cmp_sqlite(first, self.collation).is_eq())
                {
                    return Ok(());
                }
                self.seen_collated.push(first.clone());
            }
        }

        match self.kind {
            AggregateKind::CountStar => unreachable!(),
            AggregateKind::Count => {
                self.count += 1;
            }
            AggregateKind::Sum | AggregateKind::Total | AggregateKind::Avg => {
                self.count += 1;
                self.sum_ctx.step_val(first, self.encoding);
            }
            AggregateKind::Min => {
                let replace = match &self.best {
                    None => true,
                    Some(cur) => cmp_fn(first, cur)?.is_lt(),
                };
                if replace {
                    self.best = Some(first.clone());
                }
            }
            AggregateKind::Max => {
                let replace = match &self.best {
                    None => true,
                    Some(cur) => cmp_fn(first, cur)?.is_gt(),
                };
                if replace {
                    self.best = Some(first.clone());
                }
            }
            AggregateKind::GroupConcat => {
                // Match `groupConcatStep` (`sqlite/src/func.c:2206-2274`):
                // 1-arg uses ","; 2-arg with NULL separator uses "" (`nSep = 0`).
                // func.c:2299-2356: `firstTerm = str.mxAlloc==0; str.mxAlloc = aLimit[SQLITE_LIMIT_LENGTH]`; the separator
                // and the value are appended to the accumulator, whose Enlarge decides TOOBIG
                let text = value_to_text_bytes_in_encoding(first, self.encoding);
                self.concat_buf.set_mx_alloc(usize::try_from(current_length_limit()).unwrap_or(0));
                if self.concat_count == 0 {
                    self.concat_count = 1;
                } else {
                    let sep: std::borrow::Cow<'_, [u8]> = match args.get(1) {
                        None => std::borrow::Cow::Borrowed(b","),
                        Some(Value::Null) => std::borrow::Cow::Borrowed(b""),
                        Some(v) => value_to_text_bytes_in_encoding(v, self.encoding),
                    };
                    self.concat_sep_lens.push_back(sep.len());
                    // argc==1: sqlite3_str_appendchar(&str, 1, ','); argc==2: append(zSep, nSep) unless zSep is NULL
                    if args.len() == 1 {
                        self.concat_buf.append_char(1, b',');
                    } else if !matches!(args.get(1), Some(Value::Null)) {
                        self.concat_buf.append(&sep);
                    }
                    self.concat_count += 1;
                }
                self.concat_buf.append(&text);
            }
            AggregateKind::JsonGroupArray
            | AggregateKind::JsonbGroupArray
            | AggregateKind::JsonGroupObject
            | AggregateKind::JsonbGroupObject => unreachable!(),
        }
        Ok(())
    }

    /// Removes a departing window-frame row with [`RuntimeValue`] args (`xInverse`).
    pub fn inverse_rt(&mut self, args: &[RuntimeValue]) -> Result<()> {
        if !self.supports_inverse() {
            return Err(SqliteError::misuse(
                "aggregate accumulator does not support inverse",
            ));
        }
        if let Some(jacc) = &mut self.json_accum {
            jacc.inverse();
            return Ok(());
        }
        let plain: Vec<Value> = args.iter().map(RuntimeValue::value_with_raw_text).collect();
        self.inverse(&plain)
    }

    /// Removes a departing window-frame row from this accumulator (`xInverse` in `sqlite/src/func.c`).
    pub fn inverse(&mut self, args: &[Value]) -> Result<()> {
        if !self.supports_inverse() {
            return Err(SqliteError::misuse(
                "aggregate accumulator does not support inverse",
            ));
        }
        if let Some(jacc) = &mut self.json_accum {
            jacc.inverse();
            return Ok(());
        }
        match self.kind {
            AggregateKind::CountStar => {
                self.count -= 1;
            }
            AggregateKind::Count => {
                if let Some(first) = args.first()
                    && !first.is_null()
                {
                    self.count -= 1;
                }
            }
            AggregateKind::Sum | AggregateKind::Total | AggregateKind::Avg => {
                if let Some(first) = args.first()
                    && !first.is_null()
                {
                    self.count -= 1;
                    self.sum_ctx.inverse_val(first, self.encoding);
                }
            }
            AggregateKind::GroupConcat => {
                let Some(first) = args.first() else {
                    return Ok(());
                };
                if first.is_null() {
                    return Ok(());
                }
                let val_len = value_to_text_bytes_in_encoding(first, self.encoding).len();
                self.concat_count = self.concat_count.saturating_sub(1);
                let sep_len = self.concat_sep_lens.pop_front().unwrap_or(0);
                // func.c:2390-2400 groupConcatInverse: nChar -= nVS (memmove); `if( nAccum==0 ) mxAlloc = 0`
                self.concat_buf.remove_front(val_len + sep_len);
                if self.concat_count == 0 {
                    self.concat_buf.set_mx_alloc(0);
                }
            }
            AggregateKind::Min | AggregateKind::Max => {
                return Err(SqliteError::misuse(
                    "min/max accumulator does not support inverse",
                ));
            }
            AggregateKind::JsonGroupArray
            | AggregateKind::JsonbGroupArray
            | AggregateKind::JsonGroupObject
            | AggregateKind::JsonbGroupObject => unreachable!(),
        }
        Ok(())
    }

    /// Reads the current window value with [`RuntimeValue`] subtype preserved (`xValue`).
    pub fn value_rt(&self) -> Result<RuntimeValue> {
        if let Some(jacc) = &self.json_accum {
            return jacc.compute();
        }
        Ok(RuntimeValue::plain(self.value()?))
    }

    pub fn finalize_rt(&self) -> Result<RuntimeValue> {
        self.value_rt()
    }

    /// Reads the current window value without consuming or resetting accumulator state (`xValue`).
    pub fn value(&self) -> Result<Value> {
        if let Some(jacc) = &self.json_accum {
            return jacc.compute().map(|rv| rv.value_with_raw_text());
        }
        match self.kind {
            AggregateKind::CountStar | AggregateKind::Count => Ok(Value::Integer(self.count)),
            AggregateKind::Sum => Ok(self.sum_ctx.finalize_sum(self.count)),
            AggregateKind::Total => Ok(self.sum_ctx.finalize_total()),
            AggregateKind::Avg => Ok(self.sum_ctx.finalize_avg(self.count)),
            AggregateKind::Min | AggregateKind::Max => Ok(self.best.clone().unwrap_or(Value::Null)),
            AggregateKind::GroupConcat => {
                if self.concat_count == 0 {
                    Ok(Value::Null)
                } else if self.concat_buf.acc_error != 0 {
                    // sqlite3_result_str(): accError TOOBIG is sqlite3_result_error_toobig(), NOMEM is nomem
                    if self.concat_buf.acc_error == crate::printf::ACC_NOMEM {
                        Err(SqliteError::new(ErrorCode::NoMem, "out of memory"))
                    } else {
                        Err(SqliteError::new(ErrorCode::TooBig, "string or blob too big"))
                    }
                } else {
                    Ok(Value::from_utf8_or_raw(self.concat_buf.value().to_vec()))
                }
            }
            AggregateKind::JsonGroupArray
            | AggregateKind::JsonbGroupArray
            | AggregateKind::JsonGroupObject
            | AggregateKind::JsonbGroupObject => unreachable!(),
        }
    }

    pub fn finalize(&self) -> Result<Value> {
        self.value()
    }
}

/// Reusable table of open built-in [`AggregateAccumulator`] instances backing
/// [`sqliters_types::ExecutionServices`] (`agg_open`, `agg_step`, `agg_value`, `agg_inverse`, `agg_finalize`).
#[derive(Debug, Default, Clone)]
pub struct AccumulatorTable {
    slots: Vec<Option<(String, FunctionFlags, AggregateAccumulator)>>,
}

impl AccumulatorTable {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open(
        &mut self,
        name: &str,
        arity: usize,
        distinct: bool,
        collation: Collation,
        encoding: TextEncoding,
    ) -> Result<AggregateStepId> {
        let upper = name.to_ascii_uppercase();
        let kind = match (upper.as_str(), arity) {
            ("COUNT", 0) => AggregateKind::CountStar,
            ("COUNT", 1) => AggregateKind::Count,
            ("SUM", 1) => AggregateKind::Sum,
            ("TOTAL", 1) => AggregateKind::Total,
            ("AVG", 1) => AggregateKind::Avg,
            ("MIN", 1) => AggregateKind::Min,
            ("MAX", 1) => AggregateKind::Max,
            ("GROUP_CONCAT", 1 | 2) | ("STRING_AGG", 2) => AggregateKind::GroupConcat,
            ("JSON_GROUP_ARRAY", 1) => AggregateKind::JsonGroupArray,
            ("JSONB_GROUP_ARRAY", 1) => AggregateKind::JsonbGroupArray,
            ("JSON_GROUP_OBJECT", 2) => AggregateKind::JsonGroupObject,
            ("JSONB_GROUP_OBJECT", 2) => AggregateKind::JsonbGroupObject,
            (
                "COUNT" | "SUM" | "TOTAL" | "AVG" | "MIN" | "MAX" | "GROUP_CONCAT" | "STRING_AGG"
                | "JSON_GROUP_ARRAY" | "JSONB_GROUP_ARRAY" | "JSON_GROUP_OBJECT"
                | "JSONB_GROUP_OBJECT",
                _,
            ) => {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("wrong number of arguments to function {name}()"),
                ));
            }
            _ => {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("no such function: {name}"),
                ));
            }
        };
        let acc = AggregateAccumulator::new_with_collation(kind, distinct, collation)
            .with_encoding(encoding);
        let flags = kind.function_flags();
        let entry = (name.to_ascii_lowercase(), flags, acc);
        if let Some((idx, slot)) = self.slots.iter_mut().enumerate().find(|(_, s)| s.is_none()) {
            *slot = Some(entry);
            Ok(AggregateStepId(idx))
        } else {
            let idx = self.slots.len();
            self.slots.push(Some(entry));
            Ok(AggregateStepId(idx))
        }
    }

    #[inline]
    pub fn supports_inverse(&self, id: AggregateStepId) -> bool {
        self.slots
            .get(id.0)
            .and_then(Option::as_ref)
            .is_some_and(|(_, _, acc)| acc.supports_inverse())
    }

    pub fn step(&mut self, id: AggregateStepId, args: &[RuntimeValue]) -> Result<()> {
        let Some(Some((_, flags, acc))) = self.slots.get_mut(id.0) else {
            return Err(SqliteError::misuse(
                "aggregate step on unopened accumulator",
            ));
        };
        let mut scratch = Vec::new();
        let filtered = strip_unsubscribed_subtypes(*flags, args, &mut scratch);
        acc.step_rt(filtered)
    }

    pub fn value(&self, id: AggregateStepId, strict_subtype: bool) -> Result<RuntimeValue> {
        let Some(Some((name, flags, acc))) = self.slots.get(id.0) else {
            return Err(SqliteError::misuse(
                "aggregate value on unopened accumulator",
            ));
        };
        let rv = acc.value_rt()?;
        enforce_result_subtype_contract(name, *flags, strict_subtype, rv)
    }

    pub fn inverse(&mut self, id: AggregateStepId, args: &[RuntimeValue]) -> Result<()> {
        let Some(Some((_, flags, acc))) = self.slots.get_mut(id.0) else {
            return Err(SqliteError::misuse(
                "aggregate inverse on unopened accumulator",
            ));
        };
        let mut scratch = Vec::new();
        let filtered = strip_unsubscribed_subtypes(*flags, args, &mut scratch);
        acc.inverse_rt(filtered)
    }

    pub fn finalize(&mut self, id: AggregateStepId, strict_subtype: bool) -> Result<RuntimeValue> {
        let Some(slot) = self.slots.get_mut(id.0) else {
            return Err(SqliteError::misuse(
                "aggregate finalize on unopened accumulator",
            ));
        };
        let Some((name, flags, acc)) = slot.take() else {
            return Err(SqliteError::misuse(
                "aggregate finalize on unopened accumulator",
            ));
        };
        let rv = acc.finalize_rt()?;
        enforce_result_subtype_contract(&name, flags, strict_subtype, rv)
    }
}

pub use sqliters_types::limits::{current_length_limit, set_current_length_limit};

thread_local! {
    /// testfixture's `sqlite3_like_count` (func.c, SQLITE_TEST): pattern comparisons likeFunc()
    /// has run on this thread and the harness has not yet taken.
    static LIKE_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// `sqlite3_like_count++` in likeFunc(), counted when both the pattern and the string are
/// non-NULL and patternCompare() runs.
#[inline]
pub fn note_like_compare() {
    LIKE_COUNT.with(|c| c.set(c.get() + 1));
}

thread_local! {
    /// testfixture's `sqlite3_search_count` (vdbe.c, SQLITE_TEST) since the harness last took it.
    static SEARCH_COUNT: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// `sqlite3_search_count += delta`: +1 for each OP_SeekGE/GT/LE/LT that seeks and each
/// OP_Next / OP_Prev / OP_SorterNext that finds a row, -1 for each OP_Sort / OP_SorterSort.
#[inline]
pub fn note_search(delta: i64) {
    SEARCH_COUNT.with(|c| c.set(c.get() + delta));
}

thread_local! {
    /// testfixture's `sqlite3_sort_count` (vdbe.c:79, 6586, SQLITE_TEST) since the harness last took it.
    static SORT_COUNT: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// `sqlite3_sort_count++`: each OP_Sort / OP_SorterSort the machine runs (vdbe.c:6586).
#[inline]
pub fn note_sort() {
    SORT_COUNT.with(|c| c.set(c.get() + 1));
}

/// The `sqlite3_sort_count` change since the last call.
pub fn take_sort_count() -> i64 {
    SORT_COUNT.with(|c| c.replace(0))
}

thread_local! {
    /// testfixture's `sqlite3_max_blobsize` (vdbe.c:90, SQLITE_TEST) since the harness last took it.
    static MAX_BLOBSIZE: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
}

/// `UPDATE_MAX_BLOBSIZE(p)` (vdbe.c:91-95): the size of the largest MEM_Str or MEM_Blob
/// a VDBE opcode has produced.
#[inline]
pub(crate) fn note_max_blobsize(m: &crate::vdbemem::Mem) {
    if m.flags & (crate::vdbemem::MEM_STR | crate::vdbemem::MEM_BLOB) != 0 {
        MAX_BLOBSIZE.with(|c| {
            if m.z.len() as i64 > i64::from(c.get()) {
                c.set(m.z.len().min(i32::MAX as usize) as i32);
            }
        });
    }
}

/// The largest size noted since the last call (0 when none).
pub fn take_max_blobsize() -> i32 {
    MAX_BLOBSIZE.with(|c| c.replace(0))
}

thread_local! {
    /// testfixture's `sqlite3_interrupt_count` (vdbe.c, SQLITE_TEST): when it is above 0 every
    /// opcode the machine runs takes one off, and the one that takes it to 0 interrupts the
    /// connection.
    static INTERRUPT_COUNT: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// Sets `sqlite3_interrupt_count` (the harness links it to `::sqlite_interrupt_count`).
pub fn set_test_interrupt_count(n: i64) {
    INTERRUPT_COUNT.with(|c| c.set(n));
}

/// The current `sqlite3_interrupt_count`.
pub fn test_interrupt_count() -> i64 {
    INTERRUPT_COUNT.with(std::cell::Cell::get)
}

/// One opcode: "if( sqlite3_interrupt_count>0 ){ sqlite3_interrupt_count--; if(
/// sqlite3_interrupt_count==0 ){ sqlite3_interrupt(db); } }" - `true` when it interrupts.
#[inline]
pub(crate) fn test_interrupt_tick() -> bool {
    INTERRUPT_COUNT.with(|c| {
        let n = c.get();
        if n > 0 {
            c.set(n - 1);
            n == 1
        } else {
            false
        }
    })
}

thread_local! {
    /// testfixture's `sqlite3_found_count` (vdbe.c, SQLITE_TEST) since the harness last took it.
    static FOUND_COUNT: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// `sqlite3_found_count++`: each OP_Found, OP_NotFound and OP_IfNoHope that falls through
/// into them (not OP_NoConflict).
#[inline]
pub fn note_found() {
    FOUND_COUNT.with(|c| c.set(c.get() + 1));
}

/// The `sqlite3_found_count` change since the last call.
pub fn take_found_count() -> i64 {
    FOUND_COUNT.with(|c| c.replace(0))
}

/// The `sqlite3_search_count` change since the last call.
pub fn take_search_count() -> i64 {
    SEARCH_COUNT.with(|c| c.replace(0))
}

/// The likeFunc() comparisons counted since the last call (testfixture's `sqlite_like_count`).
pub fn take_like_compare_count() -> u64 {
    LIKE_COUNT.with(|c| c.replace(0))
}
