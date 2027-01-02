//! Port of SQLite's `ext/vec1` vector ANN search extension (`sqlite/ext/vec1/vec1.c`).
//!
//! Gated behind the default-OFF Cargo feature `vec1`. Pure safe Rust (`#![forbid(unsafe_code)]`,
//! `std` only), following the exact scalar C implementation in `vec1.c`.
#![forbid(unsafe_code)]

pub mod math;
pub mod meta;
pub mod train;
pub mod vtab;

use std::sync::{Arc, Mutex};

use sqliters_types::{ErrorCode, FunctionFlags, Result, RuntimeValue, SqliteError, Value};

use crate::{Connection, ConnectionInner, ScopedScalarSql, StepResult};
use math::{
    VEC1_DISTANCE_COS, VEC1_DISTANCE_L2, VEC1_MAX_NTHREAD, VEC1_QUANTIZE_BQ, VEC1_QUANTIZE_NONE,
    VEC1_QUANTIZE_OPQ, VEC1_QUANTIZE_PQ, VEC1_QUERY_DEFAULT_NPROBE, VEC1_VERSION,
    bytes_to_f32_vec, charge_bytes, cos_dist, f32_slice_to_byte_vec, l2_dist, nomem,
};
use meta::{SQLITE_BLOB, SQLITE_FLOAT, SQLITE_INTEGER, SQLITE_NULL, SQLITE_TEXT};

// ============================================================================
// Per-connection shared state (`Vec1TabList`, `vec1.c:321-329`)
// ============================================================================

/// Per-connection transient configuration and registry of connected `vec1` tables.
pub struct Vec1TabList {
    pub n_thread: i32,
    pub n_probe_arg: f64,
    pub b_hw_timer: bool,
    pub next_id: u64,
    /// Connected `vec1` tables in LIFO order (most recently connected at index 0,
    /// matching C's singly-linked `pTabList->pFirst` prepending).
    pub tables: Vec<(u64, Arc<Mutex<vtab::Vec1TabInner>>)>,
}

impl Default for Vec1TabList {
    fn default() -> Self {
        Self::new()
    }
}

impl Vec1TabList {
    pub fn new() -> Self {
        Self {
            n_thread: 1,
            n_probe_arg: VEC1_QUERY_DEFAULT_NPROBE,
            b_hw_timer: has_hardware_timer(),
            next_id: 1,
            tables: Vec::new(),
        }
    }

    pub fn add_table(&mut self, inner: Arc<Mutex<vtab::Vec1TabInner>>) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.tables.insert(0, (id, inner));
        id
    }

    pub fn remove_table(&mut self, id: u64) {
        self.tables.retain(|(tid, _)| *tid != id);
    }
}

/// Safe scalar build has no inline `rdtscp`/`cntvct_el0` assembly (`vec1HasHardwareTimer`,
/// `vec1.c:269` under `__STRICT_ANSI__` / portable scalar).
#[inline]
pub const fn has_hardware_timer() -> bool {
    false
}

#[inline]
pub const fn hardware_timer() -> u64 {
    0
}

// ============================================================================
// SQLite numeric-type & JSON config parsing helpers (`vec1.c:1001-1070, 3024-3130`)
// ============================================================================

/// Emulates `sqlite3_value_numeric_type(pVal)` (`vdbeapi.c`) returning
/// `(e_type, i_val, f_val)`.
pub fn value_numeric_type(val: &Value) -> (u8, i64, f64) {
    match val {
        Value::Null => (SQLITE_NULL, 0, 0.0),
        Value::Blob(_) => (SQLITE_BLOB, 0, 0.0),
        Value::Integer(i) => (SQLITE_INTEGER, *i, *i as f64),
        Value::Real(f) => (SQLITE_FLOAT, *f as i64, *f),
        Value::Text(s) => text_numeric_type(s.as_bytes()),
        Value::RawText(b) => text_numeric_type(b),
    }
}

fn text_numeric_type(bytes: &[u8]) -> (u8, i64, f64) {
    let (ival, irc) = sqliters_types::fp::sqlite_atoi64(bytes);
    if irc == 0 {
        return (SQLITE_INTEGER, ival, ival as f64);
    }
    let (fval, frc) = sqliters_types::fp::sqlite_atof(bytes);
    if frc > 0 {
        return (SQLITE_FLOAT, fval as i64, fval);
    }
    (SQLITE_TEXT, 0, 0.0)
}

/// Emulates `sqlite3_value_int(pVal)` (`vdbeapi.c`).
pub fn value_int(val: &Value) -> i32 {
    value_int64(val) as i32
}

/// Emulates `sqlite3_value_int64(pVal)` (`vdbeapi.c`).
pub fn value_int64(val: &Value) -> i64 {
    match val {
        Value::Null => 0,
        Value::Integer(i) => *i,
        Value::Real(f) => *f as i64,
        Value::Text(s) => sqliters_types::fp::sqlite_atoi64(s.as_bytes()).0,
        Value::RawText(b) => sqliters_types::fp::sqlite_atoi64(b).0,
        Value::Blob(b) => sqliters_types::fp::sqlite_atoi64(b).0,
    }
}

/// Emulates `sqlite3_value_double(pVal)` (`vdbeapi.c`).
pub fn value_double(val: &Value) -> f64 {
    match val {
        Value::Null => 0.0,
        Value::Integer(i) => *i as f64,
        Value::Real(f) => *f,
        Value::Text(s) => sqliters_types::fp::sqlite_atof(s.as_bytes()).0,
        Value::RawText(b) => sqliters_types::fp::sqlite_atof(b).0,
        Value::Blob(b) => sqliters_types::fp::sqlite_atof(b).0,
    }
}

/// Parsed JSON config entry passed to `vec1ParseJsonConfig` callbacks.
pub struct JsonCfgEntry<'a> {
    pub key: &'a str,
    pub e_type: u8,
    pub i_val: i64,
    pub f_val: f64,
    pub z_val: String,
}

/// Process rows of `SELECT key, value FROM json_each(?)` (`vec1ParseJsonConfig`, `vec1.c:1001`).
pub fn parse_json_config_rows<F>(rows: Vec<Vec<Value>>, mut cb: F) -> Result<()>
where
    F: FnMut(&JsonCfgEntry<'_>) -> Result<()>,
{
    for row in rows {
        let key = row.first().map(Value::to_text_lossy).unwrap_or_default();
        let val = row.get(1).unwrap_or(&Value::Null);
        let (mut e_type, mut i_val, mut f_val) = value_numeric_type(val);
        match e_type {
            SQLITE_INTEGER => {
                f_val = i_val as f64;
            }
            SQLITE_FLOAT => {
                if f_val.is_finite()
                    && f_val >= (i64::MIN as f64)
                    && f_val < 9223372036854775808.0
                    && f_val == (f_val as i64) as f64
                {
                    i_val = f_val as i64;
                    e_type = SQLITE_INTEGER;
                }
            }
            SQLITE_TEXT => {}
            _ => {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "vec1: null value in json object",
                ));
            }
        }
        let z_val = val.to_text_lossy();
        let entry = JsonCfgEntry {
            key: &key,
            e_type,
            i_val,
            f_val,
            z_val,
        };
        cb(&entry)?;
    }
    Ok(())
}

/// Run `SELECT key, value FROM json_each(?)` through `ScopedScalarSql` (`vec1TrainStep`).
pub fn parse_json_config_scoped<F>(
    sql: &mut dyn ScopedScalarSql,
    z_json: &str,
    cb: F,
) -> Result<()>
where
    F: FnMut(&JsonCfgEntry<'_>) -> Result<()>,
{
    let mut stmt = sql.prepare_stmt(
        "SELECT key, value FROM json_each(?)",
        crate::PrepareMode::V2,
        0,
    )?;
    let _guard = crate::LentBindGuard::enter();
    stmt.bind_text(1, z_json)?;
    drop(_guard);
    let mut rows = Vec::new();
    let mut step_err = None;
    loop {
        match sql.step_stmt(&mut stmt) {
            Ok(StepResult::Row(row)) => {
                let k = row.values.first().cloned().unwrap_or(Value::Null);
                let v = row.values.get(1).cloned().unwrap_or(Value::Null);
                rows.push(vec![k, v]);
            }
            Ok(StepResult::Done) => break,
            Err(e) => {
                step_err = Some(e);
                break;
            }
        }
    }
    let fin_res = sql.finalize_stmt(stmt);
    if let Some(e) = step_err {
        return Err(e);
    }
    fin_res?;
    parse_json_config_rows(rows, cb)
}

/// Run `SELECT key, value FROM json_each(?)` through `VTabHostContext`.
pub fn parse_json_config_vtab<F>(
    ctx: &mut dyn sqliters_types::VTabHostContext,
    z_json: &str,
    cb: F,
) -> Result<()>
where
    F: FnMut(&JsonCfgEntry<'_>) -> Result<()>,
{
    let rows = ctx.query_sql(
        "SELECT key, value FROM json_each(?)",
        &[Value::Text(z_json.to_owned())],
    )?;
    parse_json_config_rows(rows, cb)
}

/// `vec1ConfigInt` (`vec1.c:3024`).
pub fn config_int(
    e_type: u8,
    i_val: i64,
    n_min: i32,
    n_max: i32,
    allow_zero: bool,
    name: &str,
) -> Result<i32> {
    if e_type != SQLITE_INTEGER
        || (!(allow_zero && i_val == 0) && (i_val < i64::from(n_min) || i_val > i64::from(n_max)))
    {
        let suffix = if allow_zero { ", or 0" } else { "" };
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("vec1: {name} must be set to an integer value between {n_min} and {n_max}{suffix}"),
        ));
    }
    Ok(i_val as i32)
}

/// `vec1ConfigBool` (`vec1.c:3046`).
pub fn config_bool(e_type: u8, i_val: i64, name: &str) -> Result<bool> {
    if e_type == SQLITE_INTEGER && (i_val == 0 || i_val == 1) {
        Ok(i_val != 0)
    } else {
        Err(SqliteError::new(
            ErrorCode::Error,
            format!("vec1: {name} must be set to a boolean value"),
        ))
    }
}

/// `vec1ConfigEnum` (`vec1.c:3063`).
pub fn config_enum(val: &str, opts: &[&str], name: &str) -> Result<usize> {
    for (ii, &opt) in opts.iter().enumerate() {
        if val.eq_ignore_ascii_case(opt) {
            return Ok(ii);
        }
    }
    let mut msg = format!("unrecognized {name} '{val}', should be one of");
    for (ii, &opt) in opts.iter().enumerate() {
        if ii + 1 < opts.len() {
            msg.push_str(&format!(" {opt},"));
        } else {
            msg.push_str(&format!(" or {opt}"));
        }
    }
    Err(SqliteError::new(ErrorCode::Error, msg))
}

/// `vec1ConfigDistance` (`vec1.c:3091`).
pub fn config_distance(val: &str) -> Result<u32> {
    let idx = config_enum(val, &["l2", "cos"], "distance")?;
    Ok(if idx == 0 {
        VEC1_DISTANCE_L2
    } else {
        VEC1_DISTANCE_COS
    })
}

/// `vec1ConfigQuantizer` (`vec1.c:3117`).
pub fn config_quantizer(val: &str) -> Result<i32> {
    let idx = config_enum(val, &["none", "pq", "opq", "bq"], "quantizer")?;
    Ok(match idx {
        0 => VEC1_QUANTIZE_NONE,
        1 => VEC1_QUANTIZE_PQ,
        2 => VEC1_QUANTIZE_OPQ,
        _ => VEC1_QUANTIZE_BQ,
    })
}

// ============================================================================
// Scalar SQL Functions (`vec1.c:785-990, 1283-1340, 13013-13065`)
// ============================================================================

/// `vec1_info()` (`vec1.c:785`).
fn vec1_info_func(_args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let s = format!("version {VEC1_VERSION} (Scalar, multi-threaded)");
    let _g = charge_bytes(s.len() + 1)?;
    Ok(RuntimeValue::plain(Value::Text(s)))
}

/// Minimal C `strtod` prefix scanner for `vec1_from_json` (`vec1.c:865`).
fn parse_c_strtod_prefix(s: &[u8]) -> Option<(f64, usize)> {
    let mut i = 0usize;
    let n = s.len();
    // strtod skips leading ASCII whitespace
    while i < n && matches!(s[i], b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) {
        i += 1;
    }
    let start = i;
    if i < n && (s[i] == b'+' || s[i] == b'-') {
        i += 1;
    }
    // Check inf/infinity/nan (case-insensitive)
    let rem = &s[i..];
    if rem.len() >= 8 && rem[..8].eq_ignore_ascii_case(b"infinity") {
        let sign = if s[start] == b'-' { -1.0 } else { 1.0 };
        return Some((sign * f64::INFINITY, i + 8));
    }
    if rem.len() >= 3 && rem[..3].eq_ignore_ascii_case(b"inf") {
        let sign = if s[start] == b'-' { -1.0 } else { 1.0 };
        return Some((sign * f64::INFINITY, i + 3));
    }
    if rem.len() >= 3 && rem[..3].eq_ignore_ascii_case(b"nan") {
        return Some((f64::NAN, i + 3));
    }
    let mut has_digits = false;
    while i < n && s[i].is_ascii_digit() {
        has_digits = true;
        i += 1;
    }
    if i < n && s[i] == b'.' {
        i += 1;
        while i < n && s[i].is_ascii_digit() {
            has_digits = true;
            i += 1;
        }
    }
    if !has_digits {
        return None;
    }
    let exp_start = i;
    if i < n && (s[i] == b'e' || s[i] == b'E') {
        i += 1;
        if i < n && (s[i] == b'+' || s[i] == b'-') {
            i += 1;
        }
        let mut exp_digits = false;
        while i < n && s[i].is_ascii_digit() {
            exp_digits = true;
            i += 1;
        }
        if !exp_digits {
            i = exp_start;
        }
    }
    let tok = std::str::from_utf8(&s[start..i]).ok()?;
    let val = tok.parse::<f64>().ok()?;
    Some((val, i))
}

/// `vec1_from_json(TEXT)` (`vec1.c:833`).
fn vec1_from_json_func(args: &[RuntimeValue]) -> Result<RuntimeValue> {
    if args[0].value.is_null() {
        return Ok(RuntimeValue::plain(Value::Null));
    }
    let text = args[0].value.to_text_lossy();
    let bytes = text.as_bytes();
    let alloc_floats = bytes.len() / 2;
    let _guard = charge_bytes(alloc_floats.saturating_mul(4).max(1))?;
    let mut vec_f32: Vec<f32> = Vec::new();
    vec_f32.try_reserve_exact(alloc_floats).map_err(|_| nomem())?;

    // vec1.c:825 (trunk e94f673): JSON whitespace is space, tab, newline, carriage return.
    let is_json_space = |b: u8| matches!(b, b' ' | b'\t' | b'\n' | b'\r');

    let mut pos = 0usize;
    while pos < bytes.len() && is_json_space(bytes[pos]) {
        pos += 1;
    }
    if pos >= bytes.len() || bytes[pos] != b'[' {
        return Err(SqliteError::new(ErrorCode::Error, "error parsing json vector"));
    }
    pos += 1;

    loop {
        while pos < bytes.len() && is_json_space(bytes[pos]) {
            pos += 1;
        }
        let Some((r_val, consumed)) = parse_c_strtod_prefix(&bytes[pos..]) else {
            return Err(SqliteError::new(ErrorCode::Error, "error parsing json vector"));
        };
        if consumed == 0 {
            return Err(SqliteError::new(ErrorCode::Error, "error parsing json vector"));
        }
        pos += consumed;
        vec_f32.push(r_val as f32);

        while pos < bytes.len() && is_json_space(bytes[pos]) {
            pos += 1;
        }
        if pos < bytes.len() && bytes[pos] == b']' {
            pos += 1;
            break;
        }
        if pos >= bytes.len() || bytes[pos] != b',' {
            return Err(SqliteError::new(ErrorCode::Error, "error parsing json vector"));
        }
        pos += 1;
    }

    while pos < bytes.len() && is_json_space(bytes[pos]) {
        pos += 1;
    }
    if pos != bytes.len() {
        return Err(SqliteError::new(ErrorCode::Error, "error parsing json vector"));
    }

    Ok(RuntimeValue::plain(Value::Blob(f32_slice_to_byte_vec(
        &vec_f32,
    ))))
}

/// Convert a `Value` to raw bytes the way `sqlite3_value_blob` / `sqlite3_value_bytes` does.
fn value_as_blob_bytes(v: &Value) -> Vec<u8> {
    match v {
        Value::Null => Vec::new(),
        Value::Blob(b) => b.clone(),
        Value::Text(s) => s.as_bytes().to_vec(),
        Value::RawText(b) => b.clone(),
        Value::Integer(_) | Value::Real(_) => v.to_text_lossy().into_bytes(),
    }
}

/// `vec1_to_json` / `vec1_to_json_f` (`vec1.c:900, 955`).
fn vec1_to_json_f_func(args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let bytes = value_as_blob_bytes(&args[0].value);
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "vec1: invalid vector argument",
        ));
    }
    let floats = bytes_to_f32_vec(&bytes);
    let mut out = String::new();
    let _guard = charge_bytes(floats.len().saturating_mul(12).max(16))?;
    out.push('[');
    for (i, &f) in floats.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let formatted = sqliters_vdbe::printf::sqlite_printf(b"%.9g", &[Value::Real(f64::from(f))])
            .map_err(|_| nomem())?;
        out.push_str(&String::from_utf8_lossy(&formatted));
    }
    out.push(']');
    Ok(RuntimeValue::plain(Value::Text(out)))
}

/// `vec1_to_json_i` (`vec1.c:900, 968`).
fn vec1_to_json_i_func(args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let bytes = value_as_blob_bytes(&args[0].value);
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "vec1: invalid vector argument",
        ));
    }
    let n = bytes.len() / 4;
    let _guard = charge_bytes(n.saturating_mul(12).max(16))?;
    let mut out = String::new();
    out.push('[');
    for (i, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let iv = i32::from_ne_bytes(*chunk);
        out.push_str(&iv.to_string());
    }
    out.push(']');
    Ok(RuntimeValue::plain(Value::Text(out)))
}

/// `vec1_l2_distance(BLOB, BLOB)` (`vec1.c:1283`).
fn vec1_l2_distance_func(args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let (Value::Blob(b1), Value::Blob(b2)) = (&args[0].value, &args[1].value) else {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "vec1_l2_distance: bad arguments",
        ));
    };
    if b1.len() != b2.len() || !b1.len().is_multiple_of(4) {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "vec1_l2_distance: bad arguments",
        ));
    }
    let a1 = bytes_to_f32_vec(b1);
    let a2 = bytes_to_f32_vec(b2);
    Ok(RuntimeValue::plain(Value::Real(l2_dist(&a1, &a2))))
}

/// `vec1_cos_distance(BLOB, BLOB)` (`vec1.c:1315`).
fn vec1_cos_distance_func(args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let (Value::Blob(b1), Value::Blob(b2)) = (&args[0].value, &args[1].value) else {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "vec1_cos_distance: bad arguments",
        ));
    };
    if b1.len() != b2.len() || !b1.len().is_multiple_of(4) {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "vec1_cos_distance: bad arguments",
        ));
    }
    let a1 = bytes_to_f32_vec(b1);
    let a2 = bytes_to_f32_vec(b2);
    Ok(RuntimeValue::plain(Value::Real(cos_dist(&a1, &a2))))
}

/// `vec1_config(PARAM [, VALUE])` (`vec1.c:13013`).
fn vec1_config_func(list: &Arc<Mutex<Vec1TabList>>, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let param = args[0].value.to_text_lossy();
    let mut state = list
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if param.eq_ignore_ascii_case("nthread") {
        if args.len() == 2 {
            let n_new = value_int(&args[1].value);
            if !(1..=VEC1_MAX_NTHREAD).contains(&n_new) {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("vec1: nthread requires an integer value between 1 and {VEC1_MAX_NTHREAD}"),
                ));
            }
            state.n_thread = n_new;
        }
        Ok(RuntimeValue::plain(Value::Integer(i64::from(state.n_thread))))
    } else if param.eq_ignore_ascii_case("nprobe") {
        if args.len() == 2 {
            let (e_num, _, f_val) = value_numeric_type(&args[1].value);
            let f_new = if e_num == SQLITE_INTEGER || e_num == SQLITE_FLOAT {
                f_val
            } else {
                0.0
            };
            if f_new <= 0.0 || !f_new.is_finite() {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "vec1: nprobe must be a numeric value greater than 0.0",
                ));
            }
            state.n_probe_arg = f_new;
        }
        Ok(RuntimeValue::plain(Value::Real(state.n_probe_arg)))
    } else if param.eq_ignore_ascii_case("hwtimer") {
        if args.len() == 2 {
            let v = value_int(&args[1].value);
            state.b_hw_timer = v != 0 && has_hardware_timer();
        }
        Ok(RuntimeValue::plain(Value::Integer(i64::from(state.b_hw_timer))))
    } else {
        Err(SqliteError::new(
            ErrorCode::Error,
            format!("vec1: no such parameter: {param}"),
        ))
    }
}

// ============================================================================
// Extension Registration (`initExtension`, `vec1.c:13076-13229`)
// ============================================================================

/// Register `vec1` and `vec1cat` virtual tables and all `vec1_*` SQL functions
/// on `conn` (`sqlite3_extension_init`, `vec1.c:13076`).
pub fn register_vec1(conn: &Connection) -> Result<()> {
    let mut session = conn.shared.enter()?;
    let inner = session.inner_mut();
    inner.ensure_usable()?;
    register_vec1_in_inner(inner)
}

pub(crate) fn register_vec1_in_inner(inner: &mut ConnectionInner) -> Result<()> {
    let _g = charge_bytes(std::mem::size_of::<Vec1TabList>())?;
    let list = Arc::new(Mutex::new(Vec1TabList::new()));

    // Register virtual table modules: `vec1` and `vec1cat`
    inner
        .db_set
        .vtab_registry_mut()
        .register_module(Arc::new(vtab::Vec1Module::new(Arc::clone(&list))));
    inner
        .db_set
        .vtab_registry_mut()
        .register_module(Arc::new(vtab::Vec1CatModule::new(Arc::clone(&list))));

    let innocuous = FunctionFlags::INNOCUOUS;
    let direct_only = FunctionFlags::DIRECTONLY;

    inner.functions.register_scalar("vec1_info", Some(0), innocuous, vec1_info_func);
    inner.functions.register_scalar("vec1_to_json", Some(1), innocuous, vec1_to_json_f_func);
    inner.functions.register_scalar("vec1_to_json_f", Some(1), innocuous, vec1_to_json_f_func);
    inner.functions.register_scalar("vec1_to_json_i", Some(1), innocuous, vec1_to_json_i_func);
    inner.functions.register_scalar("vec1_from_json", Some(1), innocuous, vec1_from_json_func);
    inner.functions.register_scalar("vec1_l2_distance", Some(2), innocuous, vec1_l2_distance_func);
    inner.functions.register_scalar("vec1_cos_distance", Some(2), innocuous, vec1_cos_distance_func);

    let list_c1 = Arc::clone(&list);
    inner.functions.register_scalar("vec1_config", Some(1), innocuous, move |args| {
        vec1_config_func(&list_c1, args)
    });
    let list_c2 = Arc::clone(&list);
    inner.functions.register_scalar("vec1_config", Some(2), innocuous, move |args| {
        vec1_config_func(&list_c2, args)
    });

    let list_t1 = Arc::clone(&list);
    inner.functions.register_window_aggregate(
        "vec1_train",
        Some(1),
        direct_only,
        false,
        false,
        move || Box::new(train::Vec1TrainAgg::new(Arc::clone(&list_t1))),
    );
    let list_t2 = Arc::clone(&list);
    inner.functions.register_window_aggregate(
        "vec1_train",
        Some(2),
        direct_only,
        false,
        false,
        move || Box::new(train::Vec1TrainAgg::new(Arc::clone(&list_t2))),
    );

    inner.schema_generation += 1;
    inner.v1_expire_generation += 1;
    Ok(())
}
