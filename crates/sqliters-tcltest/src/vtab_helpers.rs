//! Pure safe Rust test virtual table modules and static test extensions for `sqliters-tcltest`
//! (`wholenumber`, `qpvtab`, `strdup`, `randomjson`, `eval`, `schema`, `tclvar`, `tcl`, `echo`).
#![forbid(unsafe_code)]

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use sqliters_core::{Connection, FunctionFlags, RuntimeValue};
use sqliters_types::{
    ErrorCode, Result, SqliteError, VTabConfigOption, VTabConstraint, VTabConstraintOp,
    VTabConstraintUsage, VTabHostContext, VTabIndexInfo, VTabIndexInfoCalls, VTabOrderBy, VTabRiskFlags,
    VTabScalarFunction, VTabUpdateOperation, Value, VirtualCursor, VirtualTable, VirtualTableModule,
    format_sqlite_real,
};

use crate::expr::{parse_tcl_bool, parse_tcl_float, parse_tcl_int};
use crate::harness::{eval_global_in_active_interp, sqlite_err_text, tcl_sql_parameter_value, value_to_tcl_scalar, with_active_interp};
use crate::interp::{ScopedTclCommand, TclControl, TclInterp, TclResult};
use crate::list::{format_list, parse_list};

fn dequote_vtab_arg(raw: &str) -> String {
    let s = raw.trim();
    if s.len() < 2 {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let close = match bytes[0] {
        b'\'' => b'\'',
        b'"' => b'"',
        b'`' => b'`',
        b'[' => b']',
        _ => return s.to_string(),
    };
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s[1..].chars().collect();
    let close_ch = close as char;
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == close_ch {
            if i + 1 < chars.len() && chars[i + 1] == close_ch {
                out.push(close_ch);
                i += 2;
            } else {
                break;
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn quote_sql_str(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn quote_sql_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

fn value_as_tcl_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Integer(n) => n.to_string(),
        Value::Real(r) => format_sqlite_real(*r),
        Value::Text(s) => s.clone(),
        Value::Blob(b) | Value::RawText(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

/// `qpvtab` (`sqlite/ext/misc/qpvtab.c`) exposes the actual xBestIndex inputs as rows.
pub struct QpVtabModule;

struct QpVtabTable;

#[derive(Default)]
struct QpVtabCursor {
    plan: String,
    offset: usize,
    flags: i32,
}

const QPVTAB_COLUMNS: [&str; 13] = [
    "vn", "ix", "cn", "op", "ux", "rhs", "a", "b", "c", "d", "e", "flags", "",
];
const QPVTAB_FIRST_VALUE: i32 = 6;
const QPVTAB_FLAGS: i32 = 11;

impl VirtualTableModule for QpVtabModule {
    fn name(&self) -> &str {
        "qpvtab"
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    fn is_eponymous_only(&self) -> bool {
        true
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn create(
        &self,
        _ctx: &mut dyn VTabHostContext,
        _args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        Err(SqliteError::new(ErrorCode::Error, "no such module: qpvtab"))
    }

    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        _args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        ctx.declare_vtab(
            "CREATE TABLE x(vn TEXT, ix INT, cn TEXT, op INT, ux BOOLEAN, rhs TEXT, a, b, c, d, e, flags INT HIDDEN)",
        )?;
        Ok(Box::new(QpVtabTable))
    }
}

fn qpvtab_constraint_column(constraint: &VTabConstraint) -> i32 {
    match constraint.op {
        VTabConstraintOp::Limit | VTabConstraintOp::Offset => QPVTAB_FLAGS + 1,
        _ => constraint.i_column,
    }
}

fn qpvtab_column_name(index: i32) -> &'static str {
    if index < 0 {
        return "rowid";
    }
    QPVTAB_COLUMNS.get(index as usize).copied().unwrap_or_default()
}

fn qpvtab_append_rhs(plan: &mut String, rhs: Value) -> Result<()> {
    match rhs {
        Value::Null => plan.push_str("NULL"),
        Value::Integer(n) => {
            let _ = write!(plan, "{n}");
        }
        Value::Real(_) => {
            let text = sqliters_vdbe::printf::sqlite_printf(b"%!f", &[rhs])
                .map_err(|_| SqliteError::new(ErrorCode::TooBig, "string or blob too big"))?;
            plan.push_str(&String::from_utf8_lossy(&text));
        }
        Value::RawText(raw) => {
            let text = String::from_utf8_lossy(&raw).into_owned();
            let text = text.split('\0').next().unwrap_or_default().replace('\n', " ");
            plan.push_str(&quote_sql_str(&text));
        }
        Value::Text(text) => {
            let text = text.split('\0').next().unwrap_or_default().replace('\n', " ");
            plan.push_str(&quote_sql_str(&text));
        }
        Value::Blob(bytes) => {
            plan.push_str("x'");
            for b in bytes {
                let _ = write!(plan, "{b:02x}");
            }
            plan.push('\'');
        }
    }
    Ok(())
}

impl QpVtabTable {
    fn plan(
        info: &mut VTabIndexInfo,
        mut rhs_value: impl FnMut(usize) -> Option<Value>,
        distinct: impl FnOnce() -> i32,
        grouping_order: Option<&[VTabOrderBy]>,
    ) -> Result<()> {
        let mut plan = String::new();
        let _ = writeln!(plan, "nConstraint,{},,,,", info.constraints.len());
        for (i, constraint) in info.constraints.iter().enumerate() {
            let rhs = rhs_value(i);
            if constraint.i_column == QPVTAB_FLAGS
                && constraint.usable
                && let Some(rhs) = rhs.as_ref()
            {
                info.idx_num = rhs.to_integer_lossy() as i32;
                info.order_by_consumed |= info.idx_num & 2 != 0;
            }
            let name = qpvtab_column_name(qpvtab_constraint_column(constraint));
            let op = constraint.op.c_code();
            let usable = u8::from(constraint.usable);
            let _ = write!(plan, "aConstraint,{i},{name},{op},{usable},");
            if let Some(rhs) = rhs {
                qpvtab_append_rhs(&mut plan, rhs)?;
            }
            plan.push('\n');
        }
        let mut arg = 0;
        for (constraint, usage) in info.constraints.iter().zip(&mut info.constraint_usage) {
            let column = qpvtab_constraint_column(constraint);
            if constraint.usable && column >= QPVTAB_FIRST_VALUE {
                arg += 1;
                usage.argv_index = arg;
                usage.omit = column <= QPVTAB_FLAGS || info.idx_num & 4 != 0;
            }
        }
        let order_by = grouping_order.unwrap_or(&info.order_by);
        let _ = writeln!(plan, "nOrderBy,{},,,,", order_by.len());
        for (i, order) in order_by.iter().enumerate() {
            let name = qpvtab_column_name(order.i_column);
            let desc = u8::from(order.desc);
            let _ = writeln!(plan, "aOrderBy,{i},{name},{desc},,");
        }
        let distinct = distinct();
        let _ = writeln!(plan, "sqlite3_vtab_distinct,{distinct},,,,");
        let _ = writeln!(plan, "idxFlags,{},,,,", info.idx_flags as i32);
        let _ = writeln!(plan, "colUsed,{},,,,", info.col_used as i32);
        let _ = writeln!(plan, "idxNum,{},,,,", info.idx_num);
        let _ = writeln!(
            plan,
            "orderByConsumed,{},,,,",
            u8::from(info.order_by_consumed)
        );
        info.estimated_cost = 10.0;
        info.estimated_rows = 10;
        info.idx_str = Some(plan);
        info.need_to_free_idx_str = true;
        Ok(())
    }
}

impl VirtualTable for QpVtabTable {
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        Self::plan(info, |_| None, || 0, None)
    }

    fn best_index_engine(
        &self,
        info: &mut VTabIndexInfo,
        rhs_value: &dyn Fn(usize) -> Option<Value>,
        distinct: i32,
        grouping_order: Option<&[VTabOrderBy]>,
    ) -> Result<()> {
        Self::plan(info, rhs_value, || distinct, grouping_order)
    }

    fn best_index_calls(
        &self,
        info: &mut VTabIndexInfo,
        calls: &mut dyn VTabIndexInfoCalls,
    ) -> Result<()> {
        let distinct = calls.distinct();
        Self::plan(info, |i| calls.rhs_value(i), || distinct, None)
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(QpVtabCursor::default()))
    }
}

impl VirtualCursor for QpVtabCursor {
    fn filter(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        idx_str: Option<&str>,
        _args: &[Value],
    ) -> Result<()> {
        self.plan.clear();
        self.plan.push_str(idx_str.unwrap_or_default());
        self.offset = 0;
        self.flags = idx_num;
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        let rest = &self.plan[self.offset..];
        self.offset += rest.find('\n').map_or(rest.len(), |len| len + 1);
        Ok(())
    }

    fn eof(&self) -> bool {
        self.offset >= self.plan.len()
    }

    fn column(&self, col: usize) -> Result<Value> {
        Ok(match col {
            0..=5 if !self.eof() => {
                let row = self.plan[self.offset..].split('\n').next().unwrap_or_default();
                let field = row.splitn(6, ',').nth(col).unwrap_or_default();
                if field.is_empty() {
                    Value::Null
                } else if matches!(col, 1 | 3 | 4) {
                    Value::Integer(field.parse().unwrap_or(0))
                } else {
                    Value::Text(field.to_owned())
                }
            }
            6..=10 if self.flags & 1 != 0 => Value::Integer(col as i64 - 5),
            6..=10 => Value::Text(QPVTAB_COLUMNS[col].to_owned()),
            11 => Value::Integer(i64::from(self.flags)),
            _ => Value::Null,
        })
    }

    fn rowid(&self) -> Result<i64> {
        // C's rowid is the byte position of this row in idxStr.
        Ok(self.offset as i64)
    }
}

// ============================================================================
// 1. `wholenumber` (`sqlite/ext/misc/wholenumber.c`)
// ============================================================================

pub struct WholenumberModule;

struct WholenumberTable;

#[derive(Default)]
struct WholenumberCursor {
    cur_val: i64,
    max_val: i64,
}

impl VirtualTableModule for WholenumberModule {
    fn name(&self) -> &str {
        "wholenumber"
    }

    fn risk_flags(&self) -> VTabRiskFlags {
        VTabRiskFlags::Innocuous
    }

    fn create(
        &self,
        ctx: &mut dyn VTabHostContext,
        _args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        ctx.declare_vtab("CREATE TABLE x(value)")?;
        ctx.set_vtab_config(VTabConfigOption::Innocuous)?;
        Ok(Box::new(WholenumberTable))
    }

    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        self.create(ctx, args)
    }
}

impl VirtualTable for WholenumberTable {
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        let mut idx_num = 0i32;
        let mut argv_idx = 1usize;
        let mut lower_idx: Option<usize> = None;
        let mut upper_idx: Option<usize> = None;

        for (i, c) in info.constraints.iter().enumerate() {
            if !c.usable {
                continue;
            }
            if (idx_num & 3) == 0 && c.op == VTabConstraintOp::Gt {
                idx_num |= 1;
                lower_idx = Some(i);
            }
            if (idx_num & 3) == 0 && c.op == VTabConstraintOp::Ge {
                idx_num |= 2;
                lower_idx = Some(i);
            }
            if (idx_num & 12) == 0 && c.op == VTabConstraintOp::Lt {
                idx_num |= 4;
                upper_idx = Some(i);
            }
            if (idx_num & 12) == 0 && c.op == VTabConstraintOp::Le {
                idx_num |= 8;
                upper_idx = Some(i);
            }
        }

        info.idx_num = idx_num;
        if let Some(li) = lower_idx {
            info.constraint_usage[li] = VTabConstraintUsage {
                argv_index: argv_idx,
                omit: true,
            };
            argv_idx += 1;
        }
        if let Some(ui) = upper_idx {
            info.constraint_usage[ui] = VTabConstraintUsage {
                argv_index: argv_idx,
                omit: true,
            };
        }
        if info.order_by.len() == 1 && !info.order_by[0].desc {
            info.order_by_consumed = true;
        }
        info.estimated_cost = if (idx_num & 12) == 0 {
            1e99
        } else if (idx_num & 3) == 0 {
            5.0
        } else {
            1.0
        };
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(WholenumberCursor::default()))
    }
}

impl VirtualCursor for WholenumberCursor {
    fn filter(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        self.cur_val = 1;
        self.max_val = 0xffff_ffff;
        let mut arg_idx = 0usize;
        if (idx_num & 3) != 0 {
            let mut v = args.get(arg_idx).map_or(0, Value::to_integer_lossy);
            if v <= self.max_val && (idx_num & 1) != 0 {
                v = v.saturating_add(1);
            }
            if v > self.cur_val && v <= self.max_val {
                self.cur_val = v;
            }
            arg_idx += 1;
        }
        if (idx_num & 12) != 0 {
            let mut v = args.get(arg_idx).map_or(0, Value::to_integer_lossy);
            if v > 0 && ((idx_num >> 2) & 1) != 0 {
                v -= 1;
            }
            if v >= self.cur_val && v < self.max_val {
                self.max_val = v;
            }
            if v < self.cur_val {
                // Empty range: set max_val < cur_val so eof() is true immediately.
                self.max_val = self.cur_val - 1;
            }
        }
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.cur_val = self.cur_val.saturating_add(1);
        Ok(())
    }

    fn eof(&self) -> bool {
        self.cur_val > self.max_val || self.cur_val <= 0
    }

    fn column(&self, _col_idx: usize) -> Result<Value> {
        Ok(Value::Integer(self.cur_val))
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.cur_val)
    }
}

// ============================================================================
// 2. Static Test Extensions (`strdup`, `randomjson`, `eval`)
// ============================================================================

pub fn register_strdup_extension(conn: &Connection) -> Result<()> {
    conn.create_scalar_function(
        "strdup",
        1,
        FunctionFlags::DETERMINISTIC | FunctionFlags::INNOCUOUS,
        |args| {
            let v = match &args[0].value {
                Value::Null => Value::Null,
                Value::Blob(b) => Value::Blob(b.clone()),
                other => Value::Text(value_as_tcl_text(other)),
            };
            Ok(RuntimeValue::plain(v))
        },
    )
}

#[derive(Clone, Copy)]
struct RandomJsonPrng {
    x: u32,
    y: u32,
}

impl RandomJsonPrng {
    fn new(seed: u32) -> Self {
        Self {
            x: seed | 1,
            y: seed,
        }
    }

    fn next_u32(&mut self) -> u32 {
        let lsb_mask = (1u32.wrapping_add(!(self.x & 1))) & 0xd000_0001;
        self.x = (self.x >> 1) ^ lsb_mask;
        self.y = self.y.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        self.x ^ self.y
    }
}

const JSON_ATOMS: &[&str] = &[
    "0",
    "0",
    "1",
    "1",
    "-1",
    "-1",
    "2",
    "+2",
    "3DDDD",
    "3DDDD",
    "2.5DD",
    "2.5DD",
    "0.75",
    ".75",
    "-4.0e2",
    "-4.e2",
    "5.0e-3",
    "+5e-3",
    "6.DDe+0DD",
    "6.DDe+0DD",
    "0",
    "0x0",
    "512",
    "0x200",
    "256",
    "+0x100",
    "-2748",
    "-0xabc",
    "true",
    "true",
    "false",
    "false",
    "null",
    "null",
    "9.0e999",
    "Infinity",
    "-9.0e999",
    "-Infinity",
    "9.0e999",
    "+Infinity",
    "null",
    "NaN",
    "-0.0005DD",
    "-0.0005DD",
    "4.35e-3",
    "+4.35e-3",
    "\"gem\\\"hay\"",
    "\"gem\\\"hay\"",
    "\"icy'joy\"",
    "'icy\\'joy'",
    "\"keylog\"",
    "\"key\\\nlog\"",
    "\"mix\\\\\\tnet\"",
    "\"mix\\\\\\tnet\"",
    "\"oat\\r\\n\"",
    "\"oat\\r\\n\"",
    "\"\\fpan\\b\"",
    "\"\\fpan\\b\"",
    "{}",
    "{}",
    "[]",
    "[]",
    "[]",
    "[/*empty*/]",
    "{}",
    "{//empty\n}",
    "\"ask\"",
    "\"ask\"",
    "\"bag\"",
    "\"bag\"",
    "\"can\"",
    "\"can\"",
    "\"day\"",
    "\"day\"",
    "\"end\"",
    "'end'",
    "\"fly\"",
    "\"fly\"",
    "\"\\u00XX\\u00XX\"",
    "\"\\xXX\\xXX\"",
    "\"y\\uXXXXz\"",
    "\"y\\uXXXXz\"",
    "\"\"",
    "\"\"",
];

const JSON_TEMPLATES: &[&str] = &[
    "{\"a\":%,\"b\":%,\"cDD\":%}",
    "{a:%,b:%,cDD:%}",
    "{\"a\":%,\"b\":%,\"c\":%,\"d\":%,\"e\":%}",
    "{a:%,b:%,c:%,d:%,e:%}",
    "{\"a\":%,\"b\":%,\"c\":%,\"d\":%,\"\":%}",
    "{a:%,b:%,c:%,d:%,'':%}",
    "{\"d\":%}",
    "{d:%}",
    "{\"eeee\":%, \"ffff\":%}",
    "{eeee:% /*and*/, ffff:%}",
    "{\"$g\":%,\"_h_\":%,\"a b c d\":%}",
    "{$g:%,_h_:%,\"a b c d\":%}",
    "{\"x\":%,\n  \"y\":%}",
    "{\"x\":%,\n  \"y\":%}",
    "{\"\\u00XX\":%,\"\\uXXXX\":%}",
    "{\"\\xXX\":%,\"\\uXXXX\":%}",
    "{\"Z\":%}",
    "{Z:%,}",
    "[%]",
    "[%,]",
    "[%,%]",
    "[%,%]",
    "[%,%,%]",
    "[%,%,%,]",
    "[%,%,%,%]",
    "[%,%,%,%]",
    "[%,%,%,%,%]",
    "[%,%,%,%,%]",
];

fn random_json_expand(src: &str, prng: &mut RandomJsonPrng, e_type: usize, mut r: u32) -> String {
    const STRSZ: usize = 10000;
    let mut dest: Vec<u8> = Vec::with_capacity(1024);
    if src.len() >= STRSZ / 10 {
        r = 0;
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    const DEC: &[u8; 10] = b"0123456789";

    for &b in src.as_bytes() {
        if b != b'%' {
            if dest.len() < STRSZ {
                dest.push(b);
            }
            continue;
        }
        let tpl = if r == 0 || (r < 1000 && (prng.next_u32() % 1000) <= r) {
            let k = (prng.next_u32() as usize) % (JSON_ATOMS.len() / 2);
            JSON_ATOMS[k * 2 + e_type]
        } else {
            let k = (prng.next_u32() as usize) % (JSON_TEMPLATES.len() / 2);
            JSON_TEMPLATES[k * 2 + e_type]
        };
        let mut buf = tpl.as_bytes().to_vec();
        if tpl.contains("XX") {
            let mut y = prng.next_u32();
            if (y & 0xff) == ((y >> 8) & 0xff) {
                y = y.wrapping_add(0x100);
            }
            while (y & 0xff) == ((y >> 16) & 0xff) || ((y >> 8) & 0xff) == ((y >> 16) & 0xff) {
                y = y.wrapping_add(0x1_0000);
            }
            let mut idx = 0;
            while idx + 1 < buf.len() {
                if buf[idx] == b'X' && buf[idx + 1] == b'X' {
                    buf[idx] = HEX[(y % 16) as usize];
                    y /= 16;
                    buf[idx + 1] = HEX[(y % 16) as usize];
                    y /= 16;
                } else {
                    idx += 1;
                }
            }
        } else if tpl.contains("DD") {
            let mut y = prng.next_u32();
            let mut idx = 0;
            while idx + 1 < buf.len() {
                if buf[idx] == b'D' && buf[idx + 1] == b'D' {
                    buf[idx] = DEC[(y % 10) as usize];
                    y /= 10;
                    buf[idx + 1] = DEC[(y % 10) as usize];
                    y /= 10;
                } else {
                    idx += 1;
                }
            }
        }
        if dest.len() + buf.len() < STRSZ {
            dest.extend_from_slice(&buf);
        }
    }
    if dest.len() >= STRSZ {
        dest.truncate(STRSZ - 1);
    }
    String::from_utf8_lossy(&dest).into_owned()
}

fn generate_random_json(seed_val: &Value, e_type: usize) -> String {
    let seed = seed_val.to_integer_lossy() as i32 as u32;
    let mut prng = RandomJsonPrng::new(seed);
    let z2 = random_json_expand("%", &mut prng, e_type, 1000);
    let z1 = random_json_expand(&z2, &mut prng, e_type, 1000);
    let z2 = random_json_expand(&z1, &mut prng, e_type, 100);
    random_json_expand(&z2, &mut prng, e_type, 0)
}

pub fn register_randomjson_extension(conn: &Connection) -> Result<()> {
    conn.create_scalar_function(
        "random_json",
        1,
        FunctionFlags::DETERMINISTIC | FunctionFlags::INNOCUOUS,
        |args| {
            Ok(RuntimeValue::plain(Value::Text(generate_random_json(
                &args[0].value,
                0,
            ))))
        },
    )?;
    conn.create_scalar_function(
        "random_json5",
        1,
        FunctionFlags::DETERMINISTIC | FunctionFlags::INNOCUOUS,
        |args| {
            Ok(RuntimeValue::plain(Value::Text(generate_random_json(
                &args[0].value,
                1,
            ))))
        },
    )
}

/// ext/misc/eval.c: `eval(X)` / `eval(X,Y)` run the SQL text X on the connection with
/// `sqlite3_exec()` and return every column of every row as text, joined with the separator Y
/// (a space by default). The nested statements are ordinary prepare/step calls on the
/// connection the calling statement runs on (the session the call site lends).
pub fn register_eval_extension(conn: &Connection, _db_cmd_name: String) -> Result<()> {
    // sqlite3_get_clientdata(db, "eval-extension-depth"): the recursion depth of this connection
    let depth = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
    for arity in [1i32, 2i32] {
        let depth = std::sync::Arc::clone(&depth);
        conn.register_scoped_scalar_function("eval", arity, FunctionFlags::DIRECTONLY, move |args, scope| {
            // (sqlite3_value_text() NULL: no result)
            if args[0].value.is_null() {
                return Ok(RuntimeValue::plain(Value::Null));
            }
            let sql = value_as_tcl_text(&args[0].value);
            let sep = if args.len() > 1 {
                if args[1].value.is_null() {
                    return Ok(RuntimeValue::plain(Value::Null));
                }
                value_as_tcl_text(&args[1].value)
            } else {
                " ".to_string()
            };
            let Some(scope) = scope else {
                return Err(SqliteError::misuse("eval() has no SQL access here"));
            };
            let level = depth.load(std::sync::atomic::Ordering::Relaxed) + 1;
            if level > 4 {
                return Err(SqliteError::new(ErrorCode::Error, "eval() nested too deep"));
            }
            depth.store(level, std::sync::atomic::Ordering::Relaxed);
            let result = exec_collect(scope, &sql, &sep);
            depth.store(level - 1, std::sync::atomic::Ordering::Relaxed);
            result.map(|text| RuntimeValue::plain(Value::Text(text)))
        })?;
    }
    Ok(())
}

/// legacy.c `sqlite3_exec()` with eval.c's callback: each statement of `sql` is prepared and
/// stepped; every column of every row is appended to the result, NULL as the empty string.
fn exec_collect(scope: &mut dyn sqliters_core::ScopedScalarSql, sql: &str, sep: &str) -> Result<String> {
    let mut out = String::new();
    let mut used = false;
    let mut rest = sql;
    while !rest.is_empty() {
        let (consumed, result) = scope.execute_one(rest, false, &mut |_| None)?;
        for row in &result.rows {
            for value in row.values() {
                if used {
                    out.push_str(sep);
                }
                used = true;
                out.push_str(&match value {
                    Value::Null => String::new(),
                    other => value_as_tcl_text(other),
                });
            }
        }
        if consumed == 0 {
            break;
        }
        rest = &rest[consumed..];
    }
    Ok(out)
}

// ============================================================================
// 3. `schema` Test Module (`sqlite/src/test_schema.c`)
// ============================================================================

pub struct SchemaTestModule;

struct SchemaTestTable;

#[derive(Default)]
struct SchemaTestCursor {
    rows: Vec<Vec<Value>>,
    pos: usize,
}

impl VirtualTableModule for SchemaTestModule {
    fn name(&self) -> &str {
        "schema"
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    fn create(
        &self,
        ctx: &mut dyn VTabHostContext,
        _args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        ctx.declare_vtab(
            "CREATE TABLE x(database, tablename, cid, name, type, not_null, dflt_value, pk)",
        )?;
        Ok(Box::new(SchemaTestTable))
    }

    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        self.create(ctx, args)
    }
}

impl VirtualTable for SchemaTestTable {
    fn best_index(&self, _info: &mut VTabIndexInfo) -> Result<()> {
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(SchemaTestCursor::default()))
    }
}

impl VirtualCursor for SchemaTestCursor {
    fn filter(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        _idx_num: i32,
        _idx_str: Option<&str>,
        _args: &[Value],
    ) -> Result<()> {
        self.rows.clear();
        self.pos = 0;
        let dbs = ctx.query_sql("PRAGMA database_list", &[])?;
        for db_row in dbs {
            let seq = db_row.first().map_or(0, Value::to_integer_lossy);
            let db_name = db_row.get(1).map_or_else(String::new, value_as_tcl_text);
            let tbl_sql = if seq == 1 {
                "SELECT name FROM sqlite_temp_schema WHERE type='table'".to_string()
            } else {
                format!(
                    "SELECT name FROM {}.sqlite_schema WHERE type='table'",
                    quote_sql_ident(&db_name)
                )
            };
            let tbls = ctx.query_sql(&tbl_sql, &[])?;
            for tbl_row in tbls {
                let tbl_name = tbl_row.first().map_or_else(String::new, value_as_tcl_text);
                let info_sql = format!(
                    "PRAGMA {}.table_info({})",
                    quote_sql_ident(&db_name),
                    quote_sql_ident(&tbl_name)
                );
                let cols = ctx.query_sql(&info_sql, &[])?;
                for col in cols {
                    let mut row = Vec::with_capacity(8);
                    row.push(Value::Text(db_name.clone()));
                    row.push(Value::Text(tbl_name.clone()));
                    for j in 0..6 {
                        row.push(col.get(j).cloned().unwrap_or(Value::Null));
                    }
                    self.rows.push(row);
                }
            }
        }
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.pos += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.pos >= self.rows.len()
    }

    fn column(&self, col_idx: usize) -> Result<Value> {
        Ok(self
            .rows
            .get(self.pos)
            .and_then(|r| r.get(col_idx))
            .cloned()
            .unwrap_or(Value::Null))
    }

    fn rowid(&self) -> Result<i64> {
        Ok((self.pos + 1) as i64)
    }
}

// ============================================================================
// 4. `tclvar` Test Module (`sqlite/src/test_tclvar.c`)
// ============================================================================

pub const TCLVAR_HELPER_PROCS: &str = r#"
proc like {pattern str} {
  set p [string map {% * _ ?} $pattern]
  string match $p $str
}
proc tclvar_filter_cmd {eq match glob regexp like} {
  set res {}
  set pattern $eq
  if {$pattern=={}} { set pattern $match }
  if {$pattern=={}} { set pattern * }
  foreach v [uplevel #0 info vars $pattern] {
    if {![uplevel #0 array exists $v]} {
      if {($glob=={} || [string match $glob [uplevel #0 set $v]])
       && ($like=={} || [like $like [uplevel #0 set $v]])
       && ($regexp=={} || [regexp $regexp [uplevel #0 set $v]])
      } {
        lappend res $v
      }
    } else {
      lappend res $v
    }
  }
  set res
}
"#;

pub struct TclvarTestModule;

struct TclvarTestTable;

#[derive(Default)]
struct TclvarTestCursor {
    rows: Vec<[String; 4]>,
    pos: usize,
}

fn tclvar_set_omit() -> bool {
    with_active_interp(|interp| {
        interp
            .get_var("::tclvar_set_omit")
            .ok()
            .and_then(|v| parse_tcl_bool(&v).ok())
            .unwrap_or(false)
    })
    .unwrap_or(false)
}

impl VirtualTableModule for TclvarTestModule {
    fn name(&self) -> &str {
        "tclvar"
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    fn create(
        &self,
        ctx: &mut dyn VTabHostContext,
        _args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        ctx.declare_vtab(
            "CREATE TABLE x(name TEXT, arrayname TEXT, value TEXT, fullname TEXT PRIMARY KEY) WITHOUT ROWID",
        )?;
        Ok(Box::new(TclvarTestTable))
    }

    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        self.create(ctx, args)
    }
}

impl VirtualTable for TclvarTestTable {
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        let mut z_str = String::new();
        let mut argv_idx = 0usize;

        for (i, c) in info.constraints.iter().enumerate() {
            if !c.usable {
                continue;
            }
            if c.op == VTabConstraintOp::Eq && c.i_column == 0 && !z_str.contains('e') {
                z_str.push('e');
                argv_idx += 1;
                info.constraint_usage[i] = VTabConstraintUsage {
                    argv_index: argv_idx,
                    omit: false,
                };
            } else if c.op == VTabConstraintOp::Match && c.i_column == 0 && !z_str.contains('m') {
                z_str.push('m');
                argv_idx += 1;
                info.constraint_usage[i] = VTabConstraintUsage {
                    argv_index: argv_idx,
                    omit: true,
                };
            } else if c.op == VTabConstraintOp::Glob && c.i_column == 2 && !z_str.contains('g') {
                z_str.push('g');
                argv_idx += 1;
                info.constraint_usage[i] = VTabConstraintUsage {
                    argv_index: argv_idx,
                    omit: tclvar_set_omit(),
                };
            } else if c.op == VTabConstraintOp::Regexp && c.i_column == 2 && !z_str.contains('r') {
                z_str.push('r');
                argv_idx += 1;
                info.constraint_usage[i] = VTabConstraintUsage {
                    argv_index: argv_idx,
                    omit: tclvar_set_omit(),
                };
            } else if c.op == VTabConstraintOp::Like && c.i_column == 2 && !z_str.contains('l') {
                z_str.push('l');
                argv_idx += 1;
                info.constraint_usage[i] = VTabConstraintUsage {
                    argv_index: argv_idx,
                    omit: tclvar_set_omit(),
                };
            }
        }
        info.idx_str = Some(z_str);
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(TclvarTestCursor::default()))
    }

    fn update(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        op: VTabUpdateOperation,
    ) -> Result<Option<i64>> {
        match op {
            VTabUpdateOperation::Delete { old_rowid } => {
                let var_name = value_as_tcl_text(&old_rowid);
                with_active_interp(|interp| {
                    let full = format!("::{}", var_name.trim_start_matches("::"));
                    let _ = interp.unset_var(&full, true);
                });
                Ok(None)
            }
            VTabUpdateOperation::Insert { values, .. } => {
                let fullname_val = values.get(3).cloned().unwrap_or(Value::Null);
                let Value::Text(z_name) = fullname_val else {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        "the 'fullname' column must be TEXT",
                    ));
                };
                let full = format!("::{}", z_name.trim_start_matches("::"));
                let val_opt = values.get(2).cloned().unwrap_or(Value::Null);
                with_active_interp(|interp| {
                    if val_opt.is_null() {
                        let _ = interp.unset_var(&full, true);
                    } else {
                        let _ = interp.set_var(&full, value_as_tcl_text(&val_opt));
                    }
                });
                Ok(None)
            }
            VTabUpdateOperation::Update {
                old_rowid,
                new_rowid,
                values,
            } => {
                let (Value::Text(old_name), Value::Text(new_name)) = (old_rowid, new_rowid) else {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        "prohibited TCL variable change",
                    ));
                };
                let val_opt = values.get(2).cloned().unwrap_or(Value::Null);
                with_active_interp(|interp| {
                    let old_full = format!("::{}", old_name.trim_start_matches("::"));
                    let new_full = format!("::{}", new_name.trim_start_matches("::"));
                    if old_name != new_name || val_opt.is_null() {
                        let _ = interp.unset_var(&old_full, true);
                    }
                    if !val_opt.is_null() {
                        let _ = interp.set_var(&new_full, value_as_tcl_text(&val_opt));
                    }
                });
                Ok(None)
            }
        }
    }
}

impl VirtualCursor for TclvarTestCursor {
    fn filter(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        _idx_num: i32,
        idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        self.rows.clear();
        self.pos = 0;

        let mut z_eq = String::new();
        let mut z_match = String::new();
        let mut z_glob = String::new();
        let mut z_regexp = String::new();
        let mut z_like = String::new();

        if let Some(s) = idx_str {
            for (i, ch) in s.chars().enumerate() {
                let txt = args.get(i).map_or_else(String::new, value_as_tcl_text);
                match ch {
                    'e' => z_eq = txt,
                    'm' => z_match = txt,
                    'g' => z_glob = txt,
                    'r' => z_regexp = txt,
                    'l' => z_like = txt,
                    _ => {}
                }
            }
        }

        let cmd = format!(
            "tclvar_filter_cmd {}",
            format_list(&[z_eq, z_match, z_glob, z_regexp, z_like])
        );
        let var_names = match eval_global_in_active_interp(&cmd) {
            Some((Ok(list_str), _)) => parse_list(&list_str).unwrap_or_default(),
            _ => Vec::new(),
        };

        for v in var_names {
            let clean = v.trim_start_matches("::").to_string();
            let arr_cmd = format!("array names {}", format_list(&[format!("::{clean}")]));
            let arr_keys = match eval_global_in_active_interp(&arr_cmd) {
                Some((Ok(k_str), _)) if !k_str.is_empty() => parse_list(&k_str).unwrap_or_default(),
                _ => Vec::new(),
            };
            if arr_keys.is_empty() {
                if let Some(Some(val)) =
                    with_active_interp(|interp| interp.get_var(&format!("::{clean}")).ok())
                {
                    self.rows.push([clean.clone(), String::new(), val, clean]);
                }
            } else {
                for key in arr_keys {
                    let full_lookup = format!("::{clean}({key})");
                    if let Some(Some(val)) =
                        with_active_interp(|interp| interp.get_var(&full_lookup).ok())
                    {
                        let fullname = format!("{clean}({key})");
                        self.rows.push([clean.clone(), key, val, fullname]);
                    }
                }
            }
        }
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.pos += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.pos >= self.rows.len()
    }

    fn column(&self, col_idx: usize) -> Result<Value> {
        Ok(self
            .rows
            .get(self.pos)
            .and_then(|r| r.get(col_idx))
            .map(|s| Value::Text(s.clone()))
            .unwrap_or(Value::Null))
    }

    fn rowid(&self) -> Result<i64> {
        Ok(0)
    }
}

// ============================================================================
// 5. `tcl` Test Module (`sqlite/src/test_bestindex.c`)
// ============================================================================

static NEXT_BESTINDEX_HDL: AtomicUsize = AtomicUsize::new(43);

pub struct TclVtabTestModule {
    pub default_cmd: Option<String>,
    pub allow_update: bool,
    /// the connection the module was registered on (`register_tcl_module DB`)
    pub(crate) db_id: crate::harness::DbId,
}

struct TclVtabTestTable {
    cmd: String,
    allow_update: bool,
    db_id: crate::harness::DbId,
}

#[derive(Default)]
struct TclVtabTestCursor {
    rows: Vec<Vec<Value>>,
    pos: usize,
}

fn constraint_op_tcl_name(op: VTabConstraintOp) -> String {
    match op {
        VTabConstraintOp::Eq => "eq".to_string(),
        VTabConstraintOp::Gt => "gt".to_string(),
        VTabConstraintOp::Le => "le".to_string(),
        VTabConstraintOp::Lt => "lt".to_string(),
        VTabConstraintOp::Ge => "ge".to_string(),
        VTabConstraintOp::Match => "match".to_string(),
        VTabConstraintOp::Like => "like".to_string(),
        VTabConstraintOp::Glob => "glob".to_string(),
        VTabConstraintOp::Regexp => "regexp".to_string(),
        VTabConstraintOp::Ne => "ne".to_string(),
        VTabConstraintOp::IsNot => "isnot".to_string(),
        VTabConstraintOp::IsNotNull => "isnotnull".to_string(),
        VTabConstraintOp::IsNull => "isnull".to_string(),
        VTabConstraintOp::Is => "is".to_string(),
        VTabConstraintOp::Limit => "limit".to_string(),
        VTabConstraintOp::Offset => "offset".to_string(),
        VTabConstraintOp::Function(n) => n.to_string(),
    }
}

impl VirtualTableModule for TclVtabTestModule {
    fn name(&self) -> &str {
        "tcl"
    }

    /// test_bestindex.c register_tcl_module: "if( objc==3 ){ pMod = &tclModuleUpdate; }" -
    /// only the module registered with an update default has an xUpdate
    fn is_read_only(&self) -> bool {
        !self.allow_update
    }

    /// (tclModule's xCreate is its xConnect: an eponymous table always exists, and without a
    /// default command its constructor fails with "wrong number of arguments")
    fn is_eponymous(&self) -> bool {
        true
    }

    fn create(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        let cmd = match args.len() {
            1 => dequote_vtab_arg(&args[0]),
            0 if self.default_cmd.is_some() => self.default_cmd.clone().unwrap(),
            _ => {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "wrong number of arguments",
                ));
            }
        };
        let script = format!("{cmd} xConnect");
        // (vtabCallConstructor runs xConnect while the statement that names the table is being
        // prepared: the script can run SQL on the connection, vtab.c:559)
        let mut lent_result = None;
        let db_id = self.db_id;
        ctx.with_lent_sql(&mut |sql| {
            lent_result = crate::harness::eval_global_lent(&script, db_id, sql);
        });
        let schema_sql = match lent_result.or_else(|| eval_global_in_active_interp(&script)) {
            Some((Ok(s), _)) => s,
            Some((Err(ctrl), _)) => {
                let msg = ctrl.err_msg();
                let code = if msg.eq_ignore_ascii_case("database schema has changed") {
                    ErrorCode::Schema
                } else {
                    ErrorCode::Error
                };
                return Err(SqliteError::new(code, msg));
            }
            None => return Err(SqliteError::misuse("no active Tcl interpreter")),
        };
        ctx.declare_vtab(&schema_sql).map_err(|e| {
            SqliteError::new(e.code, format!("declare_vtab: {}", sqlite_err_text(&e)))
        })?;
        Ok(Box::new(TclVtabTestTable {
            cmd,
            allow_update: self.allow_update,
            db_id: self.db_id,
        }))
    }

    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        self.create(ctx, args)
    }
}

/// What test_bestindex.c's `$hdl distinct|in|rhs_value|collation` report for one xBestIndex
/// call (the sqlite3_vtab_* answers, asked before the script runs).
struct TclBestIndexHandle {
    distinct: i32,
    in_query: Vec<bool>,
    rhs: Vec<Option<String>>,
    collation: Vec<String>,
}

impl VirtualTable for TclVtabTestTable {
    fn has_scalar_overloads(&self) -> bool {
        true
    }

    /// test_bestindex.c tclFindFunction: `CMD xFindFunction NARG NAME`; a result above 0
    /// overloads the function with tclFunction (`CMD function NAME ARGS...`, its result as
    /// TEXT).
    fn find_function(&self, name: &str, n_arg: usize) -> Option<VTabScalarFunction> {
        self.tcl_find_function(name, n_arg, None)
    }

    fn find_function_lent(&self, name: &str, n_arg: usize, sql: &mut dyn sqliters_types::LentSql) -> Option<VTabScalarFunction> {
        self.tcl_find_function(name, n_arg, Some(sql))
    }

    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        let n = info.constraints.len();
        let handle = TclBestIndexHandle {
            distinct: 0,
            in_query: info.constraints.iter().map(|c| c.in_values).collect(),
            rhs: vec![None; n],
            collation: vec!["BINARY".to_owned(); n],
        };
        self.tcl_best_index(info, &handle, None).map(|_| ())
    }

    fn best_index_engine(
        &self,
        info: &mut VTabIndexInfo,
        rhs_value: &dyn Fn(usize) -> Option<Value>,
        distinct: i32,
        _grouping_order: Option<&[VTabOrderBy]>,
    ) -> Result<()> {
        let n = info.constraints.len();
        let handle = TclBestIndexHandle {
            distinct,
            in_query: info.constraints.iter().map(|c| c.in_values).collect(),
            rhs: (0..n).map(|i| rhs_value(i).map(|v| value_as_tcl_text(&v))).collect(),
            collation: vec!["BINARY".to_owned(); n],
        };
        self.tcl_best_index(info, &handle, None).map(|_| ())
    }

    fn best_index_calls(&self, info: &mut VTabIndexInfo, calls: &mut dyn VTabIndexInfoCalls) -> Result<()> {
        let n = info.constraints.len();
        let handle = TclBestIndexHandle {
            distinct: calls.distinct(),
            in_query: (0..n).map(|i| calls.vtab_in(i, -1)).collect(),
            rhs: (0..n).map(|i| calls.rhs_value(i).map(|v| value_as_tcl_text(&v))).collect(),
            collation: (0..n).map(|i| calls.collation(i)).collect(),
        };
        // ($hdl in IDX BOOLEAN: sqlite3_vtab_in(pIdxInfo, IDX, BOOLEAN) once the script ran)
        for (i, b) in self.tcl_best_index(info, &handle, None)? {
            calls.vtab_in(i, b);
        }
        Ok(())
    }

    /// [`Self::best_index_calls`] with the connection the generator lends to xBestIndex
    /// (where.c:1775): the script can run SQL on it.
    fn best_index_lent(
        &self,
        info: &mut VTabIndexInfo,
        calls: &mut dyn VTabIndexInfoCalls,
        sql: &mut dyn sqliters_types::LentSql,
    ) -> Result<()> {
        let n = info.constraints.len();
        let handle = TclBestIndexHandle {
            distinct: calls.distinct(),
            in_query: (0..n).map(|i| calls.vtab_in(i, -1)).collect(),
            rhs: (0..n).map(|i| calls.rhs_value(i).map(|v| value_as_tcl_text(&v))).collect(),
            collation: (0..n).map(|i| calls.collation(i)).collect(),
        };
        for (i, b) in self.tcl_best_index(info, &handle, Some(sql))? {
            calls.vtab_in(i, b);
        }
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        let cmd = self.cmd.clone();
        Ok(Box::new(TclVtabBoundCursor {
            cmd,
            inner: TclVtabTestCursor::default(),
        }))
    }

    fn update(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        _op: VTabUpdateOperation,
    ) -> Result<Option<i64>> {
        if !self.allow_update {
            return Err(SqliteError::new(
                ErrorCode::ReadOnly,
                "table may not be modified",
            ));
        }
        let script = format!("{} xUpdate", self.cmd);
        match eval_global_in_active_interp(&script) {
            Some((Ok(s), _)) => {
                let rid = parse_tcl_int(s.trim()).ok_or_else(|| {
                    SqliteError::new(
                        ErrorCode::Error,
                        format!("expected integer but got \"{s}\""),
                    )
                })?;
                Ok(Some(rid))
            }
            Some((Err(ctrl), _)) => Err(SqliteError::new(ErrorCode::Error, ctrl.err_msg())),
            None => Err(SqliteError::misuse("no active Tcl interpreter")),
        }
    }
}

impl TclVtabTestTable {
    /// test_bestindex.c tclFindFunction (see [`VirtualTable::find_function`]).
    fn tcl_find_function(&self, name: &str, n_arg: usize, sql: Option<&mut dyn sqliters_types::LentSql>) -> Option<VTabScalarFunction> {
        let script = format!(
            "{} {}",
            self.cmd,
            format_list(&["xFindFunction".to_owned(), n_arg.to_string(), name.to_owned()])
        );
        let evaluated = match sql {
            Some(sql) => crate::harness::eval_global_lent(&script, self.db_id, sql),
            None => eval_global_in_active_interp(&script),
        };
        let ret = evaluated
            .and_then(|(r, _)| r.ok())
            .and_then(|r| parse_tcl_int(r.trim()))
            .unwrap_or(0);
        if ret <= 0 {
            return None;
        }
        let cmd = self.cmd.clone();
        let fname = name.to_owned();
        Some(VTabScalarFunction::new(ret as i32, move |args| {
            let mut words = vec!["function".to_owned(), fname.clone()];
            words.extend(args.iter().map(|a| value_as_tcl_text(&a.value)));
            let line = format!("{cmd} {}", format_list(&words));
            let text = match eval_global_in_active_interp(&line) {
                Some((Ok(t), _)) => t,
                Some((Err(ctrl), _)) => ctrl.err_msg(),
                None => return Err(SqliteError::new(ErrorCode::Error, "no active Tcl interpreter")),
            };
            Ok(RuntimeValue::plain(Value::Text(text)))
        }))
    }

    /// test_bestindex.c tclBestIndex: runs `CMD xBestIndex $hdl` and applies the list it
    /// returns. The result: the `$hdl in IDX BOOLEAN` requests the script made.
    fn tcl_best_index(
        &self,
        info: &mut VTabIndexInfo,
        handle: &TclBestIndexHandle,
        sql: Option<&mut dyn sqliters_types::LentSql>,
    ) -> Result<Vec<(usize, i32)>> {
        let hdl_num = NEXT_BESTINDEX_HDL.fetch_add(1, Ordering::Relaxed);

        let hdl_name = format!("bestindex{hdl_num}");

        // (testBestIndexObj: `column`, `usable`, `desc` and the mask are int objects, not strings:
        // a script that binds `$C(column)` binds an INTEGER)
        let constraints_str = format!(
            "[list {}]",
            info.constraints
                .iter()
                .map(|c| format!(
                    "[list op {} column [expr {{{}}}] usable [expr {{{}}}]]",
                    format_list(&[constraint_op_tcl_name(c.op)]),
                    c.i_column,
                    i32::from(c.usable)
                ))
                .collect::<Vec<_>>()
                .join(" ")
        );
        let orderby_str = format!(
            "[list {}]",
            info.order_by
                .iter()
                .map(|o| format!("[list column [expr {{{}}}] desc [expr {{{}}}]]", o.i_column, i32::from(o.desc)))
                .collect::<Vec<_>>()
                .join(" ")
        );
        let mask_str = format!("[expr {{{}}}]", info.col_used as i64);

        let tcl_list_of = |items: Vec<String>| format_list(&[format_list(&items)]);
        let in_query_str = tcl_list_of(handle.in_query.iter().map(|b| i32::from(*b).to_string()).collect());
        let rhs_known = tcl_list_of(handle.rhs.iter().map(|v| i32::from(v.is_some()).to_string()).collect());
        let rhs_str = tcl_list_of(handle.rhs.iter().map(|v| v.clone().unwrap_or_default()).collect());
        let coll_str = tcl_list_of(handle.collation.clone());
        // (testBestIndexObj: Tcl_GetIndexFromObj picks the sub-command, a unique prefix too)
        let proc_def = format!(
            "proc {hdl_name} {{sub args}} {{\n\
               set __subs {{constraints orderby mask distinct in rhs_value collation}}\n\
               if {{[lsearch -exact $__subs $sub] < 0}} {{\n\
                 set __m [list]\n\
                 foreach __s $__subs {{ if {{$sub ne \"\" && [string first $sub $__s] == 0}} {{ lappend __m $__s }} }}\n\
                 if {{[llength $__m] != 1}} {{\n\
                   set __k [expr {{[llength $__m] ? \"ambiguous\" : \"bad\"}}]\n\
                   error \"$__k sub-command \\\"$sub\\\": must be constraints, orderby, mask, distinct, in, rhs_value, or collation\"\n\
                 }}\n\
                 set sub [lindex $__m 0]\n\
               }}\n\
               switch -- $sub {{\n\
                 constraints {{ return {} }}\n\
                 orderby {{ return {} }}\n\
                 mask {{ return {mask_str} }}\n\
                 distinct {{ return {} }}\n\
                 in {{\n\
                   set idx [lindex $args 0]\n\
                   lappend ::__bi_inreq [list $idx [lindex $args 1]]\n\
                   return [lindex {} $idx]\n\
                 }}\n\
                 rhs_value {{\n\
                   set idx [lindex $args 0]\n\
                   if {{[lindex {} $idx]}} {{ return [lindex {} $idx] }}\n\
                   if {{[llength $args] >= 2}} {{ return [lindex $args 1] }}\n\
                   return \"\"\n\
                 }}\n\
                 collation {{ return [lindex {} [lindex $args 0]] }}\n\
               }}\n\
             }}",
            constraints_str,
            orderby_str,
            handle.distinct,
            in_query_str,
            rhs_known,
            rhs_str,
            coll_str,
        );

        let call_script = format!(
            "{proc_def}\n\
             unset -nocomplain ::__bi_inreq\n\
             set __bi_rc [catch {{{} xBestIndex {hdl_name}}} __bi_res]\n\
             catch {{rename {hdl_name} \"\"}}\n\
             if {{$__bi_rc}} {{ error $__bi_res }}\n\
             return $__bi_res",
            self.cmd
        );

        let evaluated = match sql {
            Some(sql) => crate::harness::eval_global_lent(&call_script, self.db_id, sql),
            None => eval_global_in_active_interp(&call_script),
        };
        let res_str = match evaluated {
            Some((Ok(s), _)) => s,
            Some((Err(TclControl::Return { value, .. }), _)) => value,
            Some((Err(ctrl), _)) => return Err(SqliteError::new(ErrorCode::Error, ctrl.err_msg())),
            None => return Err(SqliteError::misuse("no active Tcl interpreter")),
        };

        let elems = parse_list(&res_str).map_err(|e| SqliteError::new(ErrorCode::Error, e))?;
        if elems.len() % 2 != 0 {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("unexpected bestindex return list: {res_str}"),
            ));
        }

        let mut i_argv = 1usize;
        let mut i = 0usize;
        while i + 1 < elems.len() {
            let key = elems[i].as_str();
            let val = elems[i + 1].as_str();
            if key.eq_ignore_ascii_case("cost") {
                info.estimated_cost = parse_tcl_float(val).ok_or_else(|| {
                    SqliteError::new(ErrorCode::Error, format!("bad cost: {val}"))
                })?;
            } else if key.eq_ignore_ascii_case("orderby") {
                let v = parse_tcl_int(val).ok_or_else(|| {
                    SqliteError::new(ErrorCode::Error, format!("bad orderby: {val}"))
                })?;
                info.order_by_consumed = v != 0;
            } else if key.eq_ignore_ascii_case("idxnum") {
                let v = parse_tcl_int(val).ok_or_else(|| {
                    SqliteError::new(ErrorCode::Error, format!("bad idxnum: {val}"))
                })?;
                info.idx_num = v as i32;
            } else if key.eq_ignore_ascii_case("idxstr") {
                info.idx_str = Some(val.to_string());
            } else if key.eq_ignore_ascii_case("rows") {
                info.estimated_rows = parse_tcl_int(val).ok_or_else(|| {
                    SqliteError::new(ErrorCode::Error, format!("bad rows: {val}"))
                })?;
            } else if key.eq_ignore_ascii_case("use") || key.eq_ignore_ascii_case("omit") {
                let idx = parse_tcl_int(val).ok_or_else(|| {
                    SqliteError::new(ErrorCode::Error, format!("bad constraint index: {val}"))
                })?;
                if idx < 0 || (idx as usize) >= info.constraint_usage.len() {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        format!("unexpected: {idx}"),
                    ));
                }
                info.constraint_usage[idx as usize] = VTabConstraintUsage {
                    argv_index: i_argv,
                    omit: key.eq_ignore_ascii_case("omit"),
                };
                i_argv += 1;
            } else if key.eq_ignore_ascii_case("constraint") {
                return Err(SqliteError::new(ErrorCode::Constraint, val.to_string()));
            } else {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("unexpected: {key}"),
                ));
            }
            i += 2;
        }
        let requests = eval_global_in_active_interp("set ::__bi_inreq")
            .and_then(|(r, _)| r.ok())
            .unwrap_or_default();
        let _ = eval_global_in_active_interp("unset -nocomplain ::__bi_inreq");
        let mut out = Vec::new();
        for item in parse_list(&requests).unwrap_or_default() {
            let parts = parse_list(&item).unwrap_or_default();
            if let (Some(i), Some(b)) = (parts.first().and_then(|v| parse_tcl_int(v)), parts.get(1)) {
                let on = matches!(b.as_str(), "1" | "true" | "yes" | "on");
                out.push((i as usize, i32::from(on)));
            }
        }
        Ok(out)
    }
}

struct TclVtabBoundCursor {
    cmd: String,
    inner: TclVtabTestCursor,
}

impl TclVtabBoundCursor {
    fn tcl_filter(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        idx_str: Option<&str>,
        arg_strs: Vec<String>,
    ) -> Result<()> {
        self.inner.rows.clear();
        self.inner.pos = 0;

        let call = format!(
            "{} xFilter {} {} {}",
            self.cmd,
            idx_num,
            format_list(&[idx_str.unwrap_or("").to_string()]),
            format_list(&[format_list(&arg_strs)])
        );
        let res_str = match eval_global_in_active_interp(&call) {
            Some((Ok(s), _)) => s,
            Some((Err(ctrl), _)) => return Err(SqliteError::new(ErrorCode::Error, ctrl.err_msg())),
            None => return Err(SqliteError::misuse("no active Tcl interpreter")),
        };
        let elems = parse_list(&res_str).map_err(|e| SqliteError::new(ErrorCode::Error, e))?;
        let mut i = 0usize;
        while i + 1 < elems.len() {
            let key = elems[i].as_str();
            let val = elems[i + 1].as_str();
            if key.eq_ignore_ascii_case("sql") {
                let rows = ctx.query_sql(val, &[]).map_err(|e| {
                    SqliteError::new(e.code, format!("unexpected: {}", sqlite_err_text(&e)))
                })?;
                self.inner.rows = rows;
            } else {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("unexpected: {key}"),
                ));
            }
            i += 2;
        }
        Ok(())
    }
}

impl VirtualCursor for TclVtabBoundCursor {
    fn filter(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        let arg_strs: Vec<String> = args.iter().map(value_as_tcl_text).collect();
        self.tcl_filter(ctx, idx_num, idx_str, arg_strs)
    }

    /// tclFilter: an argument that is the list of an `IN (...)` constraint the module asked for
    /// whole (sqlite3_vtab_in_first / _next) goes to the script as a Tcl list.
    fn filter_c(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        idx_str: Option<&str>,
        args: &[Value],
        in_lists: &[Option<Vec<Value>>],
    ) -> Result<()> {
        let arg_strs: Vec<String> = args
            .iter()
            .enumerate()
            .map(|(i, v)| match in_lists.get(i) {
                Some(Some(list)) => format_list(&list.iter().map(value_as_tcl_text).collect::<Vec<_>>()),
                _ => value_as_tcl_text(v),
            })
            .collect();
        self.tcl_filter(ctx, idx_num, idx_str, arg_strs)
    }

    fn next(&mut self) -> Result<()> {
        self.inner.pos += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.inner.pos >= self.inner.rows.len()
    }

    fn column(&self, col_idx: usize) -> Result<Value> {
        Ok(self
            .inner
            .rows
            .get(self.inner.pos)
            .and_then(|r| r.get(col_idx + 1))
            .cloned()
            .unwrap_or(Value::Null))
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self
            .inner
            .rows
            .get(self.inner.pos)
            .and_then(|r| r.first())
            .map_or(0, Value::to_integer_lossy))
    }
}

// ============================================================================
// 6. `echo` / `echo_v2` Test Module (`sqlite/src/test8.c`)
// ============================================================================

pub struct EchoTestModule {
    pub module_name: &'static str,
    db_command: Arc<str>,
}

impl EchoTestModule {
    pub fn new(module_name: &'static str, db_command: &str) -> Self {
        let db_command = Arc::from(db_command.strip_prefix("::").unwrap_or(db_command));
        Self { module_name, db_command }
    }
}

struct EchoSharedMeta {
    db_command: Arc<str>,
    this_name: std::sync::Mutex<String>,
    backing_table: std::sync::Mutex<Option<String>>,
    log_table: Option<String>,
    is_pattern: bool,
    cols: Vec<String>,
    has_index: Vec<bool>,
    in_tx: AtomicBool,
}

struct EchoTestTable {
    meta: Arc<EchoSharedMeta>,
}

struct EchoTestCursor {
    meta: Arc<EchoSharedMeta>,
    rows: Vec<Vec<Value>>,
    pos: usize,
    /// `VTabHostContext::read_cursor_trips` when xFilter prepared the scan: echoFilter keeps
    /// the statement (`pCur->pStmt`) and steps it in every xNext, so a rollback that trips
    /// every cursor in between makes the next step fail.
    trip_seq: u64,
}

fn append_to_echo_module(elem: &str) {
    with_active_interp(|interp| append_echo_event(interp, elem));
}

fn append_echo_event(interp: &mut TclInterp<'_>, elem: &str) {
    let cur = interp.get_var("::echo_module").unwrap_or_default();
    let mut items = parse_list(&cur).unwrap_or_default();
    items.push(elem.to_string());
    let _ = interp.set_var("::echo_module", format_list(&items));
}

struct EchoSyncConnection<'a> {
    command: &'a str,
    host: &'a mut dyn VTabHostContext,
}

impl ScopedTclCommand for EchoSyncConnection<'_> {
    fn accepts(&self, name: &str) -> bool {
        name == self.command
    }

    fn invoke(
        &mut self,
        interp: &mut TclInterp<'_>,
        _name: &str,
        args: &[String],
        _bytearrays: &[bool],
    ) -> TclResult<String> {
        let wrong_args = || TclControl::Error(format!("wrong # args: should be \"{} eval SQL\"", self.command));
        let [method, sql] = args else { return Err(wrong_args()); };
        if method != "eval" {
            return Err(wrong_args());
        }
        let sql_error = |error| TclControl::Error(sqlite_err_text(&error));
        let mut rest = sql.as_str();
        let mut result = Vec::new();
        while !rest.trim().is_empty() {
            let (stmt_sql, tail) = sqliters_syntax::split_first_statement(rest);
            if sqliters_syntax::is_empty_or_comment(stmt_sql) {
                rest = tail;
                continue;
            }
            let (count, named) = sqliters_syntax::scan_sql_parameters(stmt_sql).map_err(sql_error)?;
            if count > sqliters_types::SQLITE_MAX_VARIABLE_NUMBER {
                return Err(TclControl::Error("variable number out of range".to_owned()));
            }
            let mut bindings = vec![Value::Null; count];
            for (name, index) in named {
                if let Some(value) = tcl_sql_parameter_value(interp, &name) {
                    bindings[index - 1] = value;
                }
            }
            let rows = self.host.execute_sync_sql(stmt_sql, &bindings).map_err(sql_error)?;
            result.extend(rows.iter().flatten().map(|value| value_to_tcl_scalar(value, "").text));
            rest = tail;
        }
        Ok(format_list(&result))
    }
}

fn check_echo_simulated_error(method: &str, backing: Option<&str>) -> Result<()> {
    let Some(tbl) = backing else {
        return Ok(());
    };
    let key = format!("::echo_module_fail({method},{tbl})");
    if let Some(Some(err_msg)) = with_active_interp(|interp| interp.get_var(&key).ok()) {
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("echo-vtab-error: {err_msg}"),
        ));
    }
    Ok(())
}

/// test8.c `getColumnNames` and `getIndexArray`: the column names of "SELECT * FROM %Q" (prepared,
/// not stepped) and, for each index of "PRAGMA index_list(%s)", whether its left-most column is
/// indexed. `index_info` of each index is stepped while the `index_list` statement is still
/// open, so both run in the one transaction (nVdbeRead>1, vdbeaux.c btreeEndTransaction).
fn echo_columns_and_indexes(sql: &mut dyn sqliters_types::LentSql, tbl: &str) -> Result<(Vec<String>, Vec<bool>)> {
    // (the legacy sqlite3_prepare(): V1)
    let stmt = sql.prepare_stmt(&format!("SELECT * FROM {}", quote_sql_str(tbl)), false, 0)?;
    let cols = stmt
        .downcast_ref::<sqliters_core::Statement>()
        .map_or_else(Vec::new, |s| s.column_names().to_vec());
    let _ = sql.finalize_stmt(stmt);

    let mut has_index = vec![false; cols.len()];
    let mut list = sql.prepare_stmt(&format!("PRAGMA index_list({tbl})"), false, 0)?;
    let mut rc: Result<()> = Ok(());
    loop {
        let row = match sql.step_stmt(&mut *list) {
            Ok(Some(row)) => row,
            Ok(None) => break,
            // ("while( pStmt && sqlite3_step(pStmt)==SQLITE_ROW )": sqlite3_finalize() reports it)
            Err(error) => {
                rc = Err(error);
                break;
            }
        };
        let Some(Value::Text(idx_name)) = row.get(1).cloned() else { continue };
        let mut info = match sql.prepare_stmt(&format!("PRAGMA index_info({idx_name})"), false, 0) {
            Ok(info) => info,
            Err(error) => {
                rc = Err(error);
                break;
            }
        };
        if let Ok(Some(info_row)) = sql.step_stmt(&mut *info) {
            let cid = info_row.get(1).map_or(-1, Value::to_integer_lossy);
            if cid >= 0 && (cid as usize) < has_index.len() {
                has_index[cid as usize] = true;
            }
        }
        if let Err(error) = sql.finalize_stmt(info) {
            rc = Err(error);
            break;
        }
    }
    let finalized = sql.finalize_stmt(list);
    rc?;
    finalized?;
    Ok((cols, has_index))
}

fn echo_hash_string(s: &str) -> i32 {
    let mut val = 0u32;
    for &b in s.as_bytes() {
        val = val.wrapping_shl(3).wrapping_add(u32::from(b));
    }
    (val & 0x7fff_ffff) as i32
}

impl EchoTestModule {
    fn construct(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
        is_create: bool,
    ) -> Result<Box<dyn VirtualTable>> {
        append_to_echo_module(if is_create { "xCreate" } else { "xConnect" });

        let this_name = ctx.table_name().to_string();
        let mut is_pattern = false;
        let backing_table = if let Some(first) = args.first() {
            let deq = dequote_vtab_arg(first);
            if let Some(rest) = deq.strip_prefix('*') {
                is_pattern = true;
                Some(format!("{this_name}{rest}"))
            } else {
                Some(deq)
            }
        } else {
            None
        };

        append_to_echo_module(self.module_name);
        append_to_echo_module(ctx.db_name());
        append_to_echo_module(&this_name);
        for a in args {
            append_to_echo_module(a);
        }

        let mut cols = Vec::new();
        let mut has_index = Vec::new();

        if let Some(ref tbl) = backing_table {
            // echoDeclareVtab: "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?"
            // is prepared, bound and stepped once on the connection (test8.c:259-284); the
            // statement runs in a transaction of its own
            let select_sql = format!(
                "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = {}",
                quote_sql_str(tbl)
            );
            let mut schema_rows = None;
            if !ctx.with_lent_sql(&mut |sql| {
                schema_rows = Some(sql.execute_one(&select_sql, true, &mut |_| None).map(|(_, _, rows)| rows));
            }) {
                schema_rows = Some(ctx.query_sql(&select_sql, &[]));
            }
            let schema_rows = schema_rows.expect("ran")?;
            let Some(first_row) = schema_rows.first() else {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("vtable constructor failed: {this_name}"),
                ));
            };
            let create_sql = first_row
                .first()
                .map_or_else(String::new, value_as_tcl_text);
            // echoConstructor: a failing echoDeclareVtab() returns SQLITE_ERROR without an
            // error message, so vtabCallConstructor() reports "vtable constructor failed"
            ctx.declare_vtab(&create_sql).map_err(|_| {
                SqliteError::new(ErrorCode::Error, format!("vtable constructor failed: {this_name}"))
            })?;

            // getColumnNames, getIndexArray (test8.c:160-330)
            let mut shape = None;
            if !ctx.with_lent_sql(&mut |sql| {
                shape = Some(echo_columns_and_indexes(sql, tbl));
            }) {
                return Err(SqliteError::misuse("no SQL access here"));
            }
            (cols, has_index) = shape.expect("ran")?;

            // (test8.c counts in xBestIndex (echoBestIndex), not in the constructor)
        }

        let mut log_table = None;
        if is_create && args.len() == 2 {
            let log_name = args[1].clone();
            ctx.execute_sql(
                &format!("CREATE TABLE {}(logmsg)", quote_sql_str(&log_name)),
                &[],
            )?;
            log_table = Some(log_name);
        }

        let meta = Arc::new(EchoSharedMeta {
            db_command: Arc::clone(&self.db_command),
            this_name: std::sync::Mutex::new(this_name),
            backing_table: std::sync::Mutex::new(backing_table),
            log_table,
            is_pattern,
            cols,
            has_index,
            in_tx: AtomicBool::new(is_create),
        });
        Ok(Box::new(EchoTestTable { meta }))
    }
}

impl VirtualTableModule for EchoTestModule {
    fn name(&self) -> &str {
        self.module_name
    }

    fn create(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        self.construct(ctx, args, true)
    }

    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        self.construct(ctx, args, false)
    }
}

impl VirtualTable for EchoTestTable {
    fn has_scalar_overloads(&self) -> bool {
        true
    }

    fn find_function(&self, name: &str, _n_arg: usize) -> Option<VTabScalarFunction> {
        const COMMAND: &str = "::echo_glob_overload";
        if name != "glob"
            || !with_active_interp(|interp| interp.has_registered_command(COMMAND)).unwrap_or(false)
        {
            return None;
        }
        Some(VTabScalarFunction::new(1, |args| {
            let mut words = Vec::with_capacity(args.len() + 1);
            words.push(COMMAND.to_owned());
            words.extend(args.iter().map(|value| value_as_tcl_text(&value.value)));
            let Some((result, _)) = eval_global_in_active_interp(&format_list(&words)) else {
                return Err(SqliteError::new(ErrorCode::Error, "no active Tcl interpreter"));
            };
            result.map(|text| RuntimeValue::plain(Value::Text(text)))
                .map_err(|error| SqliteError::new(ErrorCode::Error, error.err_msg()))
        }))
    }

    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        self.echo_best_index(info, None)
    }

    /// test8.c echoBestIndex: "SELECT count(*) FROM %Q" is prepared and stepped on the connection
    /// the generator lends (where.c:1775) unless `echo_module_cost` is set.
    fn best_index_lent(
        &self,
        info: &mut VTabIndexInfo,
        _calls: &mut dyn VTabIndexInfoCalls,
        sql: &mut dyn sqliters_types::LentSql,
    ) -> Result<()> {
        let has_cost = with_active_interp(|interp| interp.get_var("::echo_module_cost").is_ok())
            .unwrap_or(false);
        let backing = self.meta.backing_table.lock().unwrap_or_else(|e| e.into_inner()).clone();
        // (echoBestIndex simulates its error before it counts)
        check_echo_simulated_error("xBestIndex", backing.as_deref())?;
        let count = if has_cost {
            None
        } else {
            let query = format!("SELECT count(*) FROM {}", quote_sql_str(&backing.unwrap_or_default()));
            let (_, _, rows) = sql.execute_one(&query, true, &mut |_| None)?;
            Some(rows.first().and_then(|r| r.first()).map_or(0, Value::to_integer_lossy))
        };
        self.echo_best_index(info, count)
    }
    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        let backing = self
            .meta
            .backing_table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        check_echo_simulated_error("xOpen", backing.as_deref())?;
        Ok(Box::new(EchoTestCursor {
            meta: Arc::clone(&self.meta),
            rows: Vec::new(),
            pos: 0,
            trip_seq: 0,
        }))
    }

    fn update(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        op: VTabUpdateOperation,
    ) -> Result<Option<i64>> {
        let backing = self
            .meta
            .backing_table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        check_echo_simulated_error("xUpdate", backing.as_deref())?;
        let Some(tbl) = backing else {
            return Err(SqliteError::new(ErrorCode::Error, "no backing table"));
        };

        // The echo module steps a nested SQL statement, including its change counters.
        let dml_res = match op {
            VTabUpdateOperation::Delete { old_rowid } => {
                let sql = format!("DELETE FROM {} WHERE rowid = ?1", quote_sql_str(&tbl));
                ctx.execute_sql_counted(&sql, &[old_rowid]).map(|_| None)
            }
            VTabUpdateOperation::Insert { new_rowid, values } => {
                let mut col_list = Vec::new();
                let mut placeholders = Vec::new();
                let mut params = Vec::new();
                if let Some(rid) = new_rowid.filter(|v| matches!(v, Value::Integer(_))) {
                    col_list.push("rowid".to_string());
                    params.push(rid);
                    placeholders.push(format!("?{}", params.len()));
                }
                for (i, v) in values.into_iter().enumerate() {
                    if let Some(cname) = self.meta.cols.get(i) {
                        col_list.push(quote_sql_str(cname));
                        params.push(v);
                        placeholders.push(format!("?{}", params.len()));
                    }
                }
                let sql = format!(
                    "INSERT INTO {} ({}) VALUES({})",
                    quote_sql_str(&tbl),
                    col_list.join(", "),
                    placeholders.join(", ")
                );
                ctx.execute_sql_counted(&sql, &params)
                    .map(|_| Some(ctx.last_insert_rowid()))
            }
            VTabUpdateOperation::Update {
                old_rowid,
                new_rowid,
                values,
            } => {
                let mut sets = Vec::new();
                let mut params = Vec::new();
                if matches!(new_rowid, Value::Integer(_)) {
                    params.push(new_rowid);
                    sets.push(format!("rowid=?{}", params.len()));
                }
                for (i, v) in values.into_iter().enumerate() {
                    if let Some(cname) = self.meta.cols.get(i) {
                        params.push(v);
                        sets.push(format!("{} = ?{}", quote_sql_str(cname), params.len()));
                    }
                }
                params.push(old_rowid);
                let sql = format!(
                    "UPDATE {} SET {} WHERE rowid=?{}",
                    quote_sql_str(&tbl),
                    sets.join(", "),
                    params.len()
                );
                ctx.execute_sql_counted(&sql, &params).map(|_| None)
            }
        };

        let returned_rowid = dml_res.map_err(|mut error| {
            if error.code != ErrorCode::NoMem {
                error.message = format!("echo-vtab-error: {}", sqlite_err_text(&error));
            }
            error
        })?;

        Ok(returned_rowid)
    }

    fn begin(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        let backing = self
            .meta
            .backing_table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        check_echo_simulated_error("xBegin", backing.as_deref())?;
        let tbl = backing.unwrap_or_default();
        append_to_echo_module("xBegin");
        append_to_echo_module(&format!("echo({tbl})"));
        let begin_fail = with_active_interp(|interp| {
            interp
                .get_var("::echo_module_begin_fail")
                .ok()
                .is_some_and(|v| v == tbl)
        })
        .unwrap_or(false);
        if begin_fail {
            return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
        }
        self.meta.in_tx.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn sync(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        let backing = self
            .meta
            .backing_table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        check_echo_simulated_error("xSync", backing.as_deref())?;
        let tbl = backing.unwrap_or_default();
        with_active_interp(|interp| {
            let mut connection = EchoSyncConnection { command: &self.meta.db_command, host: ctx };
            interp.with_scoped_command(&mut connection, |interp| {
                append_echo_event(interp, "xSync");
                append_echo_event(interp, &format!("echo({tbl})"));
            });
        });
        let sync_fail = with_active_interp(|interp| {
            interp
                .get_var("::echo_module_sync_fail")
                .ok()
                .is_some_and(|v| v == tbl)
        })
        .unwrap_or(false);
        if sync_fail {
            // The echo fixture returns -1 without setting sqlite3_vtab.zErrMsg.
            return Err(SqliteError::with_extended(-1, "unknown error"));
        }
        Ok(())
    }

    fn commit(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        let backing = self
            .meta
            .backing_table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        check_echo_simulated_error("xCommit", backing.as_deref())?;
        let tbl = backing.unwrap_or_default();
        append_to_echo_module("xCommit");
        append_to_echo_module(&format!("echo({tbl})"));
        self.meta.in_tx.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn rollback(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        let backing = self
            .meta
            .backing_table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_default();
        append_to_echo_module("xRollback");
        append_to_echo_module(&format!("echo({backing})"));
        self.meta.in_tx.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn has_rename(&self) -> bool {
        true
    }

    fn rename(&mut self, ctx: &mut dyn VTabHostContext, new_name: &str) -> Result<()> {
        let backing = self
            .meta
            .backing_table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        check_echo_simulated_error("xRename", backing.as_deref())?;
        if self.meta.is_pattern
            && let Some(ref cur_backing) = backing
        {
            let cur_this = self
                .meta
                .this_name
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let suffix = cur_backing.strip_prefix(&cur_this).unwrap_or("");
            let new_backing = format!("{new_name}{suffix}");
            let sql = format!("ALTER TABLE {cur_backing} RENAME TO {new_backing}");
            ctx.execute_sql(&sql, &[])
                .map_err(|_| SqliteError::new(ErrorCode::Error, "SQL logic error"))?;
            *self
                .meta
                .this_name
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = new_name.to_string();
            *self
                .meta
                .backing_table
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(new_backing);
        }
        Ok(())
    }

    fn destroy(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        append_to_echo_module("xDestroy");
        if let Some(ref log_tbl) = self.meta.log_table {
            ctx.execute_sql(&format!("DROP TABLE {}", quote_sql_str(log_tbl)), &[])?;
        }
        Ok(())
    }

    fn disconnect(&mut self) -> Result<()> {
        append_to_echo_module("xDisconnect");
        Ok(())
    }
}

impl EchoTestTable {
    fn echo_best_index(&self, info: &mut VTabIndexInfo, counted: Option<i64>) -> Result<()> {
        let backing = self
            .meta
            .backing_table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        check_echo_simulated_error("xBestIndex", backing.as_deref())?;

        let (ignore_usable, custom_cost) = with_active_interp(|interp| {
            let ign = interp.get_var("::echo_module_ignore_usable").is_ok();
            let cost_opt = interp
                .get_var("::echo_module_cost")
                .ok()
                .and_then(|s| parse_tcl_float(&s));
            (ign, cost_opt)
        })
        .unwrap_or((false, None));

        let tbl = backing.unwrap_or_default();
        let n_row = counted.unwrap_or(0).max(0);

        let mut z_col = String::new();
        for (i, col_name) in self.meta.cols.iter().enumerate() {
            let bit = 1u64 << i.min(63);
            if (info.col_used & bit) != 0 {
                z_col.push_str(", ");
                z_col.push_str(col_name);
            } else {
                z_col.push_str(", NULL");
            }
        }
        let mut z_query = format!("SELECT rowid{z_col} FROM {}", quote_sql_str(&tbl));
        let mut z_sep = "WHERE";
        let mut n_arg = 0usize;
        let mut use_idx = false;

        for (i, c) in info.constraints.iter().enumerate() {
            if !ignore_usable && !c.usable {
                continue;
            }
            let i_col = c.i_column;
            let indexed = i_col < 0
                || (i_col >= 0
                    && self
                        .meta
                        .has_index
                        .get(i_col as usize)
                        .copied()
                        .unwrap_or(false));
            if !indexed {
                continue;
            }
            let col_expr = if i_col >= 0 {
                self.meta
                    .cols
                    .get(i_col as usize)
                    .map_or("rowid", String::as_str)
            } else {
                "rowid"
            };
            let op_opt = match c.op {
                VTabConstraintOp::Eq => Some("="),
                VTabConstraintOp::Lt => Some("<"),
                VTabConstraintOp::Gt => Some(">"),
                VTabConstraintOp::Le => Some("<="),
                VTabConstraintOp::Ge => Some(">="),
                VTabConstraintOp::Match => Some("LIKE"),
                VTabConstraintOp::Like => Some("like"),
                VTabConstraintOp::Glob => Some("glob"),
                VTabConstraintOp::Regexp => Some("regexp"),
                _ => None,
            };
            if let Some(z_op) = op_opt {
                use_idx = true;
                if z_op == "LIKE" {
                    z_query.push_str(&format!(" {z_sep} {col_expr} LIKE (SELECT '%'||?||'%')"));
                } else {
                    z_query.push_str(&format!(" {z_sep} {col_expr} {z_op} ?"));
                }
                z_sep = "AND";
                n_arg += 1;
                info.constraint_usage[i] = VTabConstraintUsage {
                    argv_index: n_arg,
                    omit: true,
                };
            }
        }

        if info.order_by.len() == 1 {
            let ob = info.order_by[0];
            let indexed = ob.i_column < 0
                || (ob.i_column >= 0
                    && self
                        .meta
                        .has_index
                        .get(ob.i_column as usize)
                        .copied()
                        .unwrap_or(false));
            if indexed {
                let col_expr = if ob.i_column >= 0 {
                    self.meta
                        .cols
                        .get(ob.i_column as usize)
                        .map_or("rowid", String::as_str)
                } else {
                    "rowid"
                };
                let dir = if ob.desc { "DESC" } else { "ASC" };
                z_query.push_str(&format!(" ORDER BY {col_expr} {dir}"));
                info.order_by_consumed = true;
            }
        }

        append_to_echo_module("xBestIndex");
        append_to_echo_module(&z_query);

        info.idx_num = echo_hash_string(&z_query);
        info.idx_str = Some(z_query);
        info.estimated_cost = if let Some(cost) = custom_cost {
            cost
        } else if use_idx {
            let mut log2_est = 0.0;
            for bit in 0..31 {
                if (n_row & (1i64 << bit)) != 0 {
                    log2_est = f64::from(bit);
                }
            }
            log2_est
        } else {
            n_row as f64
        };
        Ok(())
    }
}

impl VirtualCursor for EchoTestCursor {
    fn filter(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        let backing = self
            .meta
            .backing_table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        check_echo_simulated_error("xFilter", backing.as_deref())?;

        let z_sql = idx_str.unwrap_or("");
        debug_assert_eq!(idx_num, echo_hash_string(z_sql));

        append_to_echo_module("xFilter");
        append_to_echo_module(z_sql);
        for a in args {
            append_to_echo_module(&value_as_tcl_text(a));
        }

        // echoFilter: prepareAndCollectError() keeps the message of a failed prepare in
        // zErrMsg; a failed sqlite3_step() (a table lock held by another connection, tested by
        // vtab_shared-1.8.2) only returns its code, so the statement reports the code's text.
        self.rows = ctx.query_sql(z_sql, args).map_err(|e| {
            if e.code == ErrorCode::Locked && e.message.starts_with("database table is locked") {
                SqliteError::with_extended(e.extended_code.max(e.code as i32), ErrorCode::Locked.as_str())
            } else {
                e
            }
        })?;
        self.pos = 0;
        self.trip_seq = ctx.read_cursor_trips();

        check_echo_simulated_error("xNext", backing.as_deref())?;
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        let backing = self
            .meta
            .backing_table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        check_echo_simulated_error("xNext", backing.as_deref())?;
        self.pos += 1;
        Ok(())
    }

    fn next_ctx(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        // echoNext: sqlite3_step(pCur->pStmt) while the statement is on a row; a step after a
        // rollback tripped its cursor fails, and sqlite3_finalize returns that error
        // (SQLITE_ABORT: the connection has no extended result codes).
        if self.pos < self.rows.len() && ctx.read_cursor_trips() != self.trip_seq {
            let backing = self
                .meta
                .backing_table
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            check_echo_simulated_error("xNext", backing.as_deref())?;
            self.pos = self.rows.len();
            return Err(SqliteError::new(ErrorCode::Abort, "query aborted"));
        }
        self.next()
    }

    fn eof(&self) -> bool {
        self.pos >= self.rows.len()
    }

    fn column(&self, col_idx: usize) -> Result<Value> {
        let backing = self
            .meta
            .backing_table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        check_echo_simulated_error("xColumn", backing.as_deref())?;
        Ok(self
            .rows
            .get(self.pos)
            .and_then(|r| r.get(col_idx + 1))
            .cloned()
            .unwrap_or(Value::Null))
    }

    fn rowid(&self) -> Result<i64> {
        let backing = self
            .meta
            .backing_table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        check_echo_simulated_error("xRowid", backing.as_deref())?;
        Ok(self
            .rows
            .get(self.pos)
            .and_then(|r| r.first())
            .map_or(0, Value::to_integer_lossy))
    }
}

// ============================================================================
// `vtablog` (`sqlite/ext/misc/vtablog.c`)
// ============================================================================

const VTABLOG_MAX_ROWS: i64 = 100_000;
const VTABLOG_XCREATE: usize = 0;
const VTABLOG_XCONNECT: usize = 1;
const VTABLOG_XBESTINDEX: usize = 2;
const VTABLOG_XDISCONNECT: usize = 3;
const VTABLOG_XDESTROY: usize = 4;
const VTABLOG_XOPEN: usize = 5;
const VTABLOG_XCLOSE: usize = 6;
const VTABLOG_XFILTER: usize = 7;
const VTABLOG_XNEXT: usize = 8;
const VTABLOG_XEOF: usize = 9;
const VTABLOG_XCOLUMN: usize = 10;
const VTABLOG_XROWID: usize = 11;
const VTABLOG_XUPDATE: usize = 12;
const VTABLOG_XBEGIN: usize = 13;
const VTABLOG_XSYNC: usize = 14;
const VTABLOG_XCOMMIT: usize = 15;
const VTABLOG_XROLLBACK: usize = 16;
const VTABLOG_XFINDFUNCTION: usize = 17;
const VTABLOG_XRENAME: usize = 18;
const VTABLOG_XSAVEPOINT: usize = 19;
const VTABLOG_XRELEASE: usize = 20;
const VTABLOG_XROLLBACKTO: usize = 21;
const VTABLOG_XINTEGRITY: usize = 22;
const VTABLOG_NMETHOD: usize = 23;

const VTABLOG_METHOD_NAMES: [&str; VTABLOG_NMETHOD] = [
    "xCreate",     "xConnect",     "xBestIndex",    "xDisconnect",
    "xDestroy",    "xOpen",        "xClose",        "xFilter",
    "xNext",       "xEof",         "xColumn",       "xRowid",
    "xUpdate",     "xBegin",       "xSync",         "xCommit",
    "xRollback",   "xFindFunction","xRename",       "xSavepoint",
    "xRelease",    "xRollbackTo",  "xIntegrity",
];

fn vtablog_parameter<'a>(tag: &str, arg: &'a str) -> Option<&'a str> {
    let s = arg.trim_start();
    if s.len() < tag.len() || !s[..tag.len()].eq_ignore_ascii_case(tag) {
        return None;
    }
    let rest = s[tag.len()..].trim_start();
    let val = rest.strip_prefix('=')?;
    Some(val.trim_start())
}

fn vtablog_dequote(raw: &str) -> String {
    let s = raw.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 2 || (bytes[0] != b'\'' && bytes[0] != b'"') || bytes[bytes.len() - 1] != bytes[0] {
        return s.to_owned();
    }
    let q = bytes[0] as char;
    let inner = &s[1..s.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c == q && chars.peek() == Some(&q) {
            chars.next();
        }
        out.push(c);
    }
    out
}

fn vtablog_string_parameter(
    param: &str,
    arg: &str,
    out: &mut Option<String>,
) -> Result<bool> {
    let Some(val) = vtablog_parameter(param, arg) else {
        return Ok(false);
    };
    if out.is_some() {
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("more than one '{param}' parameter"),
        ));
    }
    *out = Some(vtablog_dequote(val));
    Ok(true)
}

fn vtablog_quote_value(out: &mut String, v: &Value) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Integer(n) => {
            let _ = write!(out, "{n}");
        }
        Value::Real(r) => {
            let _ = write!(out, "{}", format_sqlite_real(*r));
        }
        Value::Blob(b) => {
            out.push('"');
            for byte in b {
                let _ = write!(out, "{byte:02x}");
            }
            out.push('"');
        }
        Value::Text(s) => {
            out.push('"');
            for b in s.bytes() {
                if b >= b' ' && b != b'\\' && b != b'"' {
                    out.push(b as char);
                } else {
                    let _ = write!(out, "\\u{b:04x}");
                }
            }
            out.push('"');
        }
        Value::RawText(b) => {
            out.push('"');
            for &byte in b {
                if byte >= b' ' && byte != b'\\' && byte != b'"' {
                    out.push(byte as char);
                } else {
                    let _ = write!(out, "\\u{byte:04x}");
                }
            }
            out.push('"');
        }
    }
}

fn vtablog_do_log_lent(
    sql_conn: &mut dyn sqliters_types::LentSql,
    cmd: Option<&str>,
    tab_name: &str,
    api_name: &str,
    content: Option<&str>,
    relay_err: bool,
) -> Result<()> {
    let Some(cmd) = cmd else {
        return Ok(());
    };
    let trimmed_content = content.map(|c| c.trim_end().to_owned());
    let res = sql_conn.execute_one(cmd, false, &mut |name| {
        match name {
            "$table" | "table" => Some(Value::Text(tab_name.to_owned())),
            "$api" | "api" => Some(Value::Text(api_name.to_owned())),
            "$content" | "content" => trimmed_content.as_ref().map(|s| Value::Text(s.clone())),
            _ => None,
        }
    });
    match res {
        Ok(_) => Ok(()),
        Err(e) if relay_err => Err(e),
        Err(_) => Ok(()),
    }
}

fn vtablog_do_log_ctx(
    ctx: &mut dyn VTabHostContext,
    cmd: Option<&str>,
    tab_name: &str,
    api_name: &str,
    content: Option<&str>,
    relay_err: bool,
) -> Result<()> {
    let Some(cmd) = cmd else {
        return Ok(());
    };
    let mut result: Result<()> = Ok(());
    ctx.with_lent_sql(&mut |sql_conn| {
        result = vtablog_do_log_lent(sql_conn, Some(cmd), tab_name, api_name, content, relay_err);
    });
    result
}

struct VtabLogState {
    name: std::sync::Mutex<String>,
    command: Option<String>,
    method_cmds: [Option<String>; VTABLOG_NMETHOD],
    n_row: i64,
    n_cursor: AtomicUsize,
    relay_err: bool,
}

impl VtabLogState {
    fn cmd(&self, method: usize) -> Option<&str> {
        self.method_cmds[method].as_deref().or(self.command.as_deref())
    }

    fn tab_name(&self) -> String {
        self.name.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn log_ctx(&self, ctx: &mut dyn VTabHostContext, method: usize, content: Option<&str>) -> Result<()> {
        let cmd = self.cmd(method);
        let tab = self.tab_name();
        vtablog_do_log_ctx(ctx, cmd, &tab, VTABLOG_METHOD_NAMES[method], content, self.relay_err && cmd.is_some())
    }
}

/// Port of `sqlite/ext/misc/vtablog.c` for testing recursive SQL in virtual table methods.
pub struct VtabLogModule;

struct VtabLogTable {
    state: Arc<VtabLogState>,
}

struct VtabLogCursor {
    state: Arc<VtabLogState>,
    cursor_id: usize,
    rowid: i64,
}

impl VtabLogModule {
    fn connect_create(
        ctx: &mut dyn VTabHostContext,
        args: &[String],
        is_create: bool,
    ) -> Result<Box<dyn VirtualTable>> {
        let mut schema: Option<String> = None;
        let mut nrow_str: Option<String> = None;
        let mut command: Option<String> = None;
        let mut relay_str: Option<String> = None;
        let mut method_cmds: [Option<String>; VTABLOG_NMETHOD] = std::array::from_fn(|_| None);
        let api_idx = if is_create { VTABLOG_XCREATE } else { VTABLOG_XCONNECT };
        let tab_name = ctx.table_name().to_owned();

        let mut content = format!("{{argc:{},\n argv:[", args.len() + 3);
        let _ = write!(content, "  \"vtablog\",\n  \"{}\",\n  \"{}\",\n", ctx.db_name(), tab_name);
        for a in args {
            let _ = write!(content, "  \"{a}\",\n");
        }
        content.push(']');

        for a in args {
            let mut matched = vtablog_string_parameter("schema", a, &mut schema)?;
            if !matched {
                matched = vtablog_string_parameter("rows", a, &mut nrow_str)?;
            }
            if !matched {
                matched = vtablog_string_parameter("command", a, &mut command)?;
            }
            if !matched {
                matched = vtablog_string_parameter("relay_errors", a, &mut relay_str)?;
            }
            for j in 0..VTABLOG_NMETHOD {
                if !matched {
                    matched = vtablog_string_parameter(VTABLOG_METHOD_NAMES[j], a, &mut method_cmds[j])?;
                }
            }
        }
        let relay_err = relay_str.as_deref().is_some_and(|s| s.trim().parse::<i64>().unwrap_or(0) != 0);
        let schema_sql = schema.unwrap_or_else(|| "CREATE TABLE x(a,b);".to_owned());
        let _ = write!(content, ",schema:\"{schema_sql}\"");
        let n_row = nrow_str
            .as_deref()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(10)
            .min(VTABLOG_MAX_ROWS);

        let decl_res = ctx.declare_vtab(&schema_sql);
        let _ = write!(content, ",nrow:{n_row},relay_errors:{}}} ", i32::from(relay_err));
        let cmd = method_cmds[api_idx].as_deref().or(command.as_deref());
        if decl_res.is_ok() && relay_err && cmd.is_some() {
            vtablog_do_log_ctx(ctx, cmd, &tab_name, VTABLOG_METHOD_NAMES[api_idx], Some(&content), true)?;
        } else {
            let _ = vtablog_do_log_ctx(ctx, cmd, &tab_name, VTABLOG_METHOD_NAMES[api_idx], Some(&content), false);
            decl_res?;
        }
        Ok(Box::new(VtabLogTable {
            state: Arc::new(VtabLogState {
                name: std::sync::Mutex::new(tab_name),
                command,
                method_cmds,
                n_row,
                n_cursor: AtomicUsize::new(0),
                relay_err,
            }),
        }))
    }
}

impl VirtualTableModule for VtabLogModule {
    fn name(&self) -> &str {
        "vtablog"
    }

    fn create(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        Self::connect_create(ctx, args, true)
    }

    fn connect(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        Self::connect_create(ctx, args, false)
    }

    fn shadow_table_suffixes(&self) -> &[&str] {
        &["shadow"]
    }
}

impl VirtualTable for VtabLogTable {
    fn has_scalar_overloads(&self) -> bool {
        self.state.cmd(VTABLOG_XFINDFUNCTION).is_some()
    }

    fn find_function_lent(
        &self,
        name: &str,
        n_arg: usize,
        sql: &mut dyn sqliters_types::LentSql,
    ) -> Option<VTabScalarFunction> {
        let content = format!("{{nArg:{n_arg}, zName:\"{name}\"}}");
        let tab = self.state.tab_name();
        let _ = vtablog_do_log_lent(sql, self.state.cmd(VTABLOG_XFINDFUNCTION), &tab, "xFindMethod", Some(&content), false);
        None
    }

    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        info.estimated_cost = 500.0;
        info.estimated_rows = 500;
        Ok(())
    }

    fn best_index_lent(
        &self,
        info: &mut VTabIndexInfo,
        _calls: &mut dyn VTabIndexInfoCalls,
        sql: &mut dyn sqliters_types::LentSql,
    ) -> Result<()> {
        info.estimated_cost = 500.0;
        info.estimated_rows = 500;
        let cmd = self.state.cmd(VTABLOG_XBESTINDEX);
        if cmd.is_some() {
            let content = format!("{{nConstraint:{}, nOrderBy:{}}}", info.constraints.len(), info.order_by.len());
            let tab = self.state.tab_name();
            vtablog_do_log_lent(sql, cmd, &tab, "xBestIndex", Some(&content), self.state.relay_err)?;
        }
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        let id = self.state.n_cursor.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(Box::new(VtabLogCursor {
            state: Arc::clone(&self.state),
            cursor_id: id,
            rowid: 0,
        }))
    }

    fn open_ctx(&self, ctx: &mut dyn VTabHostContext) -> Result<Box<dyn VirtualCursor>> {
        let id = self.state.n_cursor.fetch_add(1, Ordering::Relaxed) + 1;
        let content = format!("{{cursor={id}}}");
        self.state.log_ctx(ctx, VTABLOG_XOPEN, Some(&content))?;
        Ok(Box::new(VtabLogCursor {
            state: Arc::clone(&self.state),
            cursor_id: id,
            rowid: 0,
        }))
    }

    fn update(&mut self, ctx: &mut dyn VTabHostContext, op: VTabUpdateOperation) -> Result<Option<i64>> {
        let mut content = String::from("{argv:[");
        match &op {
            VTabUpdateOperation::Delete { old_rowid } => {
                let _ = write!(content, "{old_rowid}");
            }
            VTabUpdateOperation::Insert { new_rowid, values } => {
                if let Some(r) = new_rowid {
                    let _ = write!(content, "{r},");
                }
                for v in values {
                    vtablog_quote_value(&mut content, v);
                    content.push(',');
                }
            }
            VTabUpdateOperation::Update { old_rowid, new_rowid, values } => {
                let _ = write!(content, "{old_rowid},{new_rowid},");
                for v in values {
                    vtablog_quote_value(&mut content, v);
                    content.push(',');
                }
            }
        }
        content.push_str("]}");
        self.state.log_ctx(ctx, VTABLOG_XUPDATE, Some(&content))?;
        Ok(None)
    }

    fn begin(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        self.state.log_ctx(ctx, VTABLOG_XBEGIN, None)
    }

    fn sync(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        self.state.log_ctx(ctx, VTABLOG_XSYNC, None)
    }

    fn commit(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        self.state.log_ctx(ctx, VTABLOG_XCOMMIT, None)
    }

    fn rollback(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        self.state.log_ctx(ctx, VTABLOG_XROLLBACK, None)
    }

    fn savepoint(&mut self, ctx: &mut dyn VTabHostContext, idx: usize) -> Result<()> {
        let content = format!("{{N:{idx}}}");
        self.state.log_ctx(ctx, VTABLOG_XSAVEPOINT, Some(&content))
    }

    fn release(&mut self, ctx: &mut dyn VTabHostContext, idx: usize) -> Result<()> {
        let content = format!("{{N:{idx}}}");
        self.state.log_ctx(ctx, VTABLOG_XRELEASE, Some(&content))
    }

    fn rollback_to(&mut self, ctx: &mut dyn VTabHostContext, idx: usize) -> Result<()> {
        let content = format!("{{N:{idx}}}");
        self.state.log_ctx(ctx, VTABLOG_XROLLBACKTO, Some(&content))
    }

    fn has_rename(&self) -> bool {
        true
    }

    fn rename(&mut self, ctx: &mut dyn VTabHostContext, new_name: &str) -> Result<()> {
        let content = format!("{{zNew:\"{new_name}\"}}");
        self.state.log_ctx(ctx, VTABLOG_XRENAME, Some(&content))?;
        *self.state.name.lock().unwrap_or_else(|e| e.into_inner()) = new_name.to_owned();
        Ok(())
    }

    fn destroy(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        self.state.log_ctx(ctx, VTABLOG_XDESTROY, None)
    }

    fn disconnect_ctx(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        // vtablogDisconnect always ignores errors (ext/misc/vtablog.c:471)
        let cmd = self.state.cmd(VTABLOG_XDISCONNECT);
        let tab = self.state.tab_name();
        let _ = vtablog_do_log_ctx(ctx, cmd, &tab, "xDisconnect", None, false);
        Ok(())
    }

    fn integrity(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        schema: &str,
        table: &str,
        is_quick: bool,
    ) -> Result<Option<String>> {
        let content = format!("{{zSchema:\"{schema}\", zTabName:\"{table}\", mFlags={}}}", i32::from(is_quick));
        self.state.log_ctx(ctx, VTABLOG_XINTEGRITY, Some(&content))?;
        Ok(None)
    }
}

impl VirtualCursor for VtabLogCursor {
    fn filter(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        let mut content = format!("{{cursor:{}, idxNum:{idx_num}, idxStr:\"{}\", argv=[", self.cursor_id, idx_str.unwrap_or(""));
        for a in args {
            vtablog_quote_value(&mut content, a);
            content.push(',');
        }
        content.push_str("]}");
        self.rowid = 0;
        self.state.log_ctx(ctx, VTABLOG_XFILTER, Some(&content))
    }

    fn next(&mut self) -> Result<()> {
        self.rowid += 1;
        Ok(())
    }

    fn next_ctx(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        let content = format!("{{cursor={},old_rowid:{},new_rowid:{}}}", self.cursor_id, self.rowid, self.rowid + 1);
        self.rowid += 1;
        self.state.log_ctx(ctx, VTABLOG_XNEXT, Some(&content))
    }

    fn eof(&self) -> bool {
        self.rowid >= self.state.n_row
    }

    fn eof_ctx(&mut self, ctx: &mut dyn VTabHostContext) -> bool {
        let eof = self.rowid >= self.state.n_row;
        let cmd = self.state.cmd(VTABLOG_XEOF);
        if cmd.is_some() {
            let content = format!("{{cursor:{}, eof:{}}}", self.cursor_id, i32::from(eof));
            let tab = self.state.tab_name();
            let _ = vtablog_do_log_ctx(ctx, cmd, &tab, "xEof", Some(&content), false);
        }
        eof
    }

    fn close_ctx(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        let content = format!("{{cursor={}}}", self.cursor_id);
        self.state.log_ctx(ctx, VTABLOG_XCLOSE, Some(&content))
    }

    fn column(&self, col_idx: usize) -> Result<Value> {
        let val = if col_idx < 26 {
            format!("{}{}", (b'a' + col_idx as u8) as char, self.rowid)
        } else {
            format!("{{{col_idx}}}{}", self.rowid)
        };
        Ok(Value::Text(val))
    }

    fn column_ctx(&mut self, ctx: &mut dyn VTabHostContext, col_idx: usize) -> Result<Value> {
        let val = if col_idx < 26 {
            format!("{}{}", (b'a' + col_idx as u8) as char, self.rowid)
        } else {
            format!("{{{col_idx}}}{}", self.rowid)
        };
        let content = format!("{{cursor:{}, i:{col_idx}, val:\"{val}\"}}", self.cursor_id);
        self.state.log_ctx(ctx, VTABLOG_XCOLUMN, Some(&content))?;
        Ok(Value::Text(val))
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.rowid)
    }

    fn rowid_ctx(&mut self, ctx: &mut dyn VTabHostContext) -> Result<i64> {
        let content = format!("{{cursor:{}, rowid:{}}}", self.cursor_id, self.rowid);
        self.state.log_ctx(ctx, VTABLOG_XROWID, Some(&content))?;
        Ok(self.rowid)
    }
}
