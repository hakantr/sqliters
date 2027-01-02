//! Dot-commands: a port of `do_meta_command()` and its helpers from `shell.c.in` (3.54.1).
//! The chain of prefix tests is kept in the order of the C source so that an abbreviated
//! command selects the same command as in the C shell.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)]

use std::io::{BufReader, Write};
use std::process::{Command, Stdio};

use sqliters::{Backup, BackupStepResult, Connection, OpenFlags, SQLITE_VERSION, Value};

use crate::qrf::{
    self, QRF_ALIGN_CENTER, QRF_ALIGN_LEFT, QRF_ALIGN_RIGHT, QRF_ALWAYS, QRF_AUTO, QRF_BLOB_AUTO,
    QRF_BLOB_SQL, QRF_MAX_WIDTH, QRF_NO, QRF_STYLE_BOX, QRF_STYLE_COLUMN, QRF_STYLE_INSERT,
    QRF_STYLE_MARKDOWN, QRF_STYLE_TABLE, QRF_TEXT_CSV, QRF_TEXT_HTML, QRF_TEXT_JSON,
    QRF_TEXT_PLAIN, QRF_TEXT_RELAXED, QRF_TEXT_SQL, QRF_TEXT_TCL, QRF_YES,
};
use crate::{
    A_MODE_INFO, A_MODE_STR, mode_info, CLISTAT_ALL, CLISTAT_IO, CLISTAT_MEM, CLISTAT_ON, CLISTAT_RESET,
    CLISTAT_STMT, CLISTAT_VMSTEP, CLISTAT_XMEM, CLISTAT_XSTMT, CLISTAT_ZIPVFS, DFLT_CHAR_LIMIT,
    DFLT_LINE_LIMIT, DFLT_TITLE_LIMIT, MFLG_CRLF, MFLG_ECHO, MFLG_HDR, MODE_INSERT, MODE_N_USER,
    MODE_SPLIT, MODE_WWW, Redirect, SHFLG_COUNT_CHANGES, SHFLG_DUMP_DATA_ONLY, SHFLG_DUMP_NO_SYS,
    SHFLG_PRESERVE_ROWID, SHFLG_SCHEMA_UNSAFE, ShellState, StdioBuf, boolean_value, c_string,
    integer_value, is_space, process_input, resolve_backslashes, shell_exec, sqlite3_incomplete,
    text_of,
};

pub const QRF_ESC_NAMES: [&str; 4] = ["auto", "off", "ascii", "symbol"];
const QRF_QUOTE_NAMES: [&str; 8] = ["off", "off", "sql", "csv", "html", "tcl", "json", "relaxed"];

/// The `.dbconfig` options in the order of the C table (`shell.c.in:11303-11331`).
const A_DBCONFIG: &[&str] = &[
    "attach_create",
    "attach_write",
    "comments",
    "defensive",
    "dqs_ddl",
    "dqs_dml",
    "enable_fkey",
    "enable_qpsg",
    "enable_trigger",
    "enable_view",
    "fts3_tokenizer",
    "legacy_alter_table",
    "legacy_file_format",
    "load_extension",
    "no_ckpt_on_close",
    "reset_database",
    "reverse_scanorder",
    "stmt_scanstatus",
    "trigger_eqp",
    "trusted_schema",
    #[cfg(feature = "debug")]
    "vdbe_trace",
    "writable_schema",
];
pub const DBCFG_LEN: usize = A_DBCONFIG.len();
pub const DBCFG_DQS_DDL: usize = 4;
/// Values of a freshly opened connection in the C shell (for the options that only exist as
/// shell-side copies here).
pub const DBCFG_DEFAULTS: [i32; DBCFG_LEN] = [
    1,
    1,
    1,
    1,
    1,
    1,
    0,
    0,
    1,
    1,
    0,
    0,
    0,
    1,
    0,
    0,
    0,
    0,
    0,
    0,
    #[cfg(feature = "debug")]
    0,
    0,
];

const A_LIMIT: [&str; 17] = [
    "length",
    "sql_length",
    "column",
    "expr_depth",
    "parser_depth",
    "compound_select",
    "vdbe_op",
    "function_arg",
    "attached",
    "like_pattern_length",
    "variable_number",
    "trigger_depth",
    "worker_threads",
    "schema",
    "trigger_steps",
    "ctes", // (trunk dac1b8d)
    "recursion", // (trunk 0fe0bc3)
];
pub const LIMIT_DEFAULTS: [i32; 17] = [
    1_000_000_000,
    1_000_000_000,
    2000,
    1000,
    2500,
    500,
    250_000_000,
    1000,
    10,
    50000,
    32766,
    1000,
    0,
    10_000_000,
    65000,
    50000,
    1000,
];

/// `optionMatch()`.
fn option_match(z_str: &str, z_opt: &str) -> bool {
    let Some(mut z) = z_str.strip_prefix('-') else {
        return false;
    };
    if let Some(r) = z.strip_prefix('-') {
        z = r;
    }
    z == z_opt
}

/// `pickStr()`: index of `z_arg` in `choices`, or -1 (with the "should be ..." message).
fn pick_str(z_arg: &str, choices: &[&str]) -> Result<usize, String> {
    if let Some(i) = choices.iter().position(|c| *c == z_arg) {
        return Ok(i);
    }
    let n = choices.len();
    let mut msg = String::from("should be");
    for (i, c) in choices.iter().enumerate() {
        if i == n - 1 {
            msg.push_str(", or");
        } else if i > 0 {
            msg.push(',');
        }
        msg.push(' ');
        msg.push_str(c);
    }
    Err(msg)
}

/// `parseDotCmdArgs()`.
fn parse_dot_cmd_args(z_line: &[u8], p: &mut ShellState) {
    p.dot.z_orig = String::from_utf8_lossy(z_line).into_owned();
    let mut z = z_line.to_vec();
    let mut sz = z.len();
    while sz > 0 && is_space(z[sz - 1]) {
        sz -= 1;
    }
    if sz > 0 && z[sz - 1] == b';' {
        sz -= 1;
        while sz > 0 && is_space(z[sz - 1]) {
            sz -= 1;
        }
    }
    z.truncate(sz);
    p.dot.az_arg.clear();
    p.dot.ai_ofst.clear();
    p.dot.ab_quot.clear();
    let at = |z: &[u8], i: usize| z.get(i).copied().unwrap_or(0);
    let mut h = 1usize;
    while at(&z, h) != 0 {
        while is_space(at(&z, h)) {
            h += 1;
        }
        if at(&z, h) == 0 {
            break;
        }
        if at(&z, h) == b'\'' || at(&z, h) == b'"' {
            let delim = z[h];
            h += 1;
            let start = h;
            while at(&z, h) != 0 && z[h] != delim {
                if z[h] == b'\\' && delim == b'"' && at(&z, h + 1) != 0 {
                    h += 1;
                }
                h += 1;
            }
            let end = h;
            if at(&z, h) == delim {
                h += 1;
            }
            let raw = &z[start..end];
            let arg = if delim == b'"' {
                resolve_backslashes(raw)
            } else {
                raw.to_vec()
            };
            p.dot.ab_quot.push(true);
            p.dot
                .az_arg
                .push(String::from_utf8_lossy(&arg).into_owned());
            p.dot.ai_ofst.push(start);
        } else {
            let start = h;
            while at(&z, h) != 0 && !is_space(z[h]) {
                h += 1;
            }
            p.dot.ab_quot.push(false);
            p.dot
                .az_arg
                .push(String::from_utf8_lossy(&z[start..h]).into_owned());
            p.dot.ai_ofst.push(start);
            if at(&z, h) != 0 {
                h += 1;
            }
        }
    }
    p.dot.n_arg = p.dot.az_arg.len();
}

/// `strncmp(a, b, n)==0`.
fn pfx(arg0: &str, name: &str) -> bool {
    name.as_bytes().starts_with(arg0.as_bytes())
}

fn like(pat: &str, s: &str) -> bool {
    sqliters::vdbe::sqlite_like_match(pat, s, None)
}

fn like_esc(pat: &str, s: &str, esc: char) -> bool {
    sqliters::vdbe::sqlite_like_match(pat, s, Some(esc))
}

fn sql_q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn sql_w(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// `quoteChar()`: true when the identifier needs double quotes.
fn quote_char(name: &str) -> bool {
    let b = name.as_bytes();
    if b.is_empty() || (!b[0].is_ascii_alphabetic() && b[0] != b'_') {
        return true;
    }
    if b.iter().any(|c| !c.is_ascii_alphanumeric() && *c != b'_') {
        return true;
    }
    crate::util::keyword_check(name)
}

fn append_text(out: &mut String, s: &str, quote: bool) {
    if quote {
        out.push_str(&sql_w(s));
    } else {
        out.push_str(s);
    }
}

/// Rows of a query as text (`sqlite3_column_text`), `None` for NULL.
fn query_text(db: &Connection, sql: &str) -> sqliters::Result<Vec<Vec<Option<String>>>> {
    let r = db.query(sql, &[])?;
    Ok(r.rows
        .iter()
        .map(|row| {
            row.values()
                .iter()
                .map(|v| {
                    if matches!(v, Value::Null) {
                        None
                    } else {
                        Some(text_of(v))
                    }
                })
                .collect()
        })
        .collect())
}

/// `db_int()`.
fn db_int(db: &Connection, sql: &str) -> i64 {
    match db.query_row(sql, &[]) {
        Ok(Some(row)) => match row.get(0) {
            Some(Value::Integer(i)) => *i,
            Some(Value::Real(r)) => *r as i64,
            Some(v @ Value::Text(_)) => i64::from(qrf::value_int(v)),
            _ => 0,
        },
        _ => 0,
    }
}

/// `appendCompletion()`.
pub(crate) fn append_completion(out: &mut String, z_base: &str, e_flags: i32) {
    let r = sqlite3_incomplete(z_base.as_bytes());
    let cc = ((r >> 16) & 0xff) as u8;
    let n_paren = (r >> 32) as i32;
    let e_semi = (r >> 8) & 0xff;
    let e_stat = r & 0xff;
    let b_semi = e_flags & 0x01 != 0;
    if cc == 0 {
    } else if cc == b'-' {
        if e_flags & 0x04 == 0 {
            out.push('\n');
        }
    } else if cc == b'/' {
        out.push_str("*/");
    } else {
        out.push(cc as char);
    }
    if n_paren > 0 {
        for _ in 0..n_paren {
            out.push(')');
        }
    }
    if e_stat == 0 || e_stat == 16 {
    } else if e_semi == 1 {
        if b_semi {
            out.push(';');
        }
    } else if e_semi == 2 {
        out.push_str(if b_semi { "END;" } else { "END" });
    } else if e_semi == 3 {
        out.push_str(if b_semi { ";END;" } else { ";END" });
    }
}

/// `firstStatementLen()` (shell.c.in:1280): the length of the prefix of `z` that is its first
/// complete SQL statement, with its ";"; and whether that prefix is complete.
fn first_statement_len(z: &str) -> (usize, bool) {
    let b = z.as_bytes();
    let mut from = 0usize;
    while let Some(off) = b[from..].iter().position(|&c| c == b';') {
        let semi = from + off;
        if crate::sqlite3_complete(&b[..=semi]) {
            return (semi + 1, true);
        }
        from = semi + 1;
    }
    (z.len(), false)
}

/// `noDotAtLineStart()` (shell.c.in:1344, trunk 9598b32 / 5606ba5): insert a single space at
/// the start of every line (including the first line) of `out` that would otherwise begin with
/// `.`, unless `unsafe_ok` (`SHFLG_SchemaUnsafe`) is set.
fn no_dot_at_line_start(out: &mut String, unsafe_ok: bool) {
    if unsafe_ok || (!out.starts_with('.') && !out.contains("\n.")) {
        return;
    }
    let mut res = String::with_capacity(out.len() + 4);
    if out.starts_with('.') {
        res.push(' ');
    }
    let mut rest = out.as_str();
    while let Some(pos) = rest.find("\n.") {
        res.push_str(&rest[..=pos]);
        res.push(' ');
        rest = &rest[pos + 1..];
    }
    res.push_str(rest);
    *out = res;
}

/// `truncateToOneStatement()` (shell.c.in:1351, trunk 9598b32): keep at most one SQL statement
/// of `out`; a ";" that ended the statement is dropped unless `b_semi`, and no line starts with `.`.
fn truncate_to_one_statement(out: &mut String, b_semi: bool, unsafe_ok: bool) {
    let (mut n, complete) = first_statement_len(out);
    if complete && !b_semi {
        n -= 1;
    }
    if n < out.len() {
        out.truncate(n);
    }
    no_dot_at_line_start(out, unsafe_ok);
}

/// `shell_complete_sql(SQL, FLAGS)`.
fn shell_complete_sql(sql: &str, flags: i32, unsafe_ok: bool) -> String {
    let mut out = String::new();
    if flags & 0x08 != 0 {
        out.push_str(sql);
        truncate_to_one_statement(&mut out, flags & 0x01 != 0, unsafe_ok);
        if flags & 0x02 != 0 {
            let z = std::mem::take(&mut out);
            append_completion(&mut out, &z, flags & 0x05);
        } else {
            let z = out.clone();
            append_completion(&mut out, &z, flags & 0x05);
        }
        return out;
    }
    if flags & 0x02 == 0 {
        out.push_str(sql);
    }
    append_completion(&mut out, sql, flags & 0x05);
    out
}

/// The helper SQL functions open_db() registers that need no access to the connection while
/// they run: shell_complete_sql(SQL[,FLAGS]), shell_format_schema(SQL,FLAGS) and
/// shell_temp_filename(SUFFIX).
pub(crate) fn register_schema_helpers(
    db: &Connection,
    out: std::sync::Arc<std::sync::Mutex<crate::OutSink>>,
    schema_unsafe: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> sqliters::Result<()> {
    use sqliters::{FunctionFlags, RuntimeValue};
    let text_arg = |v: &Value| match v {
        Value::Null => None,
        v => Some(v.to_text_lossy()),
    };
    // shell_add_schema(S,X,N): shellFakeSchema() of a view runs PRAGMA table_info on this
    // connection, which a function can do only where the connection is lent to it.
    let su_add = std::sync::Arc::clone(&schema_unsafe);
    db.register_scoped_scalar_function("shell_add_schema", 3, FunctionFlags::NONE, move |args, mut sql| {
        let z_in = text_arg(&args[0].value);
        let z_schema = text_arg(&args[1].value);
        let z_name = text_arg(&args[2].value);
        let unsafe_ok = su_add.load(std::sync::atomic::Ordering::Relaxed);
        let mut run = |q: &str| match sql.as_mut() {
            Some(s) => scoped_query_text(Some(&mut **s), q),
            None => Vec::new(),
        };
        Ok(match add_schema_name(&mut run, z_in.as_deref(), z_schema.as_deref(), z_name.as_deref(), unsafe_ok) {
            Some(r) => RuntimeValue::plain(Value::Text(r)),
            // (sqlite3_result_value(pCtx, apVal[0]))
            None => RuntimeValue::plain(args[0].value.clone()),
        })
    })?;
    // shell_module_schema(X): the fake schema of an eponymous virtual table (the .log is
    // suspended meanwhile).
    db.register_scoped_scalar_function("shell_module_schema", 1, FunctionFlags::NONE, move |args, mut sql| {
        let Some(z_name) = text_arg(&args[0].value) else { return Ok(RuntimeValue::null()) };
        let _quiet = sqliters::types::log::suppress();
        let mut run = |q: &str| match sql.as_mut() {
            Some(s) => scoped_query_text(Some(&mut **s), q),
            None => Vec::new(),
        };
        Ok(match fake_schema_with(&mut run, None, &z_name) {
            Some(f) => RuntimeValue::plain(Value::Text(format!("/* {f} */"))),
            None => RuntimeValue::null(),
        })
    })?;
    register_shell_putsnl(db, out)?;
    for n_arg in [1, 2] {
        let su_comp = std::sync::Arc::clone(&schema_unsafe);
        db.create_scalar_function("shell_complete_sql", n_arg, FunctionFlags::NONE, move |args| {
            let flags = if args.len() == 2 { (0xf & args[1].value.to_integer_lossy()) as i32 } else { 0 };
            let unsafe_ok = su_comp.load(std::sync::atomic::Ordering::Relaxed);
            Ok(match &args[0].value {
                Value::Null => RuntimeValue::null(),
                v => RuntimeValue::plain(Value::Text(shell_complete_sql(&v.to_text_lossy(), flags, unsafe_ok))),
            })
        })?;
    }
    let su_fmt = std::sync::Arc::clone(&schema_unsafe);
    db.create_scalar_function("shell_format_schema", 2, FunctionFlags::NONE, move |args| {
        let flags = args[1].value.to_integer_lossy() as i32;
        if flags & 0x01 == 0 {
            // sqlite3_result_value(pCtx, apVal[0])
            return Ok(RuntimeValue::plain(args[0].value.clone()));
        }
        let z_sql = match &args[0].value {
            Value::Null => String::new(),
            v => v.to_text_lossy(),
        };
        let unsafe_ok = su_fmt.load(std::sync::atomic::Ordering::Relaxed);
        Ok(RuntimeValue::plain(Value::Text(if z_sql.is_empty() {
            String::new()
        } else {
            shell_format_schema(&z_sql, flags, unsafe_ok)
        })))
    })?;
    db.create_scalar_function("shell_temp_filename", 1, FunctionFlags::NONE, |args| {
        // newTempFile(): HOME/temp-<31 random [0-9a-z]>.SUFFIX
        let suffix = match &args[0].value {
            Value::Null => String::new(),
            v => v.to_text_lossy(),
        };
        const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
        let mut z_rand = String::with_capacity(31);
        let mut r = 0u64;
        for i in 0..31 {
            if i % 12 == 0 {
                let mut b = [0u8; 8];
                sqliters::types::prng::randomness(&mut b);
                r = u64::from_ne_bytes(b);
            }
            z_rand.push(char::from(DIGITS[(r % 36) as usize]));
            r /= 36;
        }
        let home = crate::find_home_dir().unwrap_or_default();
        Ok(RuntimeValue::plain(Value::Text(format!("{home}/temp-{z_rand}.{suffix}"))))
    })?;
    Ok(())
}

/// The rows of `sql` as text, run through a function's loan of the connection (none: no rows).
fn scoped_query_text(sql: Option<&mut dyn sqliters::core::ScopedScalarSql>, q: &str) -> Vec<Vec<Option<String>>> {
    let Some(sql) = sql else { return Vec::new() };
    let Ok(r) = sql.query_one(q) else { return Vec::new() };
    r.rows
        .into_iter()
        .map(|row| {
            row.into_values()
                .into_iter()
                .map(|v| match v {
                    Value::Null => None,
                    v => Some(text_of(&v)),
                })
                .collect()
        })
        .collect()
}

/// `shellFakeSchema()`.
fn shell_fake_schema(db: &Connection, z_schema: Option<&str>, z_name: &str) -> Option<String> {
    fake_schema_with(&mut |q| query_text(db, q).unwrap_or_default(), z_schema, z_name)
}

/// `shellFakeSchema()` over a query runner.
fn fake_schema_with(
    run: &mut dyn FnMut(&str) -> Vec<Vec<Option<String>>>,
    z_schema: Option<&str>,
    z_name: &str,
) -> Option<String> {
    let sql = format!(
        "PRAGMA {}.table_info={};",
        sql_w(z_schema.unwrap_or("main")),
        sql_q(z_name)
    );
    let rows = run(&sql);
    let mut s = String::new();
    if let Some(sc) = z_schema {
        let q = quote_char(sc) && !sc.eq_ignore_ascii_case("temp");
        append_text(&mut s, sc, q);
        s.push('.');
    }
    append_text(&mut s, z_name, quote_char(z_name));
    let mut div = "(";
    let mut n_row = 0;
    for r in &rows {
        let col = r.get(1).cloned().flatten().unwrap_or_default();
        n_row += 1;
        s.push_str(div);
        div = ",";
        append_text(&mut s, &col, quote_char(&col));
    }
    s.push(')');
    if n_row == 0 {
        return None;
    }
    while let Some(pos) = s.find("*/") {
        s.replace_range(pos + 1..pos + 2, "*");
    }
    Some(s)
}

/// `shell_add_schema(S,X,N)`.
fn shell_add_schema(
    db: &Connection,
    z_in: &str,
    z_schema: Option<&str>,
    z_name: Option<&str>,
    unsafe_ok: bool,
) -> String {
    add_schema_name(
        &mut |q| query_text(db, q).unwrap_or_default(),
        Some(z_in),
        z_schema,
        z_name,
        unsafe_ok,
    )
    .unwrap_or_else(|| z_in.to_owned())
}

/// `shellAddSchemaName()` over a query runner: `None` where the function returns its
/// argument unchanged.
fn add_schema_name(
    run: &mut dyn FnMut(&str) -> Vec<Vec<Option<String>>>,
    z_in: Option<&str>,
    z_schema: Option<&str>,
    z_name: Option<&str>,
    unsafe_ok: bool,
) -> Option<String> {
    let z_in = z_in?;
    const PREFIX: [&str; 6] = [
        "TABLE",
        "INDEX",
        "UNIQUE INDEX",
        "VIEW",
        "TRIGGER",
        "VIRTUAL TABLE",
    ];
    if let Some(rest) = z_in.strip_prefix("CREATE ") {
        for pre in PREFIX {
            let n = pre.len();
            if rest.starts_with(pre) && rest.as_bytes().get(n) == Some(&b' ') {
                let mut out = String::new();
                if let Some(sc) = z_schema {
                    let head = &z_in[..n + 7];
                    let tail = &z_in[n + 8..];
                    if quote_char(sc) && !sc.eq_ignore_ascii_case("temp") {
                        out.push_str(&format!("{head} {}.{tail}", sql_w(sc)));
                    } else {
                        out.push_str(&format!("{head} {sc}.{tail}"));
                    }
                } else {
                    out.push_str(z_in);
                }
                truncate_to_one_statement(&mut out, true, unsafe_ok);
                let base = out.clone();
                append_completion(&mut out, &base, 1);
                if let Some(name) = z_name
                    && pre.starts_with('V')
                    && let Some(fake) = fake_schema_with(run, z_schema, name)
                {
                    out.push_str(&format!("\n/* {fake} */"));
                }
                return Some(out);
            }
        }
    }
    // shell.c.in:2214 (trunk 49c31d4, 9598b32): text that matches none of the prefixes above,
    // such as lower-case "create trigger" from a corrupt schema, is still cut down to a single
    // statement so that it cannot carry a dot-command.
    let mut out = z_in.to_owned();
    truncate_to_one_statement(&mut out, true, unsafe_ok);
    let base = out.clone();
    append_completion(&mut out, &base, 1);
    Some(out)
}

/// `wsToEol()`.
fn ws_to_eol(z: &[u8]) -> bool {
    let mut i = 0usize;
    while i < z.len() {
        if z[i] == b'\n' {
            return true;
        }
        if is_space(z[i]) {
            i += 1;
            continue;
        }
        return z[i] == b'-' && z.get(i + 1) == Some(&b'-');
    }
    true
}

/// `quoteOrCommentLen(z)` (`shell.c.in:3427`, trunk `9b57a0f`): byte length of a leading
/// quoted string/identifier or SQL comment (`--` excluding trailing `\n`, or `/*...*/`), or 0.
fn quote_or_comment_len(z: &[u8]) -> usize {
    if z.is_empty() {
        return 0;
    }
    let c0 = z[0];
    if c0 == b'-' && z.get(1) == Some(&b'-') {
        let mut i = 2;
        while i < z.len() && z[i] != b'\n' {
            i += 1;
        }
        return i;
    }
    if c0 == b'/' && z.get(1) == Some(&b'*') {
        let mut i = 2;
        while i + 1 < z.len() {
            if z[i] == b'*' && z[i + 1] == b'/' {
                return i + 2;
            }
            i += 1;
        }
        return z.len();
    }
    let c_end = if c0 == b'[' {
        b']'
    } else if matches!(c0, b'"' | b'\'' | b'`') {
        c0
    } else {
        return 0;
    };
    let mut i = 1;
    while i < z.len() && z[i] != c_end {
        i += 1;
    }
    if i < z.len() { i + 1 } else { i }
}

/// `shell_format_schema(SQL,FLAGS)`.
pub(crate) fn shell_format_schema(z_sql: &str, flags: i32, unsafe_ok: bool) -> String {
    if flags & 0x01 == 0 {
        return z_sql.to_owned();
    }
    if z_sql.is_empty() {
        return String::new();
    }
    if like("CREATE VIEW%", z_sql) || like("CREATE TRIG%", z_sql) {
        return z_sql.to_owned();
    }
    let is_index = like("CREATE INDEX%", z_sql) || like("CREATE UNIQUE INDEX%", z_sql);
    let src = z_sql.as_bytes();
    let mut z: Vec<u8> = Vec::with_capacity(src.len());
    let mut n_keep = 0usize;
    let mut i = 0usize;
    while i < src.len() && is_space(src[i]) {
        i += 1;
    }
    while i < src.len() {
        let c = src[i];
        // shell.c.in:3510 (trunk 9b57a0f): preserve quoted text and comments verbatim, keeping
        // the newline after a `--` comment so the next line is not absorbed into it.
        let n = quote_or_comment_len(&src[i..]);
        if n > 0 {
            z.extend_from_slice(&src[i..i + n]);
            i += n;
            if c == b'-' {
                while z.last().is_some_and(|&l| is_space(l)) {
                    z.pop();
                }
                if src.get(i) == Some(&b'\n') {
                    z.push(b'\n');
                    n_keep = z.len();
                    i += 1;
                }
            }
            continue;
        }
        if is_space(c) {
            if let Some(last) = z.last_mut()
                && *last == b'\r'
            {
                *last = b'\n';
            }
            if z.last().is_none_or(|&l| is_space(l) || l == b'(') {
                i += 1;
                continue;
            }
        } else if (c == b'(' || c == b')')
            && z.len() > n_keep
            && z.last().is_some_and(|&l| is_space(l))
        {
            z.pop();
        }
        z.push(c);
        i += 1;
    }
    while z.len() > n_keep && z.last().is_some_and(|&l| is_space(l)) {
        z.pop();
    }
    let mut out: Vec<u8> = Vec::new();
    if z.len() >= 79 {
        let zz = z.clone();
        let at = |i: usize| zz.get(i).copied().unwrap_or(0);
        let mut j = 0usize;
        let mut buf: Vec<u8> = vec![0; zz.len() + 1];
        let mut n_paren = 0i32;
        let mut n_line = 0;
        let mut is_where = false;
        let mut i = 0usize;
        while i < zz.len() {
            let n = quote_or_comment_len(&zz[i..]);
            if n > 0 {
                buf[j..j + n].copy_from_slice(&zz[i..i + n]);
                j += n;
                i += n;
                continue;
            }
            let c = zz[i];
            if c == b'(' {
                n_paren += 1;
            } else if c == b')' {
                n_paren -= 1;
                if n_line > 0 && n_paren == 0 && j > 0 && !is_where {
                    out.extend_from_slice(&buf[..j]);
                    out.push(b'\n');
                    j = 0;
                }
            } else if (c == b'w' || c == b'W')
                && n_paren == 0
                && is_index
                && zz[i..].len() >= 5
                && zz[i..i + 5].eq_ignore_ascii_case(b"WHERE")
                && !at(i + 5).is_ascii_alphanumeric()
                && at(i + 5) != b'_'
            {
                is_where = true;
            } else if is_where
                && (c == b'A' || c == b'a')
                && n_paren == 0
                && zz[i..].len() >= 3
                && zz[i..i + 3].eq_ignore_ascii_case(b"AND")
                && !at(i + 3).is_ascii_alphanumeric()
                && at(i + 3) != b'_'
            {
                out.extend_from_slice(&buf[..j]);
                out.extend_from_slice(b"\n    ");
                j = 0;
            }
            buf[j] = c;
            j += 1;
            if n_paren == 1
                && (c == b'(' || c == b'\n' || (c == b',' && !ws_to_eol(&zz[i + 1..])))
                && !is_where
            {
                if c == b'\n' {
                    j -= 1;
                }
                out.extend_from_slice(&buf[..j]);
                while is_space(at(i + 1)) {
                    i += 1;
                }
                if c == b'\n' && at(i + 1) == b')' {
                    out.push(b'\n');
                } else {
                    out.extend_from_slice(b"\n  ");
                }
                j = 0;
                n_line += 1;
            }
            i += 1;
        }
        out.extend_from_slice(&buf[..j]);
    } else {
        out = z;
    }
    let mut res = String::from_utf8_lossy(&out).into_owned();
    // shell.c.in:3512 (trunk 9598b32): collapsing whitespace might have undone noDotAtLineStart().
    no_dot_at_line_start(&mut res, unsafe_ok);
    res
}

/// `printSchemaLine()`.
fn print_schema_line(p: &mut ShellState, z: &str, tail: &str) {
    if sqliters::vdbe::sqlite_glob_match("CREATE TABLE ['\"]*", z) {
        p.outs(&format!("CREATE TABLE IF NOT EXISTS {}{tail}", &z[13..]));
    } else {
        p.outs(&format!("{z}{tail}"));
    }
}

/// `PRAGMA database_list` as (schema, file).
fn database_list(db: &Connection) -> sqliters::Result<Vec<(String, String)>> {
    let rows = query_text(db, "PRAGMA database_list")?;
    Ok(rows
        .into_iter()
        .filter_map(|r| {
            let name = r.get(1).cloned().flatten()?;
            let file = r.get(2).cloned().flatten()?;
            Some((name, file))
        })
        .collect())
}

/// Runs `sql` the way `shell_exec(p, zSql, 0)` does for an internal query (errors ignored).
fn exec_quiet(p: &mut ShellState, sql: &str) -> bool {
    shell_exec(p, sql).is_ok()
}

/// `shellPutsFunc` (`shell.c.in:2783`): `shell_putsnl(X)` writes X and a newline to `p->out`, then returns X.
pub(crate) fn register_shell_putsnl(
    db: &Connection,
    out: std::sync::Arc<std::sync::Mutex<crate::OutSink>>,
) -> sqliters::Result<()> {
    db.create_scalar_function("shell_putsnl", 1, sqliters::FunctionFlags::NONE, move |args| {
        let mut line = match &args[0].value {
            // (cli_printf "%s" of NULL on Linux)
            Value::Null => b"(null)".to_vec(),
            v => sqliters::core::qrf::value_text(v),
        };
        line.push(b'\n');
        out.lock().unwrap_or_else(std::sync::PoisonError::into_inner).write(&line);
        Ok(sqliters::RuntimeValue::plain(args[0].value.clone()))
    })
}

/// `showHelp()` writing to `p->out` (`arUsage(p->out)`).
pub(crate) fn show_help_out(p: &mut ShellState, z_pattern: &str) {
    let _ = show_help(p, Some(z_pattern));
}

/// `showHelp()` writing to `stderr` (`arUsage(stderr)`).
pub(crate) fn show_help_to_stderr(z_pattern: &str) {
    use crate::help::AZ_HELP;
    let prefix = format!(".{z_pattern} ");
    let mut i = 0usize;
    while i < AZ_HELP.len() {
        if AZ_HELP[i].starts_with(&prefix) {
            ceprintln!("{}", AZ_HELP[i]);
            i += 1;
            while i < AZ_HELP.len() && AZ_HELP[i].starts_with(' ') {
                ceprintln!("{}", AZ_HELP[i]);
                i += 1;
            }
            break;
        }
        i += 1;
    }
}

/// `showHelp()`.
fn show_help(p: &mut ShellState, z_pattern: Option<&str>) -> usize {
    use crate::help::{A_USAGE, AZ_HELP};
    let glob = sqliters::vdbe::sqlite_glob_match;
    let mut n = 0usize;
    let pat: String = match z_pattern {
        None => "[a-z]".to_owned(),
        Some("-a" | "-all" | "--all" | "*") => ".".to_owned(),
        Some("0") => {
            let mut show = false;
            for h in AZ_HELP {
                if h.starts_with('.') {
                    show = false;
                } else if let Some(rest) = h.strip_prefix(',') {
                    show = true;
                    p.outs(&format!(".{rest}\n"));
                    n += 1;
                } else if show {
                    p.outs(&format!("{h}\n"));
                }
            }
            return n;
        }
        Some(x) => x.to_owned(),
    };
    // Seek documented commands for which zPattern is an exact prefix: first the whole command
    // word (".PATTERN *"), then any prefix (shell.c.in showHelp, trunk 51bbafa).
    let bare = pat.strip_prefix('.').unwrap_or(&pat);
    let mut z_pat = format!(".{bare} *");
    let mut z_hit: Option<&str> = None;
    let mut j = 0usize;
    let mut k = 0;
    loop {
        for (i, h) in AZ_HELP.iter().enumerate() {
            if glob(&z_pat, h) {
                if let Some(hit) = z_hit {
                    p.outs(&format!("{hit}\n"));
                }
                z_hit = Some(h);
                j = i + 1;
                n += 1;
                if k == 0 {
                    z_pat = format!(".{bare}*");
                    break;
                }
            }
        }
        k += 1;
        if !(n == 0 && k < 2) {
            break;
        }
        z_pat = format!(".{bare}*");
    }
    if n > 0 {
        let hit = z_hit.unwrap_or("");
        if n == 1 {
            if let Some((_, usage)) = A_USAGE.iter().find(|(cmd, _)| glob(&z_pat, cmd)) {
                p.outs(usage);
            } else {
                p.outs(&format!("{hit}\n"));
                while j < AZ_HELP.len() - 1 && AZ_HELP[j].starts_with(' ') {
                    p.outs(&format!("{}\n", AZ_HELP[j]));
                    j += 1;
                }
            }
        } else {
            p.outs(&format!("{hit}\n"));
        }
        return n;
    }
    let z_pat = format!("%{pat}%");
    let mut i = 0usize;
    while i < AZ_HELP.len() {
        if AZ_HELP[i].starts_with(',') {
            while i < AZ_HELP.len() - 1 && AZ_HELP[i + 1].starts_with(' ') {
                i += 1;
            }
            i += 1;
            continue;
        }
        if AZ_HELP[i].starts_with('.') {
            j = i;
        }
        if like(&z_pat, AZ_HELP[i]) {
            p.outs(&format!("{}\n", AZ_HELP[j]));
            while j < AZ_HELP.len() - 1 && AZ_HELP[j + 1].starts_with(' ') {
                j += 1;
                p.outs(&format!("{}\n", AZ_HELP[j]));
            }
            i = j;
            n += 1;
        }
        i += 1;
    }
    n
}

/// `.sha3sum ?OPTIONS? ?LIKE-PATTERN?`: a SHA3 hash of the database content, per table with a
/// pattern. shell.c.in runs sha3_query() over the queries it builds; that function runs SQL
/// from inside a statement, which the core cannot, so the queries are hashed here as
/// sha3QueryFunc() hashes them and the result rows are produced by an equivalent SELECT
/// (shell_exec() without an error message, as in C).
fn dot_cmd_sha3sum(p: &mut ShellState, az: &[String]) -> i32 {
    let like_noesc = |pat: &str, s: &str| sqliters::vdbe::sqlite_like_match(pat, s, None);
    let mut z_like: Option<String> = None;
    let mut b_schema = false;
    let mut b_separate = false;
    let mut i_size = 224;
    let mut b_debug = false;
    for arg in az.iter().skip(1) {
        if let Some(z) = arg.strip_prefix('-') {
            let z = z.strip_prefix('-').unwrap_or(z);
            if z == "schema" {
                b_schema = true;
            } else if matches!(z, "sha3-224" | "sha3-256" | "sha3-384" | "sha3-512") {
                i_size = z[5..].parse().unwrap_or(256);
            } else if z == "debug" {
                b_debug = true;
            } else {
                ceprintln!("Unknown option \"{arg}\" on \"{}\"", az[0]);
                let a0 = az[0].clone();
                show_help(p, Some(&a0));
                return 1;
            }
        } else if z_like.is_some() {
            ceprint!("Usage: .sha3sum ?OPTIONS? ?LIKE-PATTERN?\n");
            return 1;
        } else {
            z_like = Some(arg.clone());
            b_separate = true;
            if sqliters::vdbe::sqlite_like_match("sqlite\\_%", arg, Some('\\')) {
                b_schema = true;
            }
        }
    }
    let z_sql = if b_schema {
        "SELECT lower(name) as tname FROM sqlite_schema WHERE type='table' AND coalesce(rootpage,0)>1 UNION ALL SELECT 'sqlite_schema' ORDER BY 1 collate nocase"
    } else {
        "SELECT lower(name) as tname FROM sqlite_schema WHERE type='table' AND coalesce(rootpage,0)>1 AND name NOT LIKE 'sqlite__%' ESCAPE '_' ORDER BY 1 collate nocase"
    };
    // (appendText(&sSql, zText, '\''): a quoted SQL literal)
    let quote = |t: &str, q: char| format!("{q}{}{q}", t.replace(q, &format!("{q}{q}")));
    let tables: Vec<String> = query_text(p.db(), z_sql)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|r| r.into_iter().next().flatten())
        .collect();
    let mut s_sql = String::from("WITH [sha3sum$query](a,b) AS(");
    let mut z_sep = "VALUES(";
    let mut rows: Vec<(String, String)> = Vec::new();
    // (sQuery is reset by length only: a table that adds nothing reuses the previous text)
    let mut s_query = String::new();
    for z_tab in tables {
        if z_like.as_deref().is_some_and(|pat| !like_noesc(pat, &z_tab)) {
            continue;
        }
        if !z_tab.starts_with("sqlite_") {
            s_query = format!("SELECT * FROM {} NOT INDEXED;", quote(&z_tab, '"'));
        } else if z_tab == "sqlite_schema" {
            s_query = "SELECT type,name,tbl_name,sql FROM sqlite_schema ORDER BY name;".to_owned();
        } else if z_tab == "sqlite_sequence" {
            s_query = "SELECT name,seq FROM sqlite_sequence ORDER BY name;".to_owned();
        } else if z_tab == "sqlite_stat1" {
            s_query = "SELECT tbl,idx,stat FROM sqlite_stat1 ORDER BY tbl,idx;".to_owned();
        } else if z_tab == "sqlite_stat4" {
            s_query = format!("SELECT * FROM {z_tab} ORDER BY tbl, idx, rowid;\n");
        }
        s_sql.push_str(z_sep);
        s_sql.push_str(&quote(&s_query, '\''));
        s_sql.push(',');
        s_sql.push_str(&quote(&z_tab, '\''));
        z_sep = "),(";
        rows.push((s_query.clone(), z_tab));
    }
    // No tables matched: an empty VALUES clause is a syntax error, so compute the hash of
    // empty content directly, or show nothing at all if each matching table would have been
    // hashed separately.
    let z_sql: Option<String> = if rows.is_empty() {
        if b_separate {
            None
        } else {
            Some(format!("SELECT lower(hex(sha3('',{i_size}))) AS hash"))
        }
    } else if b_separate {
        Some(format!("{s_sql})) SELECT lower(hex(sha3_query(a,{i_size}))) AS hash, b AS label   FROM [sha3sum$query]"))
    } else {
        Some(format!("{s_sql})) SELECT lower(hex(sha3_query(group_concat(a,''),{i_size}))) AS hash   FROM [sha3sum$query]"))
    };
    if z_sql.is_none() {
        // Nothing to hash
    } else if b_debug {
        p.outs(&format!("{}\n", z_sql.as_deref().unwrap_or("")));
    } else if rows.is_empty() {
        let _ = crate::shell_exec(p, z_sql.as_deref().unwrap_or(""));
    } else {
        let hex = |d: Vec<u8>| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let mut selects: Vec<String> = Vec::new();
        if b_separate {
            for (a, b) in &rows {
                // (a failing sha3_query() ends the statement after the rows before it)
                let Ok(d) = sqliters::core::misc_ext::sha::sha3_query_digest(p.db(), a, i_size) else { break };
                selects.push(format!("SELECT {} AS hash, {} AS label", quote(&hex(d), '\''), quote(b, '\'')));
            }
        } else {
            let all: String = rows.iter().map(|(a, _)| a.as_str()).collect();
            if let Ok(d) = sqliters::core::misc_ext::sha::sha3_query_digest(p.db(), &all, i_size) {
                selects.push(format!("SELECT {} AS hash", quote(&hex(d), '\'')));
            }
        }
        if !selects.is_empty() {
            let _ = crate::shell_exec(p, &selects.join(" UNION ALL "));
        }
    }
    // the reversible to-blob-to-text check
    let z_rev = format!(
        "SELECT lower(name) as tname FROM sqlite_schema\nWHERE type='table' AND coalesce(rootpage,0)>1\nAND name NOT LIKE 'sqlite__%' ESCAPE '_'{}\nORDER BY 1 collate nocase",
        if z_like.is_some() { " AND name LIKE $tspec" } else { "" }
    );
    let z_rev = format!(
        concat!(
            "with tabcols as materialized(\n",
            "select tname, cname\n",
            "from (",
            " select printf('\"%w\"',ss.tname) as tname,",
            " printf('\"%w\"',ti.name) as cname\n",
            " from ({}) ss\n inner join pragma_table_info(tname) ti))\n",
            "select 'SELECT total(bad_text_count) AS bad_text_count\n",
            "FROM ('||group_concat(query, ' UNION ALL ')||')' as btc_query\n",
            " from (select 'SELECT COUNT(*) AS bad_text_count\n",
            "FROM '||tname||' WHERE '\n",
            "||group_concat('CAST(CAST('||cname||' AS BLOB) AS TEXT)<>'||cname\n",
            "|| ' AND typeof('||cname||')=''text'' ',\n",
            "' OR ') as query, tname from tabcols group by tname)\n",
            "having count(*)>0"
        ),
        z_rev
    );
    if b_debug {
        p.outs(&format!("{z_rev}\n"));
    }
    let mut rc = 0;
    match p.db().prepare(&z_rev) {
        Err(_) => rc = 1,
        Ok(mut stmt) => {
            if let Some(pat) = &z_like {
                let _ = stmt.bind(1, Value::Text(pat.clone()));
            }
            if let Ok(sqliters::StepResult::Row(row)) = stmt.step() {
                let z_gen = match row.into_values().into_iter().next() {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(text_of(&v)),
                };
                drop(stmt);
                let check = z_gen.as_deref().map(|q| p.db().prepare(q));
                if b_debug {
                    p.outs(&format!("{}\n", z_gen.as_deref().unwrap_or("(null)")));
                }
                match check {
                    // (sqlite3_prepare_v2() of a NULL query: SQLITE_MISUSE)
                    None | Some(Err(_)) => rc = 1,
                    Some(Ok(mut check)) => {
                        if let Ok(sqliters::StepResult::Row(r)) = check.step() {
                            let n = r.into_values().into_iter().next().map_or(0.0, |v| v.to_real_lossy());
                            if n > 0.0 {
                                let sz = (n + 0.5) as i32;
                                ceprintln!(
                                    "Digest includes {sz} invalidly encoded text field{}.",
                                    if sz > 1 { "s" } else { "" }
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    if rc != 0 {
        ceprint!(".sha3sum failed.\n");
    }
    rc
}

/// `intckDatabaseCmd()`: `.intck STEPS_PER_UNLOCK` runs the incremental integrity check of
/// the main database, printing what it finds, and unlocks every STEPS_PER_UNLOCK steps.
fn intck_database_cmd(p: &mut ShellState, n_step_per_unlock: i64) -> i32 {
    use sqliters::core::misc_ext::intck::Intck;
    let mut ck = match Intck::open(p.db(), Some("main")) {
        Ok(ck) => ck,
        Err(e) => return e.code as i32,
    };
    let (mut n_step, mut n_error) = (0i64, 0i64);
    while ck.step(p.db()) == 0 {
        if let Some(z_msg) = ck.message() {
            p.outs(&format!("{z_msg}\n"));
            n_error += 1;
        }
        n_step += 1;
        if n_step_per_unlock != 0 && n_step % n_step_per_unlock == 0 {
            ck.unlock(p.db());
        }
    }
    let (rc, z_err) = ck.error();
    if let Some(z_err) = z_err {
        ceprintln!("{z_err}");
    }
    ck.close(p.db());
    p.outs(&format!("{n_step} steps, {n_error} errors\n"));
    rc
}

/// `.imposter INDEX IMPOSTER`: a WITHOUT ROWID table named IMPOSTER over the b-tree of INDEX
/// (or of a WITHOUT ROWID table), its columns in storage order.
fn dot_cmd_imposter(p: &mut ShellState, z_index: &str, z_imposter: &str) -> i32 {
    let col_int = |v: Option<&Value>| v.map_or(0, |v| match v {
        Value::Null => 0,
        other => other.to_integer_lossy() as i32,
    });
    let z_sql = format!(
        "SELECT rootpage, 0 FROM sqlite_schema WHERE type='index' AND lower(name)=lower({q})\
         UNION ALL SELECT rootpage, 1 FROM sqlite_schema WHERE type='table' AND lower(name)=lower({q})\
            AND sql LIKE '%without%rowid%'",
        q = sql_q(z_index)
    );
    let (mut tnum, mut is_wo) = (0, 0);
    if let Ok(mut stmt) = p.db().prepare(&z_sql)
        && let Ok(sqliters::StepResult::Row(row)) = stmt.step()
    {
        let v = row.into_values();
        tnum = col_int(v.first());
        is_wo = col_int(v.get(1));
    }
    let mut z_collist: Option<String> = None;
    let mut len_pk = 0usize;
    let mut i = 0;
    if let Ok(mut stmt) = p.db().prepare(&format!("PRAGMA index_xinfo={}", sql_q(z_index))) {
        while let Ok(sqliters::StepResult::Row(row)) = stmt.step() {
            let v = row.into_values();
            i += 1;
            let z_col = match v.get(2) {
                None | Some(Value::Null) => {
                    if col_int(v.get(1)) == -1 { "_ROWID_".to_owned() } else { format!("expr{i}") }
                }
                Some(c) => text_of(c),
            };
            if is_wo != 0 && len_pk == 0 && col_int(v.get(5)) == 0 && let Some(cl) = &z_collist {
                len_pk = cl.len();
            }
            z_collist = Some(match z_collist {
                None => sql_w(&z_col),
                Some(cl) => format!("{cl},{}", sql_w(&z_col)),
            });
        }
    }
    let Some(z_collist) = z_collist.filter(|_| i != 0 && tnum != 0) else {
        ceprintln!("no such index: \"{z_index}\"");
        return 1;
    };
    if len_pk == 0 {
        len_pk = 100_000;
    }
    let mut pk_end = len_pk.min(z_collist.len());
    while !z_collist.is_char_boundary(pk_end) {
        pk_end -= 1;
    }
    let z_sql = format!(
        "CREATE TABLE {}({z_collist},PRIMARY KEY({}))WITHOUT ROWID",
        sql_w(z_imposter),
        &z_collist[..pk_end]
    );
    match p.db().test_control_imposter("main", 2, i64::from(tnum)) {
        Ok(()) => {
            let res = p.db().execute(&z_sql);
            let _ = p.db().test_control_imposter("main", 0, 0);
            match &res {
                Err(e) => ceprintln!("Error in [{z_sql}]: {}", e.message),
                Ok(_) => p.stdouts(&format!("{z_sql};\n")),
            }
            i32::from(res.is_err())
        }
        Err(e) => {
            ceprintln!("SQLITE_TESTCTRL_IMPOSTER returns {}", e.code as i32);
            1
        }
    }
}

/// `lintDotCommand()`: `.lint fkey-indexes ?-verbose? ?-groupbyparent?`.
fn lint_dot_command(p: &mut ShellState, az: &[String]) -> i32 {
    let n = az.get(1).map_or(0, String::len);
    if n < 1 || !"fkey-indexes".get(..n).is_some_and(|pre| pre.eq_ignore_ascii_case(&az[1])) {
        ceprintln!("Usage {} sub-command ?switches...?", az[0]);
        ceprintln!("Where sub-commands are:");
        ceprintln!("    fkey-indexes");
        return 1;
    }
    lint_fkey_indexes(p, az)
}

/// `lintFkeyIndexes()`: reports the indexes the foreign keys of the main database lack.
fn lint_fkey_indexes(p: &mut ShellState, az: &[String]) -> i32 {
    use std::collections::HashMap;
    const Z_SQL: &str = concat!(
        "SELECT ",
        "     'EXPLAIN QUERY PLAN SELECT 1 FROM ' || quote(s.name) || ' WHERE '",
        "  || group_concat(quote(s.name) || '.' || quote(f.[from]) || '=?' ",
        "  || fkey_collate_clause(",
        "       f.[table], COALESCE(f.[to], p.[name]), s.name, f.[from]),' AND ')",
        ", ",
        "     'SEARCH ' || s.name || ' USING COVERING INDEX*('",
        "  || group_concat('*=?', ' AND ') || ')'",
        ", ",
        "     s.name  || '(' || group_concat(f.[from],  ', ') || ')'",
        ", ",
        "     f.[table] || '(' || group_concat(COALESCE(f.[to], p.[name])) || ')'",
        ", ",
        "     'CREATE INDEX ' || quote(s.name ||'_'|| group_concat(f.[from], '_'))",
        "  || ' ON ' || quote(s.name) || '('",
        "  || group_concat(quote(f.[from]) ||",
        "        fkey_collate_clause(",
        "          f.[table], COALESCE(f.[to], p.[name]), s.name, f.[from]), ', ')",
        "  || ');'",
        ", ",
        "     f.[table] ",
        "FROM sqlite_schema AS s, pragma_foreign_key_list(s.name) AS f ",
        "LEFT JOIN pragma_table_info AS p ON (pk-1=seq AND p.arg=f.[table]) ",
        "GROUP BY s.name, f.id ",
        "ORDER BY (CASE WHEN ? THEN f.[table] ELSE s.name END)",
    );
    const Z_GLOB_IPK: &str = "SEARCH * USING INTEGER PRIMARY KEY (rowid=?)";
    let mut b_verbose = false;
    let mut b_group_by_parent = false;
    let mut z_indent = "";
    for arg in az.iter().skip(2) {
        let n = arg.len();
        let is = |opt: &str| n > 1 && opt.get(..n).is_some_and(|pre| pre.eq_ignore_ascii_case(arg));
        if is("-verbose") {
            b_verbose = true;
        } else if is("-groupbyparent") {
            b_group_by_parent = true;
            z_indent = "    ";
        } else {
            ceprintln!("Usage: {} {} ?-verbose? ?-groupbyparent?", az[0], az[1]);
            return 1;
        }
    }
    // fkey_collate_clause(PARENT, PARENT-COL, CHILD, CHILD-COL) reads
    // sqlite3_table_column_metadata() while the query runs; that cannot reach the connection
    // here, so the collations of the columns the foreign keys name are looked up first.
    type CollKey = (String, Option<String>);
    let mut colls: HashMap<CollKey, Option<Option<String>>> = HashMap::new();
    {
        let db = p.db();
        let pairs = query_text(
            db,
            "SELECT f.[table], COALESCE(f.[to], p.[name]), s.name, f.[from] \
             FROM sqlite_schema AS s, pragma_foreign_key_list(s.name) AS f \
             LEFT JOIN pragma_table_info AS p ON (pk-1=seq AND p.arg=f.[table])",
        )
        .unwrap_or_default();
        for r in pairs {
            for (t, c) in [(0, 1), (2, 3)] {
                let Some(tab) = r.get(t).cloned().flatten() else { continue };
                let col = r.get(c).cloned().flatten();
                let key = (tab.to_ascii_lowercase(), col.as_ref().map(|c| c.to_ascii_lowercase()));
                colls.entry(key).or_insert_with(|| {
                    // (Some(collation) for SQLITE_OK: a NULL column name gives no collation)
                    db.table_column_metadata(Some("main"), &tab, col.as_deref())
                        .ok()
                        .map(|m| col.as_ref().map(|_| m.collation))
                });
            }
        }
    }
    let colls = std::sync::Arc::new(colls);
    let rc = p.db().create_scalar_function("fkey_collate_clause", 4, sqliters::FunctionFlags::NONE, move |args| {
        let text = |i: usize| match &args[i].value {
            Value::Null => None,
            v => Some(v.to_text_lossy()),
        };
        let look = |t: Option<String>, c: Option<String>| -> Option<Option<String>> {
            let t = t?;
            colls.get(&(t.to_ascii_lowercase(), c.map(|c| c.to_ascii_lowercase()))).cloned().flatten()
        };
        let mut out = String::new();
        if let (Some(parent_seq), Some(child_seq)) = (look(text(0), text(1)), look(text(2), text(3))) {
            let differ = match (&parent_seq, &child_seq) {
                (Some(a), Some(b)) => !a.eq_ignore_ascii_case(b),
                (None, None) => false,
                _ => true,
            };
            if differ {
                out = format!(" COLLATE {}", parent_seq.unwrap_or_default());
            }
        }
        Ok(sqliters::RuntimeValue::plain(Value::Text(out)))
    });
    let mut stmt = match rc.and_then(|()| p.db().prepare(Z_SQL)) {
        Ok(s) => s,
        Err(e) => {
            ceprintln!("{}", e.message);
            return 1;
        }
    };
    let _ = stmt.bind(1, Value::Integer(i64::from(b_group_by_parent)));
    let mut z_prev: Option<String> = None;
    let mut err: Option<sqliters::SqliteError> = None;
    loop {
        let row = match stmt.step() {
            Ok(sqliters::StepResult::Row(row)) => row.into_values(),
            Ok(sqliters::StepResult::Done) => break,
            Err(_) => break,
        };
        let col = |i: usize| match row.get(i) {
            None | Some(Value::Null) => None,
            Some(v) => Some(text_of(v)),
        };
        let (Some(z_eqp), Some(z_glob)) = (col(0), col(1)) else { continue };
        // (cli_printf() is vfprintf() on this platform: a NULL %s prints "(null)")
        let shown = |v: Option<String>| v.unwrap_or_else(|| "(null)".to_owned());
        let (z_from, z_target, z_ci, z_parent) = (shown(col(2)), shown(col(3)), shown(col(4)), col(5));
        let mut res = -1;
        match p.db().prepare(&z_eqp) {
            Ok(mut explain) => {
                if let Ok(sqliters::StepResult::Row(r)) = explain.step() {
                    let plan = r.into_values().get(3).filter(|v| !matches!(v, Value::Null)).map(text_of);
                    res = i32::from(plan.is_some_and(|z_plan| {
                        sqliters::vdbe::functions::sqlite_glob_match(&z_glob, &z_plan)
                            || sqliters::vdbe::functions::sqlite_glob_match(Z_GLOB_IPK, &z_plan)
                    }));
                }
                if let Err(e) = explain.finalize() {
                    err = Some(e);
                    break;
                }
            }
            Err(e) => {
                err = Some(e);
                break;
            }
        }
        if res < 0 {
            ceprint!("Error: internal error");
            break;
        }
        // (sqlite3_stricmp(): a NULL parent differs from any previous name)
        let differs = match (&z_parent, &z_prev) {
            (_, None) | (None, Some(_)) => true,
            (Some(a), Some(b)) => !a.eq_ignore_ascii_case(b),
        };
        if b_group_by_parent && (b_verbose || res == 0) && differs {
            // (hostile names are redacted from the comments of the output)
            let shown_parent = match z_parent.as_deref() {
                Some(zp) if zp.contains('\n') => "(REDACTED)",
                Some(zp) => zp,
                None => "(null)",
            };
            p.outs(&format!("-- Parent table {shown_parent}\n"));
            z_prev = Some(z_parent.clone().unwrap_or_default());
        }
        let (mut z_from, mut z_target) = (z_from, z_target);
        if res == 0 {
            if z_target.contains('\n') {
                z_target = "(REDACTED)".to_owned();
            }
            p.outs(&format!("{z_indent}{z_ci} --> {z_target}\n"));
        } else if b_verbose {
            if z_from.contains("*/") {
                z_from = "(REDACTED)".to_owned();
            }
            if z_target.contains("*/") {
                z_target = "(REDACTED)".to_owned();
            }
            p.outs(&format!("{z_indent}/* no extra indexes required for {z_from} -> {z_target} */\n"));
        }
    }
    if let Some(e) = &err {
        ceprintln!("{}", e.message);
    }
    let fin = stmt.finalize();
    if err.is_none()
        && let Err(e) = fin
    {
        ceprintln!("{}", e.message);
        return 1;
    }
    i32::from(err.is_some())
}

/// `dotCmdClone()` (shell.c.in:6240): `.clone FILE` makes a copy of the main database.
fn dot_cmd_clone(p: &mut ShellState) -> i32 {
    if p.fail_if_safe_mode("cannot run .clone in safe mode") {
        return 1;
    }
    if p.dot.n_arg != 2 {
        let n = p.dot.n_arg;
        p.dot_cmd_error(n, None, Some("missing FILE argument"));
        return 1;
    }
    let file = p.dot.az_arg[1].clone();
    if !p.open_db(false) {
        return 1;
    }
    let sql = format!("VACUUM INTO {}", sql_q(&file));
    if p.db().execute_batch(&sql).is_err() {
        ceprintln!("Error: cannot clone into \"{file}\"");
        return 1;
    }
    0
}

/// `testcase_glob()`: GLOB for `.check --glob`; a run of whitespace in the pattern matches
/// one or more whitespace characters, `#` matches an optionally signed integer, and trailing
/// whitespace in the text is ignored.
fn testcase_glob(z_glob: &[u8], z: &[u8]) -> bool {
    let at = |s: &[u8], i: usize| s.get(i).copied().unwrap_or(0);
    let is_space = |c: u8| c.is_ascii_whitespace() || c == 0x0b;
    let (mut g, mut i) = (0usize, 0usize);
    loop {
        let c = at(z_glob, g);
        if c == 0 {
            break;
        }
        g += 1;
        if is_space(c) {
            if !is_space(at(z, i)) {
                return false;
            }
            while is_space(at(z_glob, g)) {
                g += 1;
            }
            while is_space(at(z, i)) {
                i += 1;
            }
        } else if c == b'*' {
            let mut c = at(z_glob, g);
            g += 1;
            while c == b'*' || c == b'?' {
                if c == b'?' {
                    let zc = at(z, i);
                    i += 1;
                    if zc == 0 {
                        return false;
                    }
                }
                c = at(z_glob, g);
                g += 1;
            }
            if c == 0 {
                return true;
            } else if c == b'[' || c == b'#' || is_space(c) {
                // The next pattern element is not a literal character.  Try to match it
                // at each position in the remaining text.
                while at(z, i) != 0 && !testcase_glob(&z_glob[g - 1..], &z[i.min(z.len())..]) {
                    i += 1;
                }
                return at(z, i) != 0;
            }
            loop {
                let mut c2 = at(z, i);
                i += 1;
                if c2 == 0 {
                    return false;
                }
                while c2 != c {
                    c2 = at(z, i);
                    i += 1;
                    if c2 == 0 {
                        return false;
                    }
                }
                if testcase_glob(&z_glob[g.min(z_glob.len())..], &z[i.min(z.len())..]) {
                    return true;
                }
            }
        } else if c == b'?' {
            let zc = at(z, i);
            i += 1;
            if zc == 0 {
                return false;
            }
        } else if c == b'[' {
            let mut prior_c = 0u8;
            let mut seen = false;
            let mut invert = false;
            let c = at(z, i);
            i += 1;
            if c == 0 {
                return false;
            }
            let mut c2 = at(z_glob, g);
            g += 1;
            if c2 == b'^' {
                invert = true;
                c2 = at(z_glob, g);
                g += 1;
            }
            if c2 == b']' {
                if c == b']' {
                    seen = true;
                }
                c2 = at(z_glob, g);
                g += 1;
            }
            while c2 != 0 && c2 != b']' {
                if c2 == b'-' && at(z_glob, g) != b']' && at(z_glob, g) != 0 && prior_c > 0 {
                    c2 = at(z_glob, g);
                    g += 1;
                    if c >= prior_c && c <= c2 {
                        seen = true;
                    }
                    prior_c = 0;
                } else {
                    if c == c2 {
                        seen = true;
                    }
                    prior_c = c2;
                }
                c2 = at(z_glob, g);
                g += 1;
            }
            if c2 == 0 || seen == invert {
                return false;
            }
        } else if c == b'#' {
            if (at(z, i) == b'-' || at(z, i) == b'+') && at(z, i + 1).is_ascii_digit() {
                i += 1;
            }
            if !at(z, i).is_ascii_digit() {
                return false;
            }
            i += 1;
            while at(z, i).is_ascii_digit() {
                i += 1;
            }
        } else {
            let zc = at(z, i);
            i += 1;
            if c != zc {
                return false;
            }
        }
    }
    while is_space(at(z, i)) {
        i += 1;
    }
    at(z, i) == 0
}

/// `isHereDoc()`: true if the argument is `<<MARK` for some arbitrary mark.
fn is_here_doc(z: &str) -> bool {
    z.len() > 2 && z.starts_with("<<")
}

/// `captureHereDoc()`: the lines of input up to one that begins with `terminator` (the
/// terminator line is discarded).
fn capture_here_doc(p: &mut ShellState, terminator: &str) -> Vec<u8> {
    let mut doc = Vec::new();
    while let Some(line) = p.read_raw_input_line() {
        if line.contains(&b'\n') {
            p.lineno += 1;
        }
        if line.starts_with(terminator.as_bytes()) {
            break;
        }
        doc.extend_from_slice(&line);
    }
    doc
}

/// `trimSpace()`: the offset of the first non-whitespace byte and the number of bytes
/// that follow it, excluding trailing whitespace.
fn trim_space(z: &[u8]) -> (usize, usize) {
    let start = z.iter().take_while(|&&c| is_space(c)).count();
    let mut n = z.len() - start;
    while n > 0 && is_space(z[start + n - 1]) {
        n -= 1;
    }
    (start, n)
}

/// `dotCmdCheck()`: `.check [OPTIONS] PATTERN` verifies the output captured since `.testcase`.
fn dot_cmd_check(p: &mut ShellState) -> i32 {
    let n_arg = p.dot.n_arg;
    let az = p.dot.az_arg.clone();
    let i_start = p.lineno;
    if p.m_if != 0 {
        // Unlike most other dot-commands, the .check command runs even if inside the
        // false branch of a .if.  It needs to do this so that it can capture any
        // "<<MARKER" heredoc text specified.
        if n_arg > 0 && is_here_doc(&az[n_arg - 1]) {
            capture_here_doc(p, &az[n_arg - 1][2..]);
        }
        return 0;
    }
    if p.z_testcase.is_empty() {
        p.dot_cmd_error(0, Some("no .testcase is active"), None);
        return 1;
    }
    let mut b_keep = false;
    let mut pattern_text: Vec<u8> = Vec::new();
    let mut e_check = 0usize; // 0: default.  Else 1+index of option
    let mut b_not = false;
    let mut i_pat = usize::MAX;
    for i in 1..n_arg {
        let z_full = az[i].as_str();
        let z = if z_full.starts_with("--") && z_full.len() > 2 { &z_full[1..] } else { z_full };
        const CHECK_OPTS: [&str; 8] = ["glob", "exact", "regexp", "any", "nowhere", "allglob", "notglob", "not"];
        if z == "-keep" {
            b_keep = true;
        } else if z == "-show" {
            if let Some(b) = crate::capture_value()
                && !b.is_empty()
            {
                let _ = p.stdout.write_all(&b);
            }
            b_keep = true;
        } else if let Some(k) = z.strip_prefix('-').and_then(|o| CHECK_OPTS.iter().position(|x| *x == o)) {
            if k == 7 {
                b_not = !b_not;
            } else if e_check == 0 || e_check == k + 1 {
                e_check = k + 1;
            } else {
                p.output_reset();
                p.dot_cmd_error(i, Some("incompatible with prior options"), None);
                return 1;
            }
        } else {
            if !pattern_text.is_empty() {
                pattern_text.push(b' ');
            } else {
                i_pat = i;
            }
            pattern_text.extend_from_slice(az[i].as_bytes());
        }
    }
    let z_test_full = crate::capture_value().unwrap_or_default();
    p.n_test_run += 1;
    let mut z_pattern_full = pattern_text;
    if z_pattern_full.len() > 2 && z_pattern_full.starts_with(b"<<") {
        let mark = String::from_utf8_lossy(&z_pattern_full[2..]).into_owned();
        z_pattern_full = capture_here_doc(p, &mark);
    }
    // (zPattern and zTest are pointers into these buffers; the whitespace trimming of the
    // glob and default comparisons moves their start, which the failure report shows.)
    let mut pat_off = 0usize;
    let mut test_off = 0usize;
    let is_ok = match e_check {
        1 | 6 | 7 => {
            let (po, n_pat) = trim_space(&z_pattern_full);
            pat_off = po;
            test_off = trim_space(&z_test_full).0;
            let z_pattern = &z_pattern_full[po..];
            let mut glob = Vec::new();
            if e_check != 6 {
                glob.push(b'*');
            }
            glob.extend_from_slice(&z_pattern[..n_pat]);
            if e_check != 6 {
                glob.push(b'*');
            }
            let ok = testcase_glob(&glob, &z_test_full[test_off..]);
            if e_check == 7 { !ok } else { ok }
        }
        2 => z_test_full == z_pattern_full,
        3 => match sqliters::core::misc_ext::regexp::re_compile_and_match(&z_pattern_full, &z_test_full, 1000) {
            Ok(m) => m,
            Err(z_err) => {
                p.output_reset();
                p.n_test_err += 1;
                let detail = format!("bad regular expression: {z_err}");
                p.dot_cmd_error(i_pat, Some("bad regexp"), Some(&detail));
                return 1;
            }
        },
        4 => contains_bytes(&z_test_full, &z_pattern_full),
        5 => !contains_bytes(&z_test_full, &z_pattern_full),
        _ => {
            // Ignore leading and trailing whitespace on both the pattern and the test
            // output.  Each interior whitespace character will compare equal to exactly
            // one other whitespace character.
            let (po, n_pat) = trim_space(&z_pattern_full);
            let (to, n_test) = trim_space(&z_test_full);
            pat_off = po;
            test_off = to;
            let zp = &z_pattern_full[po..po + n_pat];
            let zt = &z_test_full[to..to + n_test];
            n_pat == n_test && zp.iter().zip(zt).all(|(&a, &b)| a == b || (is_space(a) && is_space(b)))
        }
    };
    let is_ok = if b_not { !is_ok } else { is_ok };
    let z_pattern = &z_pattern_full[pat_off..];
    let z_test = &z_test_full[test_off..];
    if !is_ok {
        const DL: &str = "\u{256d}\u{2500}";
        const DR: &str = "\u{2500}\u{256e}";
        const UL: &str = "\u{2570}\u{2500}";
        const UR: &str = "\u{2500}\u{256f}";
        const LINE: &str = "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}";
        let skip = |n: usize| &LINE[3 * n..];
        // (sqlite3_fprintf(stderr): not captured)
        eprintln!(
            "{}:{}: .check failed for testcase {}",
            p.z_in_file.as_deref().unwrap_or("(null)"),
            i_start,
            p.z_testcase
        );
        p.n_test_err += 1;
        let pat = String::from_utf8_lossy(z_pattern);
        if z_pattern.ends_with(b"\n") {
            eprintln!("{DL}{} Expected {}{DR}\n{pat}{UL}{} Expected {}{UR}", skip(3), skip(3), skip(3), skip(3));
        } else {
            eprintln!("Expected: [{pat}]");
        }
        let got = String::from_utf8_lossy(z_test);
        if z_test.ends_with(b"\n") {
            eprintln!("{DL}{} Got {LINE}{DR}\n{got}{UL}{} Got {LINE}{UR}", skip(1), skip(1));
        } else {
            eprintln!("Got:      [{got}]");
        }
    } else if p.has_flag(crate::SHFLG_VERBOSE) {
        // Report each passing .check when the -v option is used.
        // (sqlite3_fprintf(stdout): written to the real stdout, not into the capture)
        let msg = format!(
            "{}:{}: testcase {} ok\n",
            p.z_in_file.as_deref().unwrap_or("(null)"),
            i_start,
            p.z_testcase
        );
        let _ = p.stdout.write_all(msg.as_bytes());
    }
    if !b_keep {
        p.output_reset();
        p.z_testcase.clear();
    }
    0
}

/// `strstr(z, pat)!=0`.
fn contains_bytes(z: &[u8], pat: &[u8]) -> bool {
    pat.is_empty() || z.windows(pat.len()).any(|w| w == pat)
}

/// `sqlExprIsTrue()`: true if `SELECT expr` yields a row whose first column is non-zero.
fn sql_expr_is_true(p: &mut ShellState, z_expr: &str) -> bool {
    let sql = format!("SELECT {z_expr}");
    let Ok(mut stmt) = p.db().prepare(&sql) else { return false };
    crate::bind_prepared_stmt(p, &mut stmt);
    let r = matches!(stmt.step(), Ok(sqliters::StepResult::Row(row))
        if row.get(0).is_some_and(|v| v.to_real_lossy() != 0.0));
    let _ = stmt.finalize();
    r
}

/// `dotCmdIf()`: `.if SQL-EXPRESSION`.
fn dot_cmd_if(p: &mut ShellState) -> i32 {
    if p.n_if_level == crate::MX_IF {
        p.dot_cmd_error(0, None, Some(".if nested too deep"));
        return 1;
    }
    let jj = p.n_if_level;
    p.n_if_level += 1;
    p.open_db(false);
    let expr = p.dot.z_orig.get(3..).unwrap_or("").to_owned();
    if sql_expr_is_true(p, &expr) {
        p.m_if_has_been_true |= 1 << jj;
    } else {
        p.m_if |= 1 << jj;
    }
    p.ln_if[jj] = p.lineno;
    0
}

/// `dotCmdElseif()`: `.elseif SQL-EXPRESSION`.
fn dot_cmd_elseif(p: &mut ShellState) -> i32 {
    if p.n_if_level == 0 || p.n_if_level - 1 < p.n_if_at_start {
        p.dot_cmd_error(0, None, Some(".elseif with no .if"));
        return 1;
    }
    let jj = p.n_if_level - 1;
    if p.m_else & (1 << jj) != 0 {
        let d = format!(".elseif follows a .else on line {}", p.ln_else[jj]);
        p.dot_cmd_error(0, None, Some(&d));
        p.m_if |= 1 << jj;
        return 1;
    }
    if p.m_if_has_been_true & (1 << jj) != 0 {
        p.m_if |= 1 << jj;
    } else {
        let expr = p.dot.z_orig.get(7..).unwrap_or("").to_owned();
        if sql_expr_is_true(p, &expr) {
            p.m_if &= !(1 << jj);
            p.m_if_has_been_true |= 1 << jj;
        } else {
            p.m_if |= 1 << jj;
        }
    }
    0
}

/// `dotCmdElse()`: `.else`.
fn dot_cmd_else(p: &mut ShellState) -> i32 {
    if p.n_if_level <= p.n_if_at_start {
        p.dot_cmd_error(0, None, Some(".else without a .if"));
        return 1;
    }
    let ii = p.n_if_level - 1;
    if p.m_else & (1 << ii) != 0 {
        let d = format!("already saw a .else at line {}", p.ln_else[ii]);
        p.dot_cmd_error(0, None, Some(&d));
        return 1;
    }
    if p.m_if_has_been_true & (1 << ii) != 0 {
        p.m_if |= 1 << ii;
    } else {
        p.m_if &= !(1 << ii);
    }
    p.m_else |= 1 << ii;
    p.ln_else[ii] = p.lineno;
    0
}

/// `dotCmdEndif()`: `.endif`.
fn dot_cmd_endif(p: &mut ShellState) -> i32 {
    if p.n_if_level <= p.n_if_at_start {
        p.dot_cmd_error(0, None, Some(".endif without a .if"));
        return 1;
    }
    p.n_if_level -= 1;
    p.m_if &= !(1 << p.n_if_level);
    p.m_else &= !(1 << p.n_if_level);
    p.m_if_has_been_true &= !(1 << p.n_if_level);
    0
}

/// `createSelftestTable()` (shell.c.in:3442).
fn create_selftest_table(p: &mut ShellState) {
    let r = p.db().execute_batch(concat!(
        "SAVEPOINT selftest_init;\n",
        "CREATE TABLE IF NOT EXISTS selftest(\n",
        "  tno INTEGER PRIMARY KEY,\n",
        "  op TEXT,\n",
        "  cmd TEXT,\n",
        "  ans TEXT\n",
        ");",
        "CREATE TEMP TABLE [_shell$self](op,cmd,ans);\n",
        "INSERT INTO [_shell$self](rowid,op,cmd)\n",
        "  VALUES(coalesce((SELECT (max(tno)+100)/10 FROM selftest),10),\n",
        "         'memo','Tests generated by --init');\n",
        "INSERT INTO [_shell$self]\n",
        "  SELECT 'run',\n",
        "    'SELECT hex(sha3_query(''SELECT type,name,tbl_name,sql FROM sqlite_schema ORDER BY 2'',224))',\n",
        "    hex(sha3_query('SELECT type,name,tbl_name,sql FROM sqlite_schema ORDER BY 2',224));\n",
        "INSERT INTO [_shell$self]\n",
        "  SELECT 'run',",
        "    'SELECT hex(sha3_query(''SELECT * FROM \"' ||",
        "        printf('%w',name) || '\" NOT INDEXED'',224))',\n",
        "    hex(sha3_query(printf('SELECT * FROM \"%w\" NOT INDEXED',name),224))\n",
        "  FROM (\n",
        "    SELECT name FROM sqlite_schema\n",
        "     WHERE type='table'\n",
        "       AND name<>'selftest'\n",
        "       AND coalesce(rootpage,0)>0\n",
        "  )\n",
        " ORDER BY name;\n",
        "INSERT INTO [_shell$self]\n",
        "  VALUES('run','PRAGMA integrity_check','ok');\n",
        "INSERT INTO selftest(tno,op,cmd,ans)",
        "  SELECT rowid*10,op,cmd,ans FROM [_shell$self];\n",
        "DROP TABLE [_shell$self];"
    ));
    if let Err(e) = r {
        ceprintln!("SELFTEST initialization failure: {}", e.message);
    }
    let _ = p.db().execute_batch("RELEASE selftest_init");
}

/// `.selftest` (shell.c.in:12869): runs the commands of the SELFTEST table (or the default
/// integrity check) and compares what they return with the stored answers.
fn dot_cmd_selftest(p: &mut ShellState) -> i32 {
    let n_arg = p.dot.n_arg;
    let az = p.dot.az_arg.clone();
    let mut b_is_init = false;
    let mut b_verbose = 0;
    p.open_db(false);
    for z_arg in az.iter().take(n_arg).skip(1) {
        let z = if z_arg.starts_with("--") { &z_arg[1..] } else { z_arg.as_str() };
        if z == "-init" {
            b_is_init = true;
        } else if z == "-v" {
            b_verbose += 1;
        } else {
            ceprintln!("Unknown option \"{}\" on \"{}\"", z_arg, az[0]);
            ceprintln!("Should be one of: --init -v");
            return 1;
        }
    }
    // sqlite3_table_column_metadata(db,"main","selftest",0,...)
    let mut b_selftest_exists = p.db().query("SELECT 1 FROM main.selftest LIMIT 0", &[]).is_ok();
    if b_is_init {
        create_selftest_table(p);
        b_selftest_exists = true;
    }
    let mut rc = 0;
    let (mut n_test, mut n_err) = (0, 0);
    // (k is reset to 0 by any row of the SELFTEST table, so the default checks only run when
    // the table is missing or empty)
    let mut k = i32::from(b_selftest_exists);
    while k >= 0 {
        let sql = if k == 1 {
            "SELECT tno,op,cmd,ans FROM selftest ORDER BY tno"
        } else {
            "VALUES(0,'memo','Missing SELFTEST table - default checks only',''),\
             (1,'run','PRAGMA integrity_check','ok')"
        };
        let rows = match p.db().query(sql, &[]) {
            Ok(r) => r.rows,
            Err(_) => {
                    ceprintln!("Error querying the selftest table");
                return 1;
            }
        };
        for row in rows {
            let tno = row.values()[0].to_integer_lossy() as i32;
            let (Some(z_op), Some(z_sql), Some(z_ans)) = (selftest_text(&row.values()[1]), selftest_text(&row.values()[2]), selftest_text(&row.values()[3])) else { continue };
            k = 0;
            if b_verbose > 0 {
                let _ = p.stdout.write_all(format!("{tno}: {z_op} {z_sql}\n").as_bytes());
            }
            if z_op == "memo" {
                p.outs(&format!("{z_sql}\n"));
            } else if z_op == "run" {
                // sqlite3_exec() with captureOutputCallback(): rows joined by "|", columns by ","
                let mut out = String::new();
                let res = p.db().query(&z_sql, &[]).map(|r| {
                    for row in r.rows {
                        if !out.is_empty() {
                            out.push('|');
                        }
                        for (i, v) in row.values().iter().enumerate() {
                            if i > 0 {
                                out.push(',');
                            }
                            if let Some(t) = selftest_text(v) {
                                out.push_str(&t);
                            }
                        }
                    }
                });
                n_test += 1;
                if b_verbose > 0 {
                    p.outs(&format!("Result: {out}\n"));
                }
                if let Err(e) = res {
                    n_err += 1;
                    p.outs(&format!("{tno}: error-code-{}: {}\n", e.code as i32, e.message));
                } else if z_ans != out {
                    n_err += 1;
                    p.outs(&format!("{tno}: Expected: [{z_ans}]\n"));
                    p.outs(&format!("{tno}:      Got: [{out}]\n"));
                }
            } else {
                    ceprintln!("Unknown operation \"{z_op}\" on selftest line {tno}");
                rc = 1;
                break;
            }
        }
        k -= 1;
    }
    if rc == 0 && n_err > 0 {
        rc = 1;
    }
    p.outs(&format!("{n_err} errors out of {n_test} tests\n"));
    rc
}

fn selftest_text(v: &sqliters::Value) -> Option<String> {
    if matches!(v, sqliters::Value::Null) { None } else { Some(v.to_text_lossy()) }
}

/// `dotCmdSafe()`: `.safe` puts the CLI into safe mode, for good.
fn dot_cmd_safe(p: &mut ShellState) -> i32 {
    p.set_safe_mode(true);
    p.b_safe_mode_persist = true;
    p.disable_unsafe_features();
    0
}

/// `.filectrl` (shell.c.in:11347): `sqlite3_file_control()` operations.
fn dot_cmd_filectrl(p: &mut ShellState) -> i32 {
    // (zCtrlName, zUsage); "pragma" and "win32_av_retry" are commented out in C too
    const A_CTRL: [(&str, &str); 9] = [
        ("chunk_size", "SIZE"),
        ("data_version", ""),
        ("has_moved", ""),
        ("lock_timeout", "MILLISEC"),
        ("persist_wal", "[BOOLEAN]"),
        ("psow", "[BOOLEAN]"),
        ("reserve_bytes", "[N]"),
        ("size_limit", "[LIMIT]"),
        ("tempfilename", ""),
    ];
    let mut az = p.dot.az_arg.clone();
    let mut n_arg = p.dot.n_arg;
    let mut rc = 0;
    let mut i_res: i64 = 0; // Integer result to display if rc2==1
    let mut is_ok = 0; // 0: usage  1: %lld  2: no-result
    let mut z_schema: Option<String> = None;
    if !p.open_db(false) {
        return 1;
    }
    let mut z_cmd = if n_arg >= 2 { az[1].clone() } else { "help".to_owned() };
    if z_cmd.starts_with('-') && (z_cmd == "--schema" || z_cmd == "-schema") && n_arg >= 4 {
        z_schema = Some(az[2].clone());
        for i in 3..n_arg {
            az[i - 2] = az[i].clone();
        }
        n_arg -= 2;
        z_cmd = az[1].clone();
    }
    // The argument can optionally begin with "-" or "--"
    let mut z = z_cmd.as_str();
    if z.starts_with('-') && z.len() > 1 {
        z = &z[1..];
        if z.starts_with('-') && z.len() > 1 {
            z = &z[1..];
        }
    }
    let z_cmd = z.to_owned();
    // --help lists all file-controls
    if z_cmd == "help" {
        p.outs("Available file-controls:\n");
        for (name, usage) in A_CTRL {
            p.outs(&format!("  .filectrl {name} {usage}\n"));
        }
        return 1;
    }
    // convert filectrl text option to value. allow any unique prefix of the option name, or
    // a numerical value.
    let mut i_ctrl: Option<usize> = None;
    for (i, (name, _)) in A_CTRL.iter().enumerate() {
        if name.starts_with(z_cmd.as_str()) {
            if i_ctrl.is_none() {
                i_ctrl = Some(i);
            } else {
                let _ = p.stdout.flush();
                ceprintln!("Error: ambiguous file-control: \"{z_cmd}\"\nUse \".filectrl --help\" for help");
                return 1;
            }
        }
    }
    let schema = z_schema.as_deref();
    match i_ctrl {
        None => {
            let _ = p.stdout.flush();
            ceprintln!("Error: unknown file-control: {z_cmd}\nUse \".filectrl --help\" for help");
        }
        Some(i) => match A_CTRL[i].0 {
            "size_limit" => {
                if n_arg == 2 || n_arg == 3 {
                    i_res = if n_arg == 3 { crate::integer_value(&az[2]) } else { -1 };
                    // memdbFileControl() answers; any other file: SQLITE_NOTFOUND
                    if let Some(v) = p.db().file_control_size_limit(schema.unwrap_or("main"), i_res) {
                        i_res = v;
                    }
                    is_ok = 1;
                }
            }
            "lock_timeout" | "chunk_size" => {
                if n_arg == 3 {
                    let mut x = crate::integer_value(&az[2]) as i32;
                    if A_CTRL[i].0 == "chunk_size" {
                        let _ = p.db().file_control_chunk_size(schema, x);
                    } else {
                        let _ = p.db().file_control_int(
                            schema,
                            sqliters::types::SQLITE_FCNTL_LOCK_TIMEOUT,
                            &mut x,
                        );
                    }
                    is_ok = 2;
                }
            }
            "persist_wal" | "psow" => {
                if n_arg == 2 || n_arg == 3 {
                    let mut x = if n_arg == 3 { crate::boolean_value(&az[2]) } else { -1 };
                    if A_CTRL[i].0 == "persist_wal" {
                        if let Ok(b) = p.db().file_control_persist_wal(schema, x) {
                            x = i32::from(b);
                        }
                    } else {
                        let _ = p.db().file_control_powersafe_overwrite(&mut x);
                    }
                    i_res = i64::from(x);
                    is_ok = 1;
                }
            }
            "data_version" | "has_moved" => {
                if n_arg == 2 {
                    // (an unanswered control leaves C's "int x" unset)
                    let x = if A_CTRL[i].0 == "data_version" {
                        p.db().file_control_data_version(schema).map_or(0, |v| v as i32)
                    } else {
                        p.db().file_control_has_moved(schema).ok().flatten().map_or(0, i32::from)
                    };
                    i_res = i64::from(x);
                    is_ok = 1;
                }
            }
            "tempfilename" => {
                if n_arg == 2 {
                    if let Ok(Some(z)) = p.db().file_control_tempfilename(schema) {
                        p.outs(&format!("{z}\n"));
                    }
                    is_ok = 2;
                }
            }
            "reserve_bytes" => {
                if n_arg >= 3 {
                    let x = crate::atoi(&az[2]);
                    let _ = p.db().file_control_reserve_bytes(schema, x);
                }
                let x = p.db().file_control_reserve_bytes(schema, -1).unwrap_or(-1);
                p.outs(&format!("{x}\n"));
                is_ok = 2;
            }
            _ => {}
        },
    }
    if is_ok == 0 && let Some(i) = i_ctrl {
        p.outs(&format!("Usage: .filectrl {z_cmd} {}\n", A_CTRL[i].1));
        rc = 1;
    } else if is_ok == 1 {
        p.outs(&format!("{i_res}\n"));
    }
    rc
}

use sqliters::core::misc_ext::optname::{optimization_mask, optimization_name};

/// `.testctrl` (shell.c.in:13345): `sqlite3_test_control()` operations. The core behind this
/// shell has the optimizations control; the others are reported as not supported.
fn dot_cmd_testctrl(p: &mut ShellState) -> i32 {
    // (name, unSafe, usage); the control codes of C are not needed here
    const A_CTRL: [(&str, bool, &str); 23] = [
        ("always", true, "BOOLEAN"),
        ("assert", true, "BOOLEAN"),
        ("bitvec_test", true, "SIZE INT-ARRAY"),
        ("byteorder", false, ""),
        ("extra_schema_checks", false, "BOOLEAN"),
        ("fault_install", true, "args..."),
        ("fk_no_action", false, "BOOLEAN"),
        ("fp_digits", false, "?NDIGIT?"),
        ("imposter", true, "SCHEMA ON/OFF ROOTPAGE"),
        ("internal_functions", false, ""),
        ("json_selfcheck", false, "BOOLEAN"),
        ("localtime_fault", false, "BOOLEAN"),
        ("mxhash", true, "MAX"),
        ("never_corrupt", true, "BOOLEAN"),
        ("optimizations", false, "DISABLE-MASK ..."),
        ("pending_byte", true, "OFFSET  "),
        ("prng_restore", false, ""),
        ("prng_save", false, ""),
        ("prng_seed", false, "SEED ?db?"),
        ("seek_count", false, ""),
        ("sorter_mmap", false, "NMAX"),
        ("treetrace", true, "?MASK?"),
        ("wheretrace", true, "?MASK?"),
    ];
    const A_CTRL_TUNE: (&str, bool, &str) = ("tune", true, "ID [VALUE]");
    let n_arg = p.dot.n_arg;
    let az = p.dot.az_arg.clone();
    if !p.open_db(false) {
        return 1;
    }
    let testing = p.has_flag(crate::SHFLG_TESTING_MODE);
    let ctrls: Vec<(&str, bool, &str)> = A_CTRL.iter().copied().chain([A_CTRL_TUNE]).collect();
    let mut z_cmd = if n_arg >= 2 { az[1].as_str() } else { "help" };
    // The argument can optionally begin with "-" or "--"
    if z_cmd.starts_with('-') && z_cmd.len() > 1 {
        z_cmd = &z_cmd[1..];
        if z_cmd.starts_with('-') && z_cmd.len() > 1 {
            z_cmd = &z_cmd[1..];
        }
    }
    // --help lists all test-controls
    if z_cmd == "help" {
        p.outs("Available test-controls:\n");
        for (name, unsafe_, usage) in &ctrls {
            if *unsafe_ && !testing {
                continue;
            }
            p.outs(&format!("  .testctrl {name} {usage}\n"));
        }
        return 1;
    }
    // convert testctrl text option to value. allow any unique prefix of the option name
    let mut i_ctrl: Option<usize> = None;
    for (i, (name, unsafe_, _)) in ctrls.iter().enumerate() {
        if *unsafe_ && !testing {
            continue;
        }
        if name.starts_with(z_cmd) {
            if i_ctrl.is_none() {
                i_ctrl = Some(i);
            } else {
                ceprintln!("Error: ambiguous test-control: \"{z_cmd}\"\nUse \".testctrl --help\" for help");
                return 1;
            }
        }
    }
    let Some(i_ctrl) = i_ctrl else {
        ceprintln!("Error: unknown test-control: {z_cmd}\nUse \".testctrl --help\" for help");
        return 0;
    };
    let (name, _, usage) = ctrls[i_ctrl];
    if name == "fp_digits" {
        // shell.c.in:13714 SQLITE_TESTCTRL_FP_DIGITS
        let mut n_in = 0;
        if n_arg == 3 {
            if !p.has_flag(crate::SHFLG_TESTING_MODE) {
                p.dot_cmd_error(2, Some("fp_digits is read-only in this shell"), None);
                return 0;
            }
            n_in = crate::integer_value(&az[2]) as i32;
        }
        let rc2 = p.db().test_control_fp_digits(n_in);
        p.outs(&format!("{rc2}\n"));
        return 0;
    }
    if name == "mxhash" {
        // shell.c.in:13767 (trunk 195a22d): SQLITE_TESTCTRL_MXHASH
        if n_arg == 3 {
            let opt = crate::integer_value(&az[2]) as u32;
            sqliters::types::set_mx_hash(opt);
            return 0;
        }
        p.outs(&format!("Usage: .testctrl {name} {usage}\n"));
        return 1;
    }
    if name == "treetrace" {
        let mask = if n_arg >= 3 {
            crate::integer_value(&az[2]) as u32
        } else {
            u32::MAX
        };
        let prev = sqliters::types::set_tree_trace(mask);
        p.outs(&format!("0x{prev:x}\n"));
        return 0;
    }
    if name == "wheretrace" {
        let mask = if n_arg >= 3 {
            crate::integer_value(&az[2]) as u32
        } else {
            u32::MAX
        };
        let prev = sqliters::types::set_where_trace(mask);
        p.outs(&format!("0x{prev:x}\n"));
        return 0;
    }
    if name == "fault_install" {
        // shell.c.in:8663-8699, 13950-14027: SQLITE_TESTCTRL_FAULT_INSTALL
        return dot_cmd_testctrl_fault_install(p, &az[..n_arg]);
    }
    if name == "tune" {
        // shell.c.in:13899-13922: SQLITE_TESTCTRL_TUNE (`SQLITE_DEBUG || SQLITE_ENABLE_TUNING`)
        if !sqliters::types::tuning_enabled() {
            ceprintln!("Error: the \".testctrl {name}\" test-control is not supported by this shell");
            return 1;
        }
        if n_arg == 4 {
            let id = crate::integer_value(&az[2]) as i32;
            let mut val = crate::integer_value(&az[3]) as i32;
            let _ = sqliters::types::test_control_tune(id, &mut val);
            return 0;
        } else if n_arg == 3 {
            let id = crate::integer_value(&az[2]) as i32;
            let mut val = 0i32;
            if sqliters::types::test_control_tune(-id, &mut val) {
                p.outs(&format!("{val}\n"));
            }
            return 0;
        } else if n_arg == 2 {
            let mut id = 1i32;
            loop {
                let mut val = 0i32;
                if !sqliters::types::test_control_tune(-id, &mut val) {
                    break;
                }
                p.outs(&format!("{id:2}: {val}\n"));
                id += 1;
            }
            return 0;
        }
        p.outs(&format!("Usage: .testctrl {name} {usage}\n"));
        return 1;
    }
    if name == "extra_schema_checks" {
        // shell.c.in:13365 lists it, but the switch has no case for
        // SQLITE_TESTCTRL_EXTRA_SCHEMA_CHECKS: isOk stays 0, so every call (any argument, or
        // none) prints the usage line and fails (shell.c.in:13811 `isOk==0 && iCtrl>=0`)
        p.outs(&format!("Usage: .testctrl {name} {usage}\n"));
        return 1;
    }
    if name != "optimizations" {
        ceprintln!("Error: the \".testctrl {name}\" test-control is not supported by this shell");
        return 1;
    }
    // Special processing for .testctrl opt MASK ...
    // Each MASK argument can be one of: +LABEL (enable the named optimization), -LABEL
    // (disable it), or an INTEGER mask of optimizations to disable.
    let cur_opt = p.db().test_optimization_mask().unwrap_or(0);
    let mut new_opt = cur_opt;
    let mut b_quiet = false;
    for z in az.iter().take(n_arg).skip(2) {
        let zb = z.as_bytes();
        let at = |k: usize| zb.get(k).copied().unwrap_or(0);
        let mut use_label = 0u8;
        let mut z_label = "";
        if (at(0) == b'+' || at(0) == b'-') && !at(1).is_ascii_digit() {
            use_label = at(0);
            z_label = &z[1..];
        } else if !at(0).is_ascii_digit() && at(0) != 0 && !at(1).is_ascii_digit() {
            use_label = b'+';
            z_label = z;
        } else {
            new_opt = u64::from(crate::integer_value(z) as u32);
        }
        if use_label != 0 {
            let Some(m) = optimization_mask(z_label) else {
                if z_label == "q" {
                    // Special -q option suppresses output
                    b_quiet = true;
                    continue;
                }
                let mut e = format!("Error: no such optimization: \"{z_label}\"\nShould be one of: All");
                for jj in 0..32 {
                    if let Some(n) = optimization_name(1u64 << jj) {
                        e.push(' ');
                        e.push_str(n);
                    }
                }
                ceprintln!("{e}");
                return 1;
            };
            if use_label == b'+' {
                new_opt &= !m;
            } else {
                new_opt |= m;
            }
        }
    }
    // (the core keeps the optimizations 1..32 only)
    if cur_opt != new_opt {
        let _ = p.db().set_test_optimization_mask(new_opt);
    }
    let new_opt = p.db().test_optimization_mask().unwrap_or(0);
    if !b_quiet {
        let n_off = new_opt.count_ones();
        let mut s = String::new();
        if n_off < 12 {
            s.push_str("+All");
            for ii in 0..64 {
                let m = 1u64 << ii;
                if new_opt & m != 0
                    && let Some(n) = optimization_name(m)
                {
                    s.push_str(&format!(" -{n}"));
                }
            }
        } else {
            s.push_str("-All");
            for ii in 0..64 {
                let m = 1u64 << ii;
                if new_opt & m == 0
                    && let Some(n) = optimization_name(m)
                {
                    s.push_str(&format!(" +{n}"));
                }
            }
        }
        s.push('\n');
        p.outs(&s);
    }
    let _ = usage;
    0
}

/// Fault-Simulator state and callback (`shell.c.in:8663-8699, 13950-14027`).
#[derive(Clone, Copy)]
struct ShellFaultSimState {
    i_id: i32,
    i_err: i32,
    i_cnt: i32,
    i_interval: i32,
    e_verbose: i32,
    n_hit: i32,
    n_repeat: i32,
    n_skip: i32,
}

impl Default for ShellFaultSimState {
    fn default() -> Self {
        Self {
            i_id: -1,
            i_err: 0,
            i_cnt: 0,
            i_interval: 0,
            e_verbose: 0,
            n_hit: 0,
            n_repeat: 0,
            n_skip: 0,
        }
    }
}

thread_local! {
    static SHELL_FAULTSIM_STATE: std::cell::RefCell<ShellFaultSimState> =
        std::cell::RefCell::new(ShellFaultSimState::default());
}

fn shell_faultsim_callback(i_arg: i32) -> i32 {
    SHELL_FAULTSIM_STATE.with(|cell| {
        let mut s = cell.borrow_mut();
        if s.i_id > 0 && s.i_id != i_arg {
            return 0;
        }
        if s.i_cnt != 0 {
            if s.i_cnt > 0 {
                s.i_cnt -= 1;
            }
            if s.e_verbose >= 2 {
                println!("FAULT-SIM id={i_arg} no-fault (cnt={})", s.i_cnt);
            }
            return 0;
        }
        if s.e_verbose >= 1 {
            println!("FAULT-SIM id={i_arg} returns {}", s.i_err);
        }
        s.i_cnt = s.i_interval;
        s.n_hit += 1;
        if s.n_repeat > 0 && s.n_repeat <= s.n_hit {
            s.i_cnt = -1;
        }
        s.i_err
    })
}

fn dot_cmd_testctrl_fault_install(p: &mut ShellState, az: &[String]) -> i32 {
    use sqliters::types::fault::set_fault_sim_callback;
    let n_arg = az.len();
    let mut b_show_help = n_arg <= 2;
    let mut rc = 0;
    let mut kk = 2;
    while kk < n_arg {
        let raw = az[kk].as_str();
        let z = if raw.starts_with("--") { &raw[1..] } else { raw };
        if z == "off" {
            set_fault_sim_callback(None);
        } else if z == "on" {
            SHELL_FAULTSIM_STATE.with(|cell| {
                let mut s = cell.borrow_mut();
                s.i_cnt = s.n_skip;
                if s.i_err == 0 {
                    s.i_err = 1;
                }
                s.n_hit = 0;
            });
            set_fault_sim_callback(Some(std::rc::Rc::new(shell_faultsim_callback)));
        } else if z == "reset" {
            SHELL_FAULTSIM_STATE.with(|cell| {
                let mut s = cell.borrow_mut();
                s.i_cnt = s.n_skip;
                s.n_hit = 0;
            });
            set_fault_sim_callback(Some(std::rc::Rc::new(shell_faultsim_callback)));
        } else if z == "status" {
            let s = SHELL_FAULTSIM_STATE.with(|cell| *cell.borrow());
            p.outs(&format!(
                "faultsim.iId:       {}\nfaultsim.iErr:      {}\nfaultsim.iCnt:      {}\nfaultsim.nHit:      {}\nfaultsim.iInterval: {}\nfaultsim.eVerbose:  {}\nfaultsim.nRepeat:   {}\nfaultsim.nSkip:     {}\n",
                s.i_id, s.i_err, s.i_cnt, s.n_hit, s.i_interval, s.e_verbose, s.n_repeat, s.n_skip
            ));
        } else if z == "-v" {
            SHELL_FAULTSIM_STATE.with(|cell| {
                let mut s = cell.borrow_mut();
                if s.e_verbose < 2 {
                    s.e_verbose += 1;
                }
            });
        } else if z == "-q" {
            SHELL_FAULTSIM_STATE.with(|cell| {
                let mut s = cell.borrow_mut();
                if s.e_verbose > 0 {
                    s.e_verbose -= 1;
                }
            });
        } else if z == "-id" && kk + 1 < n_arg {
            kk += 1;
            let v = atoi_i32(&az[kk]);
            SHELL_FAULTSIM_STATE.with(|cell| cell.borrow_mut().i_id = v);
        } else if z == "-errcode" && kk + 1 < n_arg {
            kk += 1;
            let v = atoi_i32(&az[kk]);
            SHELL_FAULTSIM_STATE.with(|cell| cell.borrow_mut().i_err = v);
        } else if z == "-interval" && kk + 1 < n_arg {
            kk += 1;
            let v = atoi_i32(&az[kk]);
            SHELL_FAULTSIM_STATE.with(|cell| cell.borrow_mut().i_interval = v);
        } else if z == "-repeat" && kk + 1 < n_arg {
            kk += 1;
            let v = atoi_i32(&az[kk]);
            SHELL_FAULTSIM_STATE.with(|cell| cell.borrow_mut().n_repeat = v);
        } else if z == "-skip" && kk + 1 < n_arg {
            kk += 1;
            let v = atoi_i32(&az[kk]);
            SHELL_FAULTSIM_STATE.with(|cell| cell.borrow_mut().n_skip = v);
        } else if z == "-?" || z.contains("help") {
            b_show_help = true;
        } else {
            ceprintln!("Unrecognized fault_install argument: \"{raw}\"");
            rc = 1;
            b_show_help = true;
            break;
        }
        kk += 1;
    }
    if b_show_help {
        p.outs(
            "Usage: .testctrl fault_install ARGS\n\
             Possible arguments:\n\
             \x20  off               Disable faultsim\n\
             \x20  on                Activate faultsim\n\
             \x20  reset             Reset the trigger counter\n\
             \x20  status            Show current status\n\
             \x20  -v                Increase verbosity\n\
             \x20  -q                Decrease verbosity\n\
             \x20  --errcode N       When triggered, return N as error code\n\
             \x20  --id ID           Trigger only for the ID specified\n\
             \x20  --interval N      Trigger only after every N-th call\n\
             \x20  --repeat N        Turn off after N hits.  0 means never\n\
             \x20  --skip N          Skip the first N encounters\n",
        );
    }
    rc
}

fn atoi_i32(s: &str) -> i32 {
    let bytes = s.trim_start().as_bytes();
    let (neg, rest) = match bytes.first() {
        Some(b'-') => (true, &bytes[1..]),
        Some(b'+') => (false, &bytes[1..]),
        _ => (false, bytes),
    };
    let mut n: i64 = 0;
    for &b in rest {
        if !b.is_ascii_digit() {
            break;
        }
        n = n.saturating_mul(10).saturating_add(i64::from(b - b'0'));
    }
    if neg { (-n) as i32 } else { n as i32 }
}

/// `shellFilenameFromUri()` (shell.c.in:6717): the file name part of a `file:` URI (`z` is
/// the text after "file:") with its %-escapes decoded like the SQLite core does; an escape
/// that is not two hex digits stays as it is.
fn shell_filename_from_uri(z: &str) -> String {
    let b = z.as_bytes();
    let hex = |c: Option<&u8>| c.and_then(|&c| (c as char).to_digit(16));
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() && b[i] != b'?' {
        if b[i] == b'%'
            && let (Some(d1), Some(d2)) = (hex(b.get(i + 1)), hex(b.get(i + 2)))
        {
            out.push((d1 * 16 + d2) as u8);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `dotCmdTestcase()`: `.testcase [--error-prefix TEXT] NAME` starts capturing the output.
fn dot_cmd_testcase(p: &mut ShellState) -> i32 {
    let n_arg = p.dot.n_arg;
    let az = p.dot.az_arg.clone();
    let mut z_name: Option<String> = None;
    let mut i = 1;
    while i < n_arg {
        let z_full = az[i].as_str();
        let z = if z_full.starts_with("--") && z_full.len() > 2 { &z_full[1..] } else { z_full };
        if option_match(z, "error-prefix") {
            if i + 1 >= n_arg {
                p.dot_cmd_error(i, Some("missing argument"), None);
                return 1;
            }
            i += 1;
            p.z_err_prefix = if az[i].is_empty() { None } else { Some(az[i].clone()) };
        } else if z_name.is_some() {
            p.dot_cmd_error(i, Some("unknown option"), None);
            return 1;
        } else {
            z_name = Some(az[i].clone());
        }
        i += 1;
    }
    p.output_reset();
    crate::capture_begin();
    // (zTestcase is a 30-byte buffer)
    let name = z_name.unwrap_or_else(|| {
        format!("{}:{}", p.z_in_file.as_deref().unwrap_or("(null)"), p.lineno)
    });
    let mut end = name.len().min(29);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    p.z_testcase = name[..end].to_owned();
    0
}

/// `displayLinuxIoStats()`: the lines of /proc/PID/io the shell knows, relabelled.
fn display_linux_io_stats(p: &mut ShellState) {
    const A_TRANS: [(&str, &str); 7] = [
        ("rchar: ", "Bytes received by read():"),
        ("wchar: ", "Bytes sent to write():"),
        ("syscr: ", "Read() system calls:"),
        ("syscw: ", "Write() system calls:"),
        ("read_bytes: ", "Bytes read from storage:"),
        ("write_bytes: ", "Bytes written to storage:"),
        ("cancelled_write_bytes: ", "Cancelled write bytes:"),
    ];
    let Ok(text) = std::fs::read_to_string(format!("/proc/{}/io", std::process::id())) else {
        return;
    };
    for line in text.split_inclusive('\n') {
        if let Some((pattern, desc)) = A_TRANS.iter().find(|(pat, _)| line.starts_with(pat)) {
            p.outs(&format!("{desc:<36} {}", &line[pattern.len()..]));
        }
    }
}

/// `displayStatLine()`: one sqlite3_status64() line. The core keeps no process-wide
/// allocator counters (SQLITE_STATUS_*), so the values are zero.
fn display_stat_line(p: &mut ShellState, z_label: &str, z_format: &str) {
    let (i_cur, i_hiwtr) = (0i64, 0i64);
    let z_line = if z_format.matches('%').count() > 1 {
        z_format.replacen("%lld", &i_cur.to_string(), 1).replacen("%lld", &i_hiwtr.to_string(), 1)
    } else {
        z_format.replacen("%lld", &i_hiwtr.to_string(), 1)
    };
    p.outs(&format!("{z_label:<36} {z_line}\n"));
}

/// `display_stats()`: the statistics `.stats` selects, for the statement just run (`stmt`) and
/// the connection.
pub fn display_stats(p: &mut ShellState, mut stmt: Option<&mut sqliters::Statement>) {
    let b_reset = p.m_stats & CLISTAT_RESET != 0;
    if let Some(stmt) = stmt.as_deref_mut()
        && p.m_stats & CLISTAT_XSTMT != 0
    {
        let n_col = stmt.column_count();
        p.outs(&format!("{:<36} {n_col}\n", "Number of output columns:"));
        for i in 0..n_col {
            let name = stmt.column_names().get(i).cloned().unwrap_or_default();
            p.outs(&format!("{:<36} {name}\n", format!("Column {i} name:")));
            // (a NULL decltype prints as "(null)", as sqlite3_snprintf's %s does)
            let decl = stmt.column_decltype(i).unwrap_or_else(|| "(null)".to_owned());
            p.outs(&format!("{:<36} {decl}\n", format!("Column {i} declared type:")));
            #[cfg(feature = "column-metadata")]
            {
                // shell.c.in:3899-3907
                let db_name = stmt.column_database_name(i).unwrap_or_else(|| "(null)".to_owned());
                p.outs(&format!("{:<36} {db_name}\n", format!("Column {i} database name:")));
                let tbl_name = stmt.column_table_name(i).unwrap_or_else(|| "(null)".to_owned());
                p.outs(&format!("{:<36} {tbl_name}\n", format!("Column {i} table name:")));
                let orig_name = stmt.column_origin_name(i).unwrap_or_else(|| "(null)".to_owned());
                p.outs(&format!("{:<36} {orig_name}\n", format!("Column {i} origin name:")));
            }
        }
    }
    if let Some(stmt) = stmt.as_deref_mut()
        && p.m_stats & CLISTAT_VMSTEP != 0
    {
        let i_cur = stmt.stmt_status(4, b_reset);
        p.outs(&format!("VM-steps: {i_cur}\n"));
    }
    if p.m_stats & CLISTAT_MEM != 0 {
        display_stat_line(p, "Memory Used:", "%lld (max %lld) bytes");
        display_stat_line(p, "Number of Outstanding Allocations:", "%lld (max %lld)");
    }
    if p.m_stats & CLISTAT_XMEM != 0 {
        if p.has_flag(crate::SHFLG_PAGECACHE) {
            display_stat_line(p, "Number of Pcache Pages Used:", "%lld (max %lld) pages");
        }
        display_stat_line(p, "Number of Pcache Overflow Bytes:", "%lld (max %lld) bytes");
        display_stat_line(p, "Largest Allocation:", "%lld bytes");
        display_stat_line(p, "Largest Pcache Allocation:", "%lld bytes");
        if p.db.is_some() {
            let status = |p: &ShellState, op: i32, reset: bool| -> (i32, i32) {
                p.db().db_status64(op, reset).map_or((-1, -1), |(c, h)| (c as i32, h as i32))
            };
            if p.has_flag(crate::SHFLG_LOOKASIDE) {
                let (i_cur, i_hiwtr) = status(p, 0, b_reset);
                p.outs(&format!("Lookaside Slots Used:                {i_cur} (max {i_hiwtr})\n"));
                let (_, i_hiwtr) = status(p, 4, b_reset);
                p.outs(&format!("Successful lookaside attempts:       {i_hiwtr}\n"));
                let (_, i_hiwtr) = status(p, 5, b_reset);
                p.outs(&format!("Lookaside failures due to size:      {i_hiwtr}\n"));
                let (_, i_hiwtr) = status(p, 6, b_reset);
                p.outs(&format!("Lookaside failures due to OOM:       {i_hiwtr}\n"));
            }
            let (i_cur, _) = status(p, 1, b_reset);
            p.outs(&format!("Pager Heap Usage:                    {i_cur} bytes\n"));
            let (i_cur, _) = status(p, 7, true);
            p.outs(&format!("Page cache hits:                     {i_cur}\n"));
            let (i_cur, _) = status(p, 8, true);
            p.outs(&format!("Page cache misses:                   {i_cur}\n"));
            let i_cur64 = p.db().db_status64(13, false).map_or(-1, |(c, _)| c);
            let (i_cur, _) = status(p, 9, true);
            p.outs(&format!("Page cache writes:                   {i_cur}\n"));
            let (i_cur, _) = status(p, 12, true);
            p.outs(&format!("Page cache spills:                   {i_cur}\n"));
            p.outs(&format!("Temporary data spilled to disk:      {i_cur64}\n"));
            let _ = p.db().db_status64(13, true);
            let (i_cur, _) = status(p, 2, b_reset);
            p.outs(&format!("Schema Heap Usage:                   {i_cur} bytes\n"));
            let (i_cur, _) = status(p, 3, b_reset);
            p.outs(&format!("Statement Heap/Lookaside Usage:      {i_cur} bytes\n"));
            // shell.c.in:3841-3849 (trunk 0fe0bc3)
            let i_limit = p.db().limit(16, -1);
            if i_limit > 0 {
                let (_, i_hiwtr) = status(p, 14, b_reset);
                p.outs(&format!(
                    "Maximum Recursion Depth:             {i_hiwtr} (limit {i_limit})\n"
                ));
            }
        }
    }
    if let Some(stmt) = stmt.as_deref_mut()
        && p.m_stats & CLISTAT_STMT != 0
    {
        let i_cur = stmt.stmt_status(1, b_reset);
        p.outs(&format!("Fullscan Steps:                      {i_cur}\n"));
        let i_cur = stmt.stmt_status(2, b_reset);
        p.outs(&format!("Sort Operations:                     {i_cur}\n"));
        let i_cur = stmt.stmt_status(3, b_reset);
        p.outs(&format!("Autoindex Inserts:                   {i_cur}\n"));
        let i_hit = stmt.stmt_status(8, b_reset);
        let i_miss = stmt.stmt_status(7, b_reset);
        if i_hit != 0 || i_miss != 0 {
            p.outs(&format!("Bloom filter bypass taken:           {i_hit}/{}\n", i_hit + i_miss));
        }
        let i_cur = stmt.stmt_status(5, b_reset);
        p.outs(&format!("Reprepare operations:                {i_cur}\n"));
        let i_cur = stmt.stmt_status(6, b_reset);
        p.outs(&format!("Number of times run:                 {i_cur}\n"));
        let i_cur = stmt.stmt_status(99, b_reset);
        p.outs(&format!("Memory used by prepared stmt:        {i_cur}\n"));
    }
    if p.m_stats & CLISTAT_IO != 0 {
        display_linux_io_stats(p);
    }
}

/// `modeTitleDsply()`.
fn mode_title_dsply(p: &ShellState, b_all: bool) -> u64 {
    let pi = mode_info(p.mode.e_mode);
    let mut b_t = p.mode.spec.b_titles;
    let mut e_t = p.mode.spec.e_title;
    let b_h = pi.b_hdr;
    let e_h = pi.e_hdr;
    let mut v: u64 = 0x0133_0133_1122_0102;
    if b_h == 0 {
        return 0;
    }
    if e_t == 0 {
        e_t = e_h;
    }
    if b_t == 0 {
        b_t = b_h;
    }
    if e_t != e_h {
        v >>= 32;
    }
    if b_t != b_h {
        v >>= 16;
    }
    if b_t < 2 {
        v >>= 8;
    }
    if !b_all {
        v >>= 4;
    }
    v &= 3;
    if p.mode.spec.b_titles == QRF_ALWAYS {
        if v == 3 {
            v = 5;
        }
        if v == 2 {
            v = 3;
        }
    } else if v == 3 {
        v = 4;
    }
    v
}

/// `dotCmdMode()`.
fn dot_cmd_mode(p: &mut ShellState) -> i32 {
    let n_arg = p.dot.n_arg;
    let az = p.dot.az_arg.clone();
    let mut i_mode: i32 = -1;
    let mut chng = false;
    let mut b_all = false;
    let mut i = 1usize;
    macro_rules! need_arg {
        ($at:expr) => {
            if i + 1 >= n_arg {
                p.dot_cmd_error($at, Some("missing argument"), None);
                return 1;
            }
        };
    }
    while i < n_arg {
        let z_full = az[i].as_str();
        let z = if z_full.starts_with("--") {
            &z_full[1..]
        } else {
            z_full
        };
        let e_mode = if !z.starts_with('-') && i_mode < 0 {
            p.mode_find(&az[i])
        } else {
            -1
        };
        if !z.starts_with('-') && i_mode < 0 && e_mode >= 0 && e_mode != i32::from(MODE_WWW) {
            i_mode = i as i32;
            p.mode_change(e_mode as u8);
            if i + 1 < n_arg && !az[i + 1].starts_with('-') {
                i += 1;
                p.mode.spec.z_table_name = Some(az[i].clone());
            }
            chng = true;
        } else if option_match(z, "align") {
            need_arg!(i);
            i += 1;
            let z_align = az[i].as_bytes();
            let n_align = z_align.len() & 0x3fff;
            let mut n_err = 0;
            let mut a = Vec::with_capacity(n_align);
            for &ch in &z_align[..n_align] {
                a.push(match ch {
                    b'l' | b'L' => QRF_ALIGN_LEFT,
                    b'c' | b'C' => QRF_ALIGN_CENTER,
                    b'r' | b'R' => QRF_ALIGN_RIGHT,
                    _ => {
                        n_err += 1;
                        0
                    }
                });
            }
            p.mode.spec.a_align = a;
            chng = true;
            if n_err != 0 {
                p.dot_cmd_error(
                    i,
                    Some("bad alignment string"),
                    Some("Should contain only characters L, C, and R."),
                );
                return 1;
            }
        } else if z == "-blob" || z == "-blob-quote" {
            i += 1;
            if i >= n_arg {
                p.dot_cmd_error(i - 1, Some("missing argument"), None);
                return 1;
            }
            match pick_str(
                &az[i],
                &["auto", "text", "sql", "hex", "tcl", "json", "size"],
            ) {
                Ok(k) => p.mode.spec.e_blob = k as u8,
                Err(e) => p.dot_cmd_error(i, Some("unknown blob format"), Some(&e)),
            }
            chng = true;
        } else if option_match(z, "border") {
            i += 1;
            if i >= n_arg {
                p.dot_cmd_error(i - 1, Some("missing argument"), None);
                return 1;
            }
            match pick_str(&az[i], &["auto", "off", "on"]) {
                Ok(k) => p.mode.spec.b_border = k as u8 & 3,
                Err(e) => p.dot_cmd_error(i, Some("unknown border"), Some(&e)),
            }
            chng = true;
        } else if let Ok(k) = pick_str(
            z,
            &["-charlimit", "-linelimit", "-titlelimit", "-multiinsert"],
        ) {
            need_arg!(i);
            i += 1;
            let w = integer_value(&az[i]);
            match k {
                0 => p.mode.spec.n_char_limit = crate::mode_clamp32(w),
                1 => p.mode.spec.n_line_limit = crate::mode_clamp16(w),
                2 => p.mode.spec.n_title_limit = crate::mode_clamp16(w),
                _ => p.mode.spec.n_multi_insert = crate::mode_clamp32(w) as u32,
            }
            chng = true;
        } else if let Ok(k) = pick_str(z, &["-tablename", "-rowsep", "-colsep", "-null"]) {
            need_arg!(i);
            i += 1;
            let v = Some(az[i].clone());
            match k {
                0 => p.mode.spec.z_table_name = v,
                1 => p.mode.spec.z_row_sep = v,
                2 => p.mode.spec.z_column_sep = v,
                _ => p.mode.spec.z_null = v,
            }
            chng = true;
        } else if option_match(z, "escape") {
            i += 1;
            if i >= n_arg {
                p.dot_cmd_error(i - 1, Some("missing argument"), None);
                return 1;
            }
            match pick_str(&az[i], &["auto", "off", "ascii", "symbol"]) {
                Ok(k) => p.mode.spec.e_esc = k as u8,
                Err(e) => {
                    p.dot_cmd_error(i, Some("unknown escape type"), Some(&e));
                    return 1;
                }
            }
            chng = true;
        } else if option_match(z, "limits") {
            i += 1;
            if i >= n_arg {
                p.dot_cmd_error(i - 1, Some("missing argument"), None);
                return 1;
            }
            if p.mode_set_limit(Some(&az[i])) {
                p.dot_cmd_error(
                    i,
                    Some("bad argument"),
                    Some("Should be \"on\" or \"off\" or \"L,C,T\" where L, C, and T are unsigned integers"),
                );
                return 1;
            }
            chng = true;
        } else if option_match(z, "list") {
            let mut s = String::from("available modes:");
            for (ii, m) in A_MODE_INFO.iter().enumerate() {
                if ii == usize::from(MODE_WWW) {
                    continue;
                }
                s.push(' ');
                s.push_str(m.name);
            }
            for m in &p.saved_modes {
                s.push(' ');
                s.push_str(&m.0);
            }
            s.push_str(" batch tty\n");
            p.outs(&s);
            chng = true;
        } else if option_match(z, "once") {
            if p.n_pop_mode == 0 {
                p.mode_push();
                p.n_pop_mode = 1;
            }
        } else if option_match(z, "noquote") {
            p.mode.spec.e_text = QRF_TEXT_PLAIN;
            p.mode.spec.e_blob = QRF_BLOB_AUTO;
            chng = true;
        } else if option_match(z, "quote") {
            // The argument to --quote is optional.  A quoting keyword always belongs to
            // --quote, even when it is also the name of a mode.  Any other word is an error,
            // unless it is an option or a mode name that can be processed on its own.
            const QUOTE_WORDS: [&str; 12] =
                ["off", "on", "sql", "csv", "html", "tcl", "json", "relaxed", "no", "yes", "0", "1"];
            let z_q = if i + 1 < n_arg { Some(az[i + 1].clone()) } else { None };
            let kw = z_q.as_deref().and_then(|q| QUOTE_WORDS.iter().position(|w| *w == q));
            let mut k: usize;
            if let Some(kk) = kw {
                i += 1;
                k = kk;
                if k >= 8 {
                    k &= 1; // "no","0" = off. "yes","1" = on
                }
            } else if let Some(q) = z_q.as_deref()
                && !q.starts_with('-')
                && (i_mode > 0 || p.mode_find(q) < 0)
            {
                let e = pick_str(q, &["off", "on", "sql", "csv", "html", "tcl", "json", "relaxed"])
                    .err()
                    .unwrap_or_default();
                p.dot_cmd_error(i + 1, Some("unknown"), Some(&e));
                return 1;
            } else {
                k = 1; // (Legacy) A --quote with no argument turns quoting on
            }
            match k {
                1 => {
                    p.mode.spec.z_null = Some("NULL".to_owned());
                    p.mode.spec.e_text = QRF_TEXT_SQL;
                }
                2 => p.mode.spec.e_text = QRF_TEXT_SQL,
                3 => p.mode.spec.e_text = QRF_TEXT_CSV,
                4 => p.mode.spec.e_text = QRF_TEXT_HTML,
                5 => p.mode.spec.e_text = QRF_TEXT_TCL,
                6 => p.mode.spec.e_text = QRF_TEXT_JSON,
                7 => p.mode.spec.e_text = QRF_TEXT_RELAXED,
                _ => p.mode.spec.e_text = QRF_TEXT_PLAIN,
            }
            chng = true;
        } else if option_match(z, "ifmt") || option_match(z, "fpfmt") {
            let is_i = option_match(z, "ifmt");
            need_arg!(i);
            i += 1;
            let want = if is_i { 1 } else { 2 };
            let v = if az[i].is_empty() || az[i] == "auto" {
                None
            } else if qrf::qrf_ckformat(&az[i]) != want {
                p.dot_cmd_error(
                    i,
                    Some(if is_i {
                        "not a valid integer format"
                    } else {
                        "not a valid floating-point format"
                    }),
                    None,
                );
                return 1;
            } else {
                Some(az[i].clone())
            };
            if is_i {
                p.mode.spec.z_ifmt = v;
            } else {
                p.mode.spec.z_fpfmt = v;
            }
            chng = true;
        } else if option_match(z, "reset") {
            let saved = p.mode.e_mode; // Don't change the mode
            let saved_echo = p.mode.m_flags & MFLG_ECHO; // Don't reset --echo
            p.mode_free(); // Reset everything else
            p.mode_change(saved);
            p.mode.m_flags = saved_echo;
            chng = true;
        } else if option_match(z, "rowcount") {
            need_arg!(i);
            i += 1;
            p.mode.spec.b_row_count = if boolean_value(&az[i]) != 0 {
                QRF_YES
            } else {
                QRF_NO
            };
            chng = true;
        } else if option_match(z, "screenwidth") || option_match(z, "sw") {
            i += 1;
            if i >= n_arg {
                p.dot_cmd_error(i - 1, Some("missing argument"), None);
                return 1;
            }
            match az[i].as_str() {
                "off" => {
                    p.mode.b_auto_screen_width = false;
                    p.mode.spec.n_screen_width = 0;
                }
                "auto" => p.mode.b_auto_screen_width = true,
                other => {
                    let w = integer_value(other).clamp(0, QRF_MAX_WIDTH);
                    p.mode.b_auto_screen_width = false;
                    p.mode.spec.n_screen_width = w as i16;
                }
            }
            chng = true;
        } else if option_match(z, "tag") {
            need_arg!(i);
            i += 1;
            if az[i].is_empty() || az[i].starts_with('-') {
                p.dot_cmd_error(i, Some("invalid mode tag"), None);
                return 1;
            }
            if p.mode_find(&az[i]) >= 0 {
                p.dot_cmd_error(i, Some("mode already exists"), None);
                return 1;
            }
            if p.saved_modes.len() >= MODE_N_USER {
                p.dot_cmd_error(i - 1, Some("cannot add more modes"), None);
                return 1;
            }
            p.saved_modes.push((az[i].clone(), p.mode.clone()));
            chng = true;
        } else if option_match(z, "textjsonb") {
            need_arg!(i);
            i += 1;
            p.mode.spec.b_text_jsonb = if boolean_value(&az[i]) != 0 {
                QRF_YES
            } else {
                QRF_NO
            };
            chng = true;
        } else if option_match(z, "titles") || option_match(z, "title") {
            need_arg!(i);
            i += 1;
            let k = match pick_str(
                &az[i],
                &[
                    "off", "on", "always", "auto", "plain", "sql", "csv", "html", "tcl", "json",
                ],
            ) {
                Ok(k) => k,
                Err(e) => {
                    p.dot_cmd_error(i, Some("bad --titles value"), Some(&e));
                    return 1;
                }
            };
            p.mode.m_flags &= !MFLG_HDR;
            if k <= 2 {
                p.mode.spec.b_titles = QRF_NO + k as u8;
            } else if k == 3 {
                p.mode.spec.e_title = mode_info(p.mode.e_mode).e_hdr;
                p.mode.spec.b_titles = mode_info(p.mode.e_mode).b_hdr;
            } else {
                p.mode.spec.e_title = (k - 4) as u8 + QRF_TEXT_PLAIN;
                if p.mode.spec.b_titles == QRF_NO {
                    p.mode.spec.b_titles = QRF_ALWAYS;
                }
            }
            chng = true;
        } else if option_match(z, "widths") || option_match(z, "width") {
            need_arg!(i);
            i += 1;
            let zw = az[i].as_bytes();
            let at = |k: usize| zw.get(k).copied().unwrap_or(0);
            let mut pos = 0usize;
            let mut a_width: Vec<i16> = Vec::new();
            while is_space(at(pos)) {
                pos += 1;
            }
            while at(pos) != 0 {
                let mut w: i64 = 0;
                let mut n_digit = 0;
                let mut k = usize::from(at(pos) == b'-' && at(pos + 1).is_ascii_digit());
                while at(pos + k).is_ascii_digit() {
                    w = w * 10 + i64::from(at(pos + k) - b'0');
                    if w > QRF_MAX_WIDTH {
                        p.dot_cmd_error(
                            i + 1,
                            Some("width too big"),
                            Some(&format!("Maximum column width is {QRF_MAX_WIDTH}")),
                        );
                        return 1;
                    }
                    n_digit += 1;
                    k += 1;
                }
                if n_digit == 0 {
                    p.dot_cmd_error(
                        i + 1,
                        Some("syntax error"),
                        Some("should be a comma-separated list if integers"),
                    );
                    return 1;
                }
                if at(pos) == b'-' {
                    w = -w;
                }
                a_width.push(w as i16);
                pos += k;
                if at(pos) == b',' {
                    pos += 1;
                }
                while is_space(at(pos)) {
                    pos += 1;
                }
            }
            p.mode.spec.a_width = a_width;
            chng = true;
        } else if option_match(z, "wrap") {
            need_arg!(i);
            i += 1;
            let w =
                (integer_value(&az[i]) as i32).clamp(-(QRF_MAX_WIDTH as i32), QRF_MAX_WIDTH as i32);
            p.mode.spec.n_wrap = w as i16;
            chng = true;
        } else if option_match(z, "ww") {
            p.mode.spec.b_word_wrap = QRF_YES;
            chng = true;
        } else if option_match(z, "wordwrap") {
            need_arg!(i);
            i += 1;
            p.mode.spec.b_word_wrap = if boolean_value(&az[i]) as u8 != 0 {
                QRF_YES
            } else {
                QRF_NO
            };
            chng = true;
        } else if option_match(z, "v") || option_match(z, "verbose") {
            b_all = true;
        } else if z.starts_with('-') {
            p.dot_cmd_error(
                i,
                Some("bad option"),
                Some("Use \".help .mode\" for more info"),
            );
            return 1;
        } else {
            p.dot_cmd_error(
                i,
                Some(if i_mode > 0 {
                    "bad argument"
                } else {
                    "unknown mode"
                }),
                Some("Use \".help .mode\" for more info"),
            );
            return 1;
        }
        i += 1;
    }
    if !chng || b_all {
        let pi = mode_info(p.mode.e_mode);
        let sp = &p.mode.spec;
        let mut d = String::new();
        if p.n_pop_mode != 0 {
            d.push_str("--once ");
        }
        d.push_str(pi.name);
        if b_all || (!sp.a_align.is_empty() && pi.e_cx == 2) {
            d.push_str(" --align \"");
            for a in &sp.a_align {
                d.push(b"LLCR"[usize::from(a & 3)] as char);
            }
            d.push('"');
        }
        if b_all || (sp.b_border == QRF_NO) != (pi.m_flg & 1 != 0) {
            d.push_str(&format!(
                " --border {}",
                if sp.b_border == QRF_NO { "off" } else { "on" }
            ));
        }
        if b_all || sp.e_blob != QRF_BLOB_AUTO {
            const BQ: [&str; 7] = ["auto", "text", "sql", "hex", "tcl", "json", "size"];
            d.push_str(&format!(
                " --blob-quote {}",
                BQ[usize::from(sp.e_blob).min(6)]
            ));
        }
        let colsep = sp.z_column_sep.as_deref();
        let z_setting = A_MODE_STR[usize::from(pi.e_csep)];
        if b_all || z_setting.is_some_and(|s| Some(s) != colsep) {
            d.push_str(" --colsep ");
            d.push_str(&c_string(colsep.unwrap_or("")));
        }
        if b_all || sp.e_esc != QRF_AUTO {
            d.push_str(&format!(
                " --escape {}",
                QRF_ESC_NAMES[usize::from(sp.e_esc).min(3)]
            ));
        }
        if b_all || sp.z_fpfmt.is_some() {
            d.push_str(&format!(
                " --fpfmt {}",
                sp.z_fpfmt.as_deref().unwrap_or("auto")
            ));
        }
        if b_all || sp.z_ifmt.is_some() {
            d.push_str(&format!(
                " --ifmt {}",
                sp.z_ifmt.as_deref().unwrap_or("auto")
            ));
        }
        if b_all
            || (sp.n_line_limit > 0 && pi.e_cx > 0)
            || sp.n_char_limit > 0
            || (sp.n_title_limit > 0 && pi.e_cx > 0)
        {
            if sp.n_line_limit == 0 && sp.n_char_limit == 0 && sp.n_title_limit == 0 {
                d.push_str(" --limits off");
            } else if sp.n_line_limit == DFLT_LINE_LIMIT
                && sp.n_char_limit == DFLT_CHAR_LIMIT
                && sp.n_title_limit == DFLT_TITLE_LIMIT
            {
                d.push_str(" --limits on");
            } else {
                d.push_str(&format!(
                    " --limits {},{},{}",
                    sp.n_line_limit, sp.n_char_limit, sp.n_title_limit
                ));
            }
        }
        if b_all || (sp.n_multi_insert != 0 && sp.e_style == QRF_STYLE_INSERT) {
            d.push_str(&format!(" --multiinsert {}", sp.n_multi_insert));
        }
        let z_setting = A_MODE_STR[usize::from(pi.e_null)];
        if b_all || z_setting.is_some_and(|s| Some(s) != sp.z_null.as_deref()) {
            d.push_str(" --null ");
            d.push_str(&c_string(sp.z_null.as_deref().unwrap_or("")));
        }
        if b_all || (pi.e_text != sp.e_text && (pi.e_text > 1 || sp.e_text > 1)) {
            d.push_str(&format!(
                " --quote {}",
                QRF_QUOTE_NAMES[usize::from(sp.e_text).min(7)]
            ));
        }
        if b_all || ((sp.b_row_count == QRF_YES) != (pi.m_flg & 4 != 0)) {
            d.push_str(&format!(
                " --rowcount {}",
                if sp.b_row_count == QRF_YES {
                    "on"
                } else {
                    "off"
                }
            ));
        }
        let z_setting = A_MODE_STR[usize::from(pi.e_rsep)];
        if b_all || z_setting.is_some_and(|s| Some(s) != sp.z_row_sep.as_deref()) {
            d.push_str(" --rowsep ");
            d.push_str(&c_string(sp.z_row_sep.as_deref().unwrap_or("")));
        }
        if b_all || (pi.e_cx != 0 && (sp.n_screen_width > 0 || p.mode.b_auto_screen_width)) {
            if p.mode.b_auto_screen_width {
                d.push_str(" --sw auto");
            } else {
                d.push_str(&format!(" --sw {}", sp.n_screen_width));
            }
        }
        if b_all || p.mode.e_mode == MODE_INSERT {
            d.push_str(" --tablename ");
            d.push_str(&c_string(sp.z_table_name.as_deref().unwrap_or("")));
        }
        if b_all || sp.b_text_jsonb != 0 {
            d.push_str(&format!(
                " --textjsonb {}",
                if sp.b_text_jsonb == QRF_YES {
                    "on"
                } else {
                    "off"
                }
            ));
        }
        let k = mode_title_dsply(p, b_all);
        if k == 1 {
            d.push_str(" --titles off");
        } else if k == 2 {
            d.push_str(" --titles on");
        } else if k == 3 {
            d.push_str(" --titles always");
        } else if k >= 4 {
            const TT: [&str; 6] = ["plain", "sql", "csv", "html", "tcl", "json"];
            d.push_str(&format!(
                " --titles {}",
                TT[usize::from(sp.e_title.max(1) - 1).min(5)]
            ));
            if k == 5 {
                d.push_str(" --titles always");
            }
        }
        if !sp.a_width.is_empty() && (b_all || pi.e_cx == 2) {
            let mut sep = " --widths ";
            for w in &sp.a_width {
                d.push_str(&format!("{sep}{w}"));
                sep = ",";
            }
        } else if b_all {
            d.push_str(" --widths \"\"");
        }
        if b_all || (pi.e_cx > 0 && sp.b_word_wrap != 0) {
            if b_all {
                d.push_str(&format!(
                    " --wordwrap {}",
                    if sp.b_word_wrap == QRF_YES {
                        "on"
                    } else {
                        "off"
                    }
                ));
            }
            if sp.n_wrap != 0 {
                d.push_str(&format!(" --wrap {}", sp.n_wrap));
            }
            if !b_all {
                d.push_str(" --ww");
            }
        }
        p.outs(&format!(".mode {d}\n"));
        let _ = p.out().flush();
    }
    0
}

/// `output_file_open()` for a plain file name.
fn open_out_file(z_file: &str) -> Option<std::fs::File> {
    match std::fs::File::create(z_file) {
        Ok(f) => Some(f),
        Err(_) => {
            ceprintln!("Error: cannot open \"{z_file}\"");
            None
        }
    }
}

/// `dotCmdOutput()` (`.output`, `.once`; the `-e`/`-w`/`-x` variants that launch other
/// programs are not available).
fn dot_cmd_output(p: &mut ShellState) -> i32 {
    let n_arg = p.dot.n_arg;
    let az = p.dot.az_arg.clone();
    let c = az[0].as_bytes()[0];
    let n = az[0].len();
    if p.fail_if_safe_mode(&format!("cannot run .{} in safe mode", az[0])) {
        return 1;
    }
    let mut b_once = 0;
    if c == b'e' || c == b'w' {
        ceprintln!("Error: .{} is not supported by this shell", az[0]);
        return 1;
    } else if n >= 2 && pfx(&az[0], "once") {
        b_once = 1;
    }
    let mut z_file: Option<String> = None;
    let mut b_keep = false;
    let mut bom = false;
    let mut i = 1usize;
    while i < n_arg {
        let z_full = az[i].as_str();
        if z_full.starts_with('-') {
            let z = if z_full.starts_with("--") {
                &z_full[1..]
            } else {
                z_full
            };
            if z == "-bom" {
                bom = true;
            } else if z == "-plain" {
            } else if c == b'o' && matches!(z, "-e" | "-w" | "-x") {
                ceprintln!("Error: .{} {z} is not supported by this shell", az[0]);
                return 1;
            } else if z == "-show" {
                // (sqlite3_fprintf(stdout): not captured)
                if let Some(b) = crate::capture_value() {
                    let _ = p.stdout.write_all(&b);
                }
            } else if z == "-keep" {
                b_keep = true;
            } else if option_match(z, "error-prefix") {
                if i + 1 >= n_arg {
                    p.dot_cmd_error(i, Some("missing argument"), None);
                    return 1;
                }
                i += 1;
                p.z_err_prefix = if az[i].is_empty() {
                    None
                } else {
                    Some(az[i].clone())
                };
            } else {
                p.dot_cmd_error(i, Some("unknown option"), None);
                return 1;
            }
        } else if z_file.is_none() {
            if b_keep {
                p.dot_cmd_error(i, Some("incompatible with prior options"), None);
                return 1;
            }
            if z_full == "memory" && b_once != 0 {
                p.dot_cmd_error(0, Some("cannot redirect to \"memory\""), None);
                return 1;
            }
            let mut f = if z_full == "off" {
                "/dev/null".to_owned()
            } else {
                z_full.to_owned()
            };
            if f.starts_with('|') {
                while i + 1 < n_arg {
                    i += 1;
                    f.push(' ');
                    f.push_str(&az[i]);
                }
                z_file = Some(f);
                break;
            }
            z_file = Some(f);
        } else {
            p.dot_cmd_error(i, Some("surplus argument"), None);
            return 1;
        }
        i += 1;
    }
    if z_file.is_none() && !b_keep {
        z_file = Some("stdout".to_owned());
    }
    p.n_pop_output = if b_once != 0 { 2 } else { 0 };
    if !b_keep {
        p.output_reset();
    }
    let Some(z_file) = z_file else { return 0 };
    if z_file == "memory" {
        crate::capture_begin();
        return 0;
    }
    if let Some(cmd) = z_file.strip_prefix('|') {
        match Command::new("/bin/sh")
            .arg("-c")
            .arg(cmd)
            .stdin(Stdio::piped())
            .spawn()
        {
            Ok(mut child) => {
                let _ = p.stdout.flush();
                let stdin = child.stdin.take();
                p.pipe_out = stdin.map(|s| StdioBuf::new(s, 4096));
                p.redirect = Some(Redirect::Pipe(child));
                p.sync_out_sink();
                if bom {
                    p.out_bytes(b"\xef\xbb\xbf");
                }
                p.outfile = z_file.clone();
            }
            Err(_) => {
                ceprintln!("Error: cannot open pipe \"{cmd}\"");
                return 1;
            }
        }
    } else if z_file == "stdout" {
        if bom {
            p.out_bytes(b"\xef\xbb\xbf");
        }
        p.outfile = z_file;
    } else if z_file == "stderr" {
        // (Standard error as the output channel: not buffered separately here.)
        p.outfile = z_file;
    } else if p.b_safe_mode {
        return 1;
    } else {
        match open_out_file(&z_file) {
            None => {
                ceprintln!("Error: cannot write to \"{z_file}\"");
                return 1;
            }
            Some(f) => {
                p.redirect = Some(Redirect::File(crate::StdioBuf::new(f, 4096)));
                p.sync_out_sink();
                if bom {
                    p.out_bytes(b"\xef\xbb\xbf");
                }
                p.outfile = z_file;
            }
        }
    }
    0
}

/// `tableColumnList()`: `(rowid name to preserve, column names)`.
fn table_column_list(p: &ShellState, z_tab: &str) -> Option<(Option<&'static str>, Vec<String>)> {
    let db = p.db();
    let rows = query_text(db, &format!("PRAGMA table_info={}", sql_q(z_tab))).ok()?;
    let mut cols = Vec::new();
    let mut n_pk = 0;
    let mut is_ipk = false;
    for r in &rows {
        cols.push(r.get(1).cloned().flatten().unwrap_or_default());
        let pk = r
            .get(5)
            .cloned()
            .flatten()
            .and_then(|x| x.parse::<i64>().ok())
            .unwrap_or(0);
        if pk != 0 {
            n_pk += 1;
            is_ipk = n_pk == 1
                && r.get(2)
                    .cloned()
                    .flatten()
                    .unwrap_or_default()
                    .eq_ignore_ascii_case("INTEGER");
        }
    }
    if cols.is_empty() {
        return None;
    }
    let mut preserve = p.has_flag(SHFLG_PRESERVE_ROWID);
    if preserve && is_ipk {
        let sql = format!(
            "SELECT 1 FROM pragma_index_list({}) WHERE origin='pk'",
            sql_q(z_tab)
        );
        match db.query_row(&sql, &[]) {
            Ok(r) => preserve = r.is_some(),
            Err(_) => return None,
        }
    }
    let mut rowid = None;
    if preserve {
        for cand in ["rowid", "_rowid_", "oid"] {
            if !cols.iter().any(|c| c.eq_ignore_ascii_case(cand)) {
                let probe = format!("SELECT {cand} FROM {} LIMIT 0", sql_w(z_tab));
                if db.prepare(&probe).map(|s| s.finalize()).is_ok() {
                    rowid = Some(cand);
                }
                break;
            }
        }
    }
    Some((rowid, cols))
}

/// `shellSafeCommentText()` (shell.c.in:3499): the text with control characters changed to
/// spaces and any end-of-comment sequence broken up, so that text taken from an untrusted
/// database cannot terminate a comment and inject SQL or a dot-command into the output.
fn shell_safe_comment_text(z: &str) -> String {
    let mut out: Vec<u8> = z.as_bytes().to_vec();
    for i in 0..out.len() {
        let c = out[i];
        if c < b' ' || c == 0x7f {
            out[i] = b' ';
        } else if c == b'/' && i > 0 && out[i - 1] == b'*' {
            out[i] = b' ';
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `toggleSelectOrder()` (shell.c.in:4471).
fn toggle_select_order(p: &mut ShellState) {
    let setting = db_int(p.db(), "PRAGMA reverse_unordered_selects");
    let _ = p.db().execute_batch(&format!("PRAGMA reverse_unordered_selects({})", i32::from(setting == 0)));
}

/// `dump_callback()`.
fn dump_callback(p: &mut ShellState, z_table: &str, z_type: &str, z_sql: &str) {
    let data_only = p.has_flag(SHFLG_DUMP_DATA_ONLY);
    let no_sys = p.has_flag(SHFLG_DUMP_NO_SYS);
    if z_table == "sqlite_sequence" && !no_sys {
        if db_int(p.db(), "SELECT count(*) FROM sqlite_sequence") > 0 {
            if !p.writable_schema {
                p.outs("PRAGMA writable_schema=ON;\n");
                p.writable_schema = true;
            }
            p.outs("CREATE TABLE IF NOT EXISTS sqlite_sequence(name,seq);\nDELETE FROM sqlite_sequence;\n");
        }
    } else if sqliters::vdbe::sqlite_glob_match("sqlite_stat?", z_table) && !no_sys {
        if !data_only {
            p.outs("ANALYZE sqlite_schema;\n");
        }
    } else if z_table.starts_with("sqlite_") {
        return;
    } else if data_only {
    } else if z_sql.starts_with("CREATE VIRTUAL TABLE") {
        if !p.writable_schema {
            p.outs("PRAGMA writable_schema=ON;\n");
            p.writable_schema = true;
        }
        let q = |s: &str| s.replace('\'', "''");
        p.outs(&format!(
            "INSERT INTO sqlite_schema(type,name,tbl_name,rootpage,sql)VALUES('table','{}','{}',0,'{}');\n",
            q(z_table),
            q(z_table),
            q(z_sql)
        ));
        return;
    } else {
        print_schema_line(p, z_sql, ";\n");
    }
    if z_type == "table" {
        let Some((rowid, cols)) = table_column_list(p, z_table) else {
            p.n_err += 1;
            return;
        };
        let mut s_select = String::from("SELECT ");
        if let Some(r) = rowid {
            s_select.push_str(r);
            s_select.push_str(" AS ");
            s_select.push_str(r);
            s_select.push(',');
        }
        for (i, c) in cols.iter().enumerate() {
            append_text(&mut s_select, c, quote_char(c));
            if i + 1 < cols.len() {
                s_select.push(',');
            }
        }
        s_select.push_str(" FROM ");
        append_text(&mut s_select, z_table, quote_char(z_table));
        let saved = p.mode.clone();
        p.mode.spec.z_table_name = Some(z_table.to_owned());
        p.mode.e_mode = MODE_INSERT;
        p.mode.spec.e_text = QRF_TEXT_SQL;
        p.mode.spec.e_blob = QRF_BLOB_SQL;
        p.mode.spec.b_titles = QRF_NO;
        p.mode.spec.n_char_limit = 0;
        // .dump is not affected by mode settings like --fpfmt, --ifmt, or --textjsonb
        p.mode.spec.b_text_jsonb = QRF_NO;
        p.mode.spec.z_ifmt = None;
        p.mode.spec.z_fpfmt = None;
        let rc = shell_exec(p, &s_select);
        if let Err(e) = &rc
            && (e.err.code as i32 & 0xff) == 11
        {
            p.outs("/****** CORRUPTION ERROR *******/\n");
            toggle_select_order(p);
            let _ = shell_exec(p, &s_select);
            toggle_select_order(p);
        }
        p.mode = saved;
        if rc.is_err() {
            p.n_err += 1;
        }
    }
}

/// `.dump`.
fn dot_cmd_dump(p: &mut ShellState) -> i32 {
    let n_arg = p.dot.n_arg;
    let az = p.dot.az_arg.clone();
    let saved_flags = p.shell_flgs;
    let mut b_unsafe = false;
    p.shell_flgs &= !(SHFLG_PRESERVE_ROWID | SHFLG_DUMP_DATA_ONLY | SHFLG_DUMP_NO_SYS);
    let mut z_like: Option<String> = None;
    for i in 1..n_arg {
        if az[i].starts_with('-') {
            let mut z = &az[i][1..];
            if let Some(r) = z.strip_prefix('-') {
                z = r;
            }
            match z {
                "preserve-rowids" => p.shell_flgs |= SHFLG_PRESERVE_ROWID,
                "data-only" => p.shell_flgs |= SHFLG_DUMP_DATA_ONLY,
                "nosys" => p.shell_flgs |= SHFLG_DUMP_NO_SYS,
                "unsafe" => b_unsafe = true,
                _ => {
                    p.dot_cmd_error(i, Some("unknown option"), None);
                    return 1;
                }
            }
        } else {
            let a = sql_q(&az[i]);
            let expr = format!(
                "name LIKE {a} ESCAPE '\\' OR EXISTS (  SELECT 1 FROM sqlite_schema WHERE     name LIKE {a} ESCAPE '\\' AND    sql LIKE 'CREATE VIRTUAL TABLE%' AND    substr(o.name, 1, length(name)+1) == (name||'_'))"
            );
            z_like = Some(match z_like {
                Some(prev) => format!("{prev} OR {expr}"),
                None => expr,
            });
        }
    }
    if !p.open_db(false) {
        return 1;
    }
    let saved_mode = p.mode.clone();
    let data_only = p.has_flag(SHFLG_DUMP_DATA_ONLY);
    if !data_only {
        // outputDumpWarning() (shell.c.in:11471, trunk 3174078: skipped for --data-only)
        let sql = format!(
            "SELECT 1 FROM sqlite_schema o WHERE sql LIKE 'CREATE VIRTUAL TABLE%' AND ({})",
            z_like.as_deref().unwrap_or("true")
        );
        match p.db().query_row(&sql, &[]) {
            Ok(Some(_)) => {
                p.outs(
                    "/* WARNING: Script requires that SQLITE_DBCONFIG_DEFENSIVE be disabled */\n",
                );
            }
            Ok(None) => {}
            // shellPrepare()
            Err(e) => ceprintln!("sql error: {} ({})", e.message, e.code as i32),
        }
        p.outs("PRAGMA foreign_keys=OFF;\n");
        p.outs("BEGIN TRANSACTION;\n");
    }
    p.writable_schema = false;
    p.mode.spec.b_titles = QRF_NO;
    if b_unsafe {
        p.shell_flgs |= SHFLG_SCHEMA_UNSAFE;
        p.schema_unsafe.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let unsafe_ok = p.has_flag(SHFLG_SCHEMA_UNSAFE);
    let _ = p
        .db()
        .execute_batch("SAVEPOINT dump; PRAGMA writable_schema=ON");
    p.n_err = 0;
    let mut z_like = z_like.unwrap_or_else(|| "true".to_owned());
    if data_only {
        // shell.c.in:11489 (trunk 3174078): omit shadow tables for --data-only.
        z_like = format!(
            "({z_like}) AND name NOT IN (SELECT name FROM pragma_table_list WHERE schema='main' AND type='shadow')"
        );
    }
    let sql = format!(
        "SELECT name, type, sql FROM sqlite_schema AS o WHERE ({z_like}) AND type=='table'  AND sql NOT NULL ORDER BY tbl_name='sqlite_sequence', rowid"
    );
    // run_schema_dump_query(): on SQLITE_CORRUPT the query is run again with "ORDER BY
    // rowid DESC" appended
    let run = |p: &mut ShellState, q: &str| -> Result<(), sqliters::SqliteError> {
        for r in query_text(p.db(), q)? {
            let (Some(name), Some(ty), Some(sq)) = (
                r.first().cloned().flatten(),
                r.get(1).cloned().flatten(),
                r.get(2).cloned().flatten(),
            ) else {
                continue;
            };
            let sq = shell_complete_sql(&sq, 8, unsafe_ok);
            dump_callback(p, &name, &ty, &sq);
        }
        Ok(())
    };
    if let Err(e) = run(p, &sql)
        && e.code as i32 == 11
    {
        p.outs("/****** CORRUPTION ERROR *******/\n");
        p.outs(&format!("/****** {} ******/\n", shell_safe_comment_text(&e.message)));
        if let Err(e2) = run(p, &format!("{sql} ORDER BY rowid DESC")) {
            p.outs(&format!("/****** ERROR: {} ******/\n", shell_safe_comment_text(&e2.message)));
        }
    }
    if !data_only {
        let sql = format!(
            "SELECT sql FROM sqlite_schema AS o WHERE ({z_like}) AND sql NOT NULL  AND type IN ('index','trigger','view') ORDER BY type COLLATE NOCASE DESC"
        );
        // run_table_dump_query()
        match query_text(p.db(), &sql) {
            Ok(rows) => {
                for r in rows {
                    let z = shell_complete_sql(
                        &r.first().cloned().flatten().unwrap_or_default(),
                        8,
                        unsafe_ok,
                    );
                    p.outs(&z);
                    if z.contains("--") {
                        p.outs("\n;\n");
                    } else {
                        p.outs(";\n");
                    }
                }
            }
            Err(e) => {
                let rc = e.code as i32;
                p.outs(&format!("/**** ERROR: ({rc}) {} *****/\n", shell_safe_comment_text(&e.message)));
                if (rc & 0xff) != 11 {
                    p.n_err += 1;
                }
            }
        }
    }
    if p.writable_schema {
        p.outs("PRAGMA writable_schema=OFF;\n");
        p.writable_schema = false;
    }
    let _ = p.db().execute_batch("PRAGMA writable_schema=OFF;");
    let _ = p.db().execute_batch("RELEASE dump;");
    if !data_only {
        p.outs(if p.n_err != 0 {
            ";\nROLLBACK; -- due to errors\n"
        } else {
            "COMMIT;\n"
        });
    }
    p.shell_flgs = saved_flags;
    p.schema_unsafe.store(p.has_flag(SHFLG_SCHEMA_UNSAFE), std::sync::atomic::Ordering::Relaxed);
    p.mode = saved_mode;
    i32::from(p.n_err > 0)
}

/// One row of the union that `.schema` builds over all attached databases.
struct SchemaRow {
    sql: Option<String>,
    tbl_name: String,
    name: String,
    rowid: f64,
    /// a module row's rowid column (its name: text sorts after every number)
    rowid_text: Option<String>,
    snum: i32,
    sname: String,
}

/// `.schema`.
fn dot_cmd_schema(p: &mut ShellState) -> i32 {
    let n_arg = p.dot.n_arg;
    let az = p.dot.az_arg.clone();
    if !p.open_db(false) {
        return 1;
    }
    let mut z_name: Option<String> = None;
    let mut b_debug = false;
    let mut b_no_sys = false;
    let mut b_indent = 0;
    let mut b_unsafe = false;
    for a in az.iter().take(n_arg).skip(1) {
        if option_match(a, "indent") {
            b_indent = 1;
        } else if option_match(a, "debug") {
            b_debug = true;
        } else if option_match(a, "nosys") {
            b_no_sys = true;
        } else if option_match(a, "unsafe") {
            b_unsafe = true;
        } else if a.starts_with('-') {
            ceprintln!("Unknown option: \"{a}\"");
            return 1;
        } else if z_name.is_none() {
            z_name = Some(a.clone());
        } else {
            ceprintln!("Usage: .schema ?--indent? ?--nosys? ?LIKE-PATTERN?");
            return 1;
        }
    }
    if let Some(name) = &z_name {
        let is_schema = like_esc(name, "sqlite_master", '\\')
            || like_esc(name, "sqlite_schema", '\\')
            || like_esc(name, "sqlite_temp_master", '\\')
            || like_esc(name, "sqlite_temp_schema", '\\');
        if is_schema {
            p.outs(&format!(
                "CREATE TABLE {}sqlite_schema (\n  type text,\n  name text,\n  tbl_name text,\n  rootpage integer,\n  sql text\n);\n",
                if like("sqlite_t%", name) { "temp." } else { "" }
            ));
        }
    }
    let dbs = match database_list(p.db()) {
        Ok(d) => d,
        Err(e) => {
            ceprintln!("Error: {}", e.message);
            return 1;
        }
    };
    if b_debug {
        // (the statement C builds and runs; the shell evaluates it itself below)
        let mut z_sql = String::from("SELECT shell_complete_sql(sql,1) FROM");
        let mut z_div = "(";
        let mut i_schema = 0;
        for (z_db, _) in &dbs {
            i_schema += 1;
            z_sql.push_str(z_div);
            z_div = " UNION ALL ";
            if z_db.eq_ignore_ascii_case("main") {
                z_sql.push_str(&format!("SELECT shell_format_schema(shell_add_schema(sql,NULL,name),{b_indent})"));
            } else {
                z_sql.push_str(&format!(
                    "SELECT shell_format_schema(shell_add_schema(sql,{},name),{b_indent})",
                    sql_q(z_db)
                ));
            }
            i_schema += 1;
            z_sql.push_str(&format!(
                " AS sql, type, tbl_name, name, rowid, {i_schema} AS snum, {} as sname",
                sql_q(z_db)
            ));
            z_sql.push_str(&format!(" FROM {}.sqlite_schema", sql_w(z_db)));
        }
        if z_name.is_some() {
            z_sql.push_str(
                " UNION ALL SELECT shell_module_schema(name), 'table', name, name, name, 9e+99, 'main' FROM pragma_module_list",
            );
        }
        z_sql.push_str(") WHERE ");
        if let Some(name) = &z_name {
            let b_glob = name.contains(['*', '?', '[']);
            if name.contains('.') {
                // shell.c.in:12627 (trunk 909d1a7): format('%s.%s',sname,tbl_name).
                z_sql.push_str("lower(format('%s.%s',sname,tbl_name))");
            } else {
                z_sql.push_str("lower(tbl_name)");
            }
            if b_glob {
                // shell.c.in:12872 (trunk 7879e40): case-fold glob pattern.
                z_sql.push_str(&format!(" GLOB lower({}) AND ", sql_q(name)));
            } else {
                z_sql.push_str(&format!(" LIKE {} ESCAPE '\\' AND ", sql_q(name)));
            }
        }
        if b_no_sys {
            z_sql.push_str(" name NOT LIKE 'sqlite__%' ESCAPE '_' AND ");
        }
        z_sql.push_str("sql IS NOT NULL ORDER BY snum, rowid");
        p.outs(&format!("SQL: {z_sql};\n"));
        return 0;
    }
    let mut rows: Vec<SchemaRow> = Vec::new();
    let mut i_schema = 0;
    for (z_db, _) in &dbs {
        i_schema += 2;
        let sql = format!(
            "SELECT sql, tbl_name, name, rowid FROM {}.sqlite_schema",
            sql_w(z_db)
        );
        let res = match p.db().query(&sql, &[]) {
            Ok(r) => r,
            Err(e) => {
                // The C shell runs one statement over all schemas; its failure is reported as
                // save_err_msg(db, "in prepare", rc, zSql) through shellEmitError().
                let rc = e.code as i32;
                if rc > 1 {
                    ceprintln!("Error: in prepare, {} ({rc})", e.message);
                } else {
                    ceprintln!("Error: in prepare, {}", e.message);
                }
                return 1;
            }
        };
        for r in &res.rows {
            let v = r.values();
            let raw_sql = match &v[0] {
                Value::Null => None,
                x => Some(text_of(x)),
            };
            let name = text_of(&v[2]);
            // shell_format_schema(NULL, 1) is '' (an empty row), with flags 0 it stays NULL.
            let unsafe_ok = b_unsafe || p.has_flag(SHFLG_SCHEMA_UNSAFE);
            let sql2 = match raw_sql {
                Some(s) => {
                    let sc = if z_db.eq_ignore_ascii_case("main") {
                        None
                    } else {
                        Some(z_db.as_str())
                    };
                    Some(shell_format_schema(
                        &shell_add_schema(p.db(), &s, sc, Some(&name), unsafe_ok),
                        b_indent,
                        unsafe_ok,
                    ))
                }
                None if b_indent != 0 => Some(String::new()),
                None => None,
            };
            rows.push(SchemaRow {
                sql: sql2,
                tbl_name: text_of(&v[1]),
                name,
                rowid: match &v[3] {
                    Value::Integer(i) => *i as f64,
                    _ => 0.0,
                },
                rowid_text: None,
                snum: i_schema,
                sname: z_db.clone(),
            });
        }
    }
    if z_name.is_some()
        && let Ok(mods) = query_text(p.db(), "SELECT name FROM pragma_module_list")
    {
        for m in mods {
            let Some(name) = m.first().cloned().flatten() else {
                continue;
            };
            // (shell_module_schema() turns the .log off meanwhile)
            let fake = {
                let _quiet = sqliters::types::log::suppress();
                shell_fake_schema(p.db(), None, &name).map(|f| format!("/* {f} */"))
            };
            rows.push(SchemaRow {
                sql: fake,
                tbl_name: name.clone(),
                name: name.clone(),
                rowid: 0.0,
                rowid_text: Some(name.clone()),
                snum: i32::MAX,
                sname: "main".to_owned(),
            });
        }
    }
    rows.sort_by(|a, b| {
        a.snum.cmp(&b.snum).then(match (&a.rowid_text, &b.rowid_text) {
            (None, None) => a.rowid.partial_cmp(&b.rowid).unwrap_or(std::cmp::Ordering::Equal),
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (Some(x), Some(y)) => x.as_bytes().cmp(y.as_bytes()),
        })
    });
    let unsafe_ok = b_unsafe || p.has_flag(SHFLG_SCHEMA_UNSAFE);
    for r in &rows {
        if let Some(name) = &z_name {
            let subject = if name.contains('.') {
                // shell.c.in:12627 (trunk 909d1a7): lower(format('%s.%s',sname,tbl_name)).
                format!("{}.{}", r.sname, r.tbl_name).to_ascii_lowercase()
            } else {
                r.tbl_name.to_ascii_lowercase()
            };
            let b_glob = name.contains('*') || name.contains('?') || name.contains('[');
            let ok = if b_glob {
                // shell.c.in:12872 (trunk 7879e40): case-fold glob pattern.
                sqliters::vdbe::sqlite_glob_match(&name.to_ascii_lowercase(), &subject)
            } else {
                like_esc(name, &subject, '\\')
            };
            if !ok {
                continue;
            }
        }
        if b_no_sys && like_esc("sqlite__%", &r.name, '_') {
            continue;
        }
        let Some(sql) = &r.sql else { continue };
        let line = shell_complete_sql(sql, 1, unsafe_ok);
        p.outs(&line);
        p.outs("\n");
    }
    0
}

/// `.dbinfo ?DB?` (`shell_dbinfo_command`, shell.c.in:6397; SQLITE_SHELL_HAVE_RECOVER): the
/// database header fields read through sqlite_dbpage, then the schema counts.
fn dot_cmd_dbinfo(p: &mut ShellState, az: &[String]) -> i32 {
    const A_FIELD: [(&str, usize); 12] = [
        ("file change counter:", 24),
        ("database page count:", 28),
        ("freelist page count:", 36),
        ("schema cookie:", 40),
        ("schema format:", 44),
        ("default cache size:", 48),
        ("autovacuum top root:", 52),
        ("incremental vacuum:", 64),
        ("text encoding:", 56),
        ("user version:", 60),
        ("application id:", 68),
        ("software version:", 96),
    ];
    const A_QUERY: [(&str, &str); 5] = [
        ("number of tables:", "SELECT count(*) FROM %s WHERE type='table'"),
        ("number of indexes:", "SELECT count(*) FROM %s WHERE type='index'"),
        ("number of triggers:", "SELECT count(*) FROM %s WHERE type='trigger'"),
        ("number of views:", "SELECT count(*) FROM %s WHERE type='view'"),
        ("schema size:", "SELECT total(length(sql)) FROM %s"),
    ];
    let z_db = if az.len() >= 2 { az[1].clone() } else { "main".to_owned() };
    if !p.open_db(false) {
        return 1;
    }
    let hdr: Vec<u8> = match p.db().query("SELECT data FROM sqlite_dbpage(?1) WHERE pgno=1", &[Value::Text(z_db.clone())]) {
        Err(e) => {
            ceprintln!("error: {}", e.message);
            return 1;
        }
        Ok(r) => match r.rows.first().and_then(|row| row.get_blob(0)) {
            Some(b) if b.len() > 100 => b[..100].to_vec(),
            _ => {
                ceprintln!("unable to read database header");
                return 1;
            }
        },
    };
    let get4 = |o: usize| u32::from_be_bytes([hdr[o], hdr[o + 1], hdr[o + 2], hdr[o + 3]]);
    let mut i = i32::from(u16::from_be_bytes([hdr[16], hdr[17]]));
    if i == 1 {
        i = 65536;
    }
    let mut out = String::new();
    out.push_str(&format!("{:<20} {}\n", "database page size:", i));
    out.push_str(&format!("{:<20} {}\n", "write format:", hdr[18]));
    out.push_str(&format!("{:<20} {}\n", "read format:", hdr[19]));
    out.push_str(&format!("{:<20} {}\n", "reserved bytes:", hdr[20]));
    for (name, ofst) in A_FIELD {
        let val = get4(ofst);
        out.push_str(&format!("{name:<20} {val}"));
        if ofst == 56 {
            match val {
                1 => out.push_str(" (utf8)"),
                2 => out.push_str(" (utf16le)"),
                3 => out.push_str(" (utf16be)"),
                _ => {}
            }
        }
        out.push('\n');
    }
    let z_schema_tab = if z_db == "temp" {
        "sqlite_temp_schema".to_owned()
    } else {
        format!("\"{}\".sqlite_schema", z_db.replace('"', "\"\""))
    };
    for (name, sql) in A_QUERY {
        let val = db_int(p.db(), &sql.replace("%s", &z_schema_tab)) as i32;
        out.push_str(&format!("{name:<20} {val}\n"));
    }
    let data_version = p.db().file_control_data_version(Some(&z_db)).unwrap_or(0);
    out.push_str(&format!("{:<20} {}\n", "data version", data_version));
    p.outs(&out);
    0
}

/// `.dbtotxt` (`shell_dbtotxt_command`): a hex dump of the database, read through the
/// sqlite_dbpage table (an error when it does not exist, as in C).
fn dot_cmd_dbtotxt(p: &mut ShellState) -> i32 {
    if !p.open_db(false) {
        return 1;
    }
    // Ensure that the database schema has been read before the hex dump
    let _ = p.db().execute_batch("PRAGMA page_count");
    let mut b_show = [b'.'; 256];
    for c in b' '..=b'~' {
        if !matches!(c, b'{' | b'}' | b'"' | b'\\') {
            b_show[c as usize] = c;
        }
    }
    let one_int = |p: &mut ShellState, sql: &str| -> Result<Option<i64>, String> {
        match p.db().query(sql, &[]) {
            Ok(r) => Ok(r.rows.first().map(|row| row.get_i64(0).unwrap_or(0))),
            Err(e) => Err(e.message),
        }
    };
    let fail = |msg: Option<String>| {
        if let Some(m) = msg {
            ceprintln!("ERROR: {m}");
        }
        1
    };
    let pg_sz = match one_int(p, "PRAGMA page_size") {
        Ok(Some(v)) => v,
        Ok(None) => return fail(None),
        Err(e) => return fail(Some(e)),
    };
    if !(512..=65536).contains(&pg_sz) || (pg_sz & (pg_sz - 1)) != 0 {
        return fail(None);
    }
    let n_page = match one_int(p, "PRAGMA page_count") {
        Ok(Some(v)) => v,
        Ok(None) => return fail(None),
        Err(e) => return fail(Some(e)),
    };
    if n_page < 1 {
        return fail(None);
    }
    let z_name = match p.db().query("PRAGMA database_list", &[]) {
        Err(e) => return fail(Some(e.message)),
        Ok(r) => {
            let file = r.rows.first().and_then(|row| row.get_str(2)).filter(|f| !f.is_empty()).unwrap_or("unk.db");
            match file.rfind('/') {
                None => file.to_owned(),
                Some(i) if i + 1 < file.len() => file[i + 1..].to_owned(),
                Some(i) => file[i..].to_owned(),
            }
        }
    };
    p.outs(&format!("| size {} pagesize {pg_sz} filename {z_name}\n", n_page * pg_sz));
    let rows = match p.db().query("SELECT pgno, data FROM sqlite_dbpage ORDER BY pgno", &[]) {
        Ok(r) => r.rows,
        Err(e) => return fail(Some(e.message)),
    };
    let mut out = String::new();
    for row in &rows {
        let pgno = row.get_i64(0).unwrap_or(0);
        let data = row.get_blob(1).unwrap_or(&[]);
        let mut seen_label = false;
        for i in (0..pg_sz as usize).step_by(16) {
            let line: Vec<u8> = (0..16).map(|j| data.get(i + j).copied().unwrap_or(0)).collect();
            if line.iter().all(|&b| b == 0) {
                continue;
            }
            if !seen_label {
                out.push_str(&format!("| page {pgno} offset {}\n", (pgno - 1) * pg_sz));
                seen_label = true;
            }
            out.push_str(&format!("|  {i:5}:"));
            for b in &line {
                out.push_str(&format!(" {b:02x}"));
            }
            out.push_str("   ");
            for b in &line {
                out.push(b_show[*b as usize] as char);
            }
            out.push('\n');
        }
    }
    out.push_str(&format!("| end {z_name}\n"));
    p.outs(&out);
    0
}

/// `recoverDatabaseCmd()` (shell.c.in): recover data from the database. A script to construct a
/// new database containing all recovered data is output on `p.out`. The callback of the
/// extension is `recoverSqlCb()`: it prints the statement completed (`appendCompletion()`)
/// and followed by `;`.
fn recover_database_cmd(p: &mut ShellState, az: &[String]) -> i32 {
    use sqliters::core::misc_ext::recover::{Recover, RecoverConfig};
    let n_arg = az.len();
    let mut z_recovery_db = String::new(); // Name of "recovery" database. Debug only
    let mut z_laf = "lost_and_found".to_owned();
    let mut b_freelist = true; // 0 if --ignore-freelist is specified
    let mut b_rowids = true; // 0 if --no-rowids
    let mut b_unsafe = false; // 1 if --unsafe

    let mut i = 1;
    while i < n_arg {
        let z = az[i].as_str();
        if option_match(z, "ignore-freelist") {
            b_freelist = false;
        } else if option_match(z, "recovery-db") {
            // This option determines the name of the ATTACH-ed database used internally by the
            // recovery extension. The default is "" which means to use a temporary database
            // that is automatically deleted when closed. This option is undocumented and might
            // disappear at any moment.
            if i + 1 >= n_arg {
                p.dot_cmd_error(i, Some("missing argument"), None);
                return 1;
            }
            i += 1;
            z_recovery_db = az[i].clone();
        } else if option_match(z, "lost-and-found") {
            if i + 1 >= n_arg {
                p.dot_cmd_error(i, Some("missing argument"), None);
                return 1;
            }
            i += 1;
            z_laf = az[i].clone();
        } else if option_match(z, "no-rowids") {
            b_rowids = false;
        } else if option_match(z, "unsafe") {
            b_unsafe = true;
        } else {
            p.dot_cmd_error(i, Some("unknown mode"), Some("Use \".help .recover\" for more info"));
            return 1;
        }
        i += 1;
    }

    let mut rec = Recover::init_sql(p.db(), Some("main"));

    if !p.b_safe_mode {
        rec.config(&RecoverConfig::StateDb(z_recovery_db)); // Debug use only
    }
    rec.config(&RecoverConfig::LostAndFound(Some(z_laf)));
    rec.config(&RecoverConfig::Rowids(b_rowids));
    rec.config(&RecoverConfig::FreelistCorrupt(b_freelist));

    p.outs(".dbconfig defensive off\n");
    if !b_unsafe {
        p.outs(".safe\n");
    }
    rec.run(&mut |z_sql: &str| {
        let mut z_out = z_sql.to_owned();
        append_completion(&mut z_out, z_sql, 0);
        p.outs(&format!("{z_out};\n"));
        0
    });
    if rec.errcode() != 0 {
        let z_err = rec.errmsg().unwrap_or_default();
        let err_code = rec.errcode();
        ceprintln!("sql error: {z_err} ({err_code})");
    }
    rec.finish()
}

/// `.backup` / `.save` and `.restore`: copies with the online backup API.
fn run_backup(
    src: &Connection,
    src_db: &str,
    dst: &Connection,
    dst_db: &str,
    retry_busy: bool,
) -> Result<(), (i32, String)> {
    let mut bk = Backup::init(src, src_db, dst, dst_db).map_err(|e| (e.code as i32, e.message))?;
    let mut n_timeout = 0;
    let rc: Result<(), (i32, String)> = loop {
        match bk.step(100) {
            Ok(BackupStepResult::Done) => break Ok(()),
            Ok(_) => {}
            Err(e) => {
                let code = e.code as i32;
                if retry_busy && code == 5 {
                    if n_timeout >= 3 {
                        break Err((code, e.message));
                    }
                    n_timeout += 1;
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    continue;
                }
                break Err((code, e.message));
            }
        }
    };
    let _ = bk.finish();
    rc
}

/// `.import` argument: C `sqlite3_table_column_metadata(db, zSchema, zTable, 0, ...)`.
pub fn table_exists(db: &Connection, schema: Option<&str>, table: &str) -> bool {
    let sc = schema.unwrap_or("main");
    let sql = format!(
        "SELECT count(*) FROM pragma_table_info({},{})",
        sql_q(table),
        sql_q(sc)
    );
    if schema.is_none() {
        // Any schema: main, temp, attached.
        let sql = format!("SELECT count(*) FROM pragma_table_info({})", sql_q(table));
        if db_int(db, &sql) == 0 {
            return false;
        }
        let v = format!(
            "SELECT count(*) FROM sqlite_schema WHERE name={} COLLATE nocase AND type='view'",
            sql_q(table)
        );
        return db_int(db, &v) == 0
            || db_int(
                db,
                &format!(
                    "SELECT count(*) FROM sqlite_schema WHERE name={} COLLATE nocase AND type='table'",
                    sql_q(table)
                ),
            ) > 0;
    }
    if db_int(db, &sql) == 0 {
        return false;
    }
    let v = format!(
        "SELECT count(*) FROM {}.sqlite_schema WHERE name={} COLLATE nocase AND type='view'",
        sql_w(sc),
        sql_q(table)
    );
    db_int(db, &v) == 0
}

/// `do_meta_command()`: 1 on error, 2 to exit, 0 otherwise.
pub fn do_meta_command(z_line: &[u8], p: &mut ShellState) -> i32 {
    // shell.c.in:10928-10930: cancel any armed `.expert` session when another dot-command runs.
    p.expert = None;
    parse_dot_cmd_args(z_line, p);
    let n_arg = p.dot.n_arg;
    if n_arg == 0 {
        return 0;
    }
    let az = p.dot.az_arg.clone();
    let a0 = az[0].as_str();
    let n = a0.len();
    let c = a0.as_bytes().first().copied().unwrap_or(0);
    let mut rc = meta_command_body(p, &az, a0, n, c, n_arg);
    if p.n_pop_output != 0 {
        p.n_pop_output -= 1;
        if p.n_pop_output == 0 {
            p.output_reset();
        }
    }
    if !(c == b'n' && a0 == "nonce" && rc == 0) {
        p.resume_safe_mode();
    }
    p.dot.n_arg = 0;
    if p.exit_code.is_some() && rc == 0 {
        rc = 1;
    }
    rc
}

/// `output_file_open(p, zFile)` for `p->traceOut`.
fn trace_output_file_open(p: &mut ShellState, z_file: &str) -> Option<crate::TraceOut> {
    if z_file == "stdout" {
        Some(crate::TraceOut::Stdout(p.stdout.handle()))
    } else if z_file == "stderr" {
        Some(crate::TraceOut::Stderr)
    } else if z_file == "off" || p.b_safe_mode {
        None
    } else {
        match std::fs::File::create(z_file) {
            Ok(f) => Some(crate::TraceOut::File(std::sync::Arc::new(std::sync::Mutex::new(f)))),
            Err(_) => {
                let _ = p.stdout.flush();
                ceprintln!("Error: cannot open \"{z_file}\"");
                None
            }
        }
    }
}

/// Formats an optional C authorizer argument identically to `sqlite3_mprintf("%Q", z)`
/// (`NULL` for `None`, single-quoted with doubled `'` for `Some`).
fn format_auth_q(arg: Option<&str>) -> String {
    match arg {
        None => "NULL".to_owned(),
        Some(s) => {
            let mut out = String::with_capacity(s.len() + 2);
            out.push('\'');
            for ch in s.chars() {
                if ch == '\'' {
                    out.push('\'');
                }
                out.push(ch);
            }
            out.push('\'');
            out
        }
    }
}

/// Exact `azAction[op]` table from `shellAuth()` (`sqlite/src/shell.c.in:3301-3313`).
fn auth_action_name(op: sqliters::AuthorizerAction) -> &'static str {
    use sqliters::AuthorizerAction as A;
    match op {
        A::Copy => "COPY",
        A::CreateIndex => "CREATE_INDEX",
        A::CreateTable => "CREATE_TABLE",
        A::CreateTempIndex => "CREATE_TEMP_INDEX",
        A::CreateTempTable => "CREATE_TEMP_TABLE",
        A::CreateTempTrigger => "CREATE_TEMP_TRIGGER",
        A::CreateTempView => "CREATE_TEMP_VIEW",
        A::CreateTrigger => "CREATE_TRIGGER",
        A::CreateView => "CREATE_VIEW",
        A::Delete => "DELETE",
        A::DropIndex => "DROP_INDEX",
        A::DropTable => "DROP_TABLE",
        A::DropTempIndex => "DROP_TEMP_INDEX",
        A::DropTempTable => "DROP_TEMP_TABLE",
        A::DropTempTrigger => "DROP_TEMP_TRIGGER",
        A::DropTempView => "DROP_TEMP_VIEW",
        A::DropTrigger => "DROP_TRIGGER",
        A::DropView => "DROP_VIEW",
        A::Insert => "INSERT",
        A::Pragma => "PRAGMA",
        A::Read => "READ",
        A::Select => "SELECT",
        A::Transaction => "TRANSACTION",
        A::Update => "UPDATE",
        A::Attach => "ATTACH",
        A::Detach => "DETACH",
        A::AlterTable => "ALTER_TABLE",
        A::Reindex => "REINDEX",
        A::Analyze => "ANALYZE",
        A::CreateVtable => "CREATE_VTABLE",
        A::DropVtable => "DROP_VTABLE",
        A::Function => "FUNCTION",
        A::Savepoint => "SAVEPOINT",
        A::Recursive => "RECURSIVE",
    }
}

/// `.auth ON|OFF [--deny GLOB] [--ignore GLOB]` (`sqlite/src/shell.c.in:3292-3328, 10986-11044`).
fn dot_cmd_auth(p: &mut ShellState, az: &[String], n_arg: usize) -> i32 {
    if !p.open_db(false) {
        return 1;
    }
    let mut e_on_off: i32 = -1;
    let mut ii = 1usize;
    while ii < n_arg {
        let raw = az[ii].as_str();
        let z = if raw.starts_with("--") { &raw[1..] } else { raw };
        if z == "-deny" {
            ii += 1;
            if ii >= n_arg {
                p.dot_cmd_error(ii - 1, Some("missing argument"), None);
                return 1;
            }
            p.z_auth_deny = if az[ii].is_empty() {
                None
            } else {
                Some(az[ii].clone())
            };
        } else if z == "-ignore" {
            ii += 1;
            if ii >= n_arg {
                p.dot_cmd_error(ii - 1, Some("missing argument"), None);
                return 1;
            }
            p.z_auth_ignore = if az[ii].is_empty() {
                None
            } else {
                Some(az[ii].clone())
            };
        } else if e_on_off < 0 {
            e_on_off = boolean_value(z);
        } else {
            p.dot_cmd_error(ii, Some("unknown argument"), None);
            return 1;
        }
        ii += 1;
    }
    if e_on_off < 0 {
        let _ = p.stdout.flush();
        ceprintln!("Usage: .auth ON|OFF [--deny GLOB] [--ignore]");
        return 1;
    }
    if e_on_off != 0 {
        p.sync_out_sink();
        let out_sink = std::sync::Arc::clone(&p.out_sink);
        let deny = p.z_auth_deny.clone();
        let ignore = p.z_auth_ignore.clone();
        let capable = std::sync::Arc::clone(&p.capable_state);
        let violation = std::sync::Arc::clone(&p.safe_mode_violation);
        let _ = p.db().set_authorizer(Some(Box::new(move |op, a1, a2, a3, a4| {
            let z_msg = format!(
                "{} {} {} {} {}",
                auth_action_name(op),
                format_auth_q(a1),
                format_auth_q(a2),
                format_auth_q(a3),
                format_auth_q(a4),
            );
            let (z_res, rc) = if let Some(ref pat) = deny
                && sqliters::vdbe::functions::sqlite_glob_match(pat, &z_msg)
            {
                ("DENY", sqliters::AuthorizerResult::Deny)
            } else if let Some(ref pat) = ignore
                && sqliters::vdbe::functions::sqlite_glob_match(pat, &z_msg)
            {
                ("IGNORE", sqliters::AuthorizerResult::Ignore)
            } else {
                ("OK", sqliters::AuthorizerResult::Ok)
            };
            let line = format!("authorizer: {z_msg} -> {z_res}\n");
            let sink = out_sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            sink.write(line.as_bytes());
            if (capable.load(std::sync::atomic::Ordering::Relaxed) & 1) != 0
                && let Some(msg) = crate::safe_mode_auth(op, a2)
            {
                *violation.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(msg);
            }
            rc
        })));
    } else if p.b_safe_mode_persist {
        let violation = std::sync::Arc::clone(&p.safe_mode_violation);
        let _ = p.db().set_authorizer(Some(Box::new(move |op, _a1, a2, _a3, _a4| {
            if let Some(msg) = crate::safe_mode_auth(op, a2) {
                *violation.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(msg);
            }
            sqliters::AuthorizerResult::Ok
        })));
    } else {
        let _ = p.db().set_authorizer(None);
    }
    0
}

/// Returns `(iVersion, szOsFile, mxPathname)` metadata matching C's `sqlite3_vfs` structs
/// (`os_unix.c`, `os_win.c`, `memdb.c`, `appendvfs.c`) for `.vfsinfo` and `.vfslist`.
fn vfs_info_metadata(name: &str) -> (i32, i32, i32) {
    match name {
        "unix" | "unix-excl" | "unix-dotfile" | "unix-none" => (3, 120, 512),
        "apndvfs" => (3, 144, 1024),
        "memdb" => (2, 120, 1024),
        "win32" | "win32-longpath" | "win32-none" | "win32-longpath-none" => (3, 120, 512),
        "kvvfs" => (3, 120, 512),
        _ => (3, 128, 1024),
    }
}

/// Returns the active top-level VFS name for `db_name` (or `None` for `:memory:` / unopened DB).
fn current_db_vfs_name(p: &ShellState, db_name: &str) -> Option<String> {
    let stack = p.db.as_ref()?.file_control_vfsname(Some(db_name)).ok()??;
    let top = stack.split('/').next().unwrap_or(&stack);
    if top.starts_with("apnd(") {
        Some("apndvfs".to_owned())
    } else if let Some(rest) = top.strip_prefix("vfstrace.") {
        Some(rest.to_owned())
    } else {
        Some(top.to_owned())
    }
}

/// Prints the 4-line VFS metadata block (`sqlite/src/shell.c.in:14215-14218, 14231-14235`).
fn print_vfs_block(p: &mut ShellState, name: &str, is_current: bool) {
    let (i_version, sz_os_file, mx_pathname) = vfs_info_metadata(name);
    let suffix = if is_current { "  <--- CURRENT" } else { "" };
    p.outs(&format!(
        "vfs.zName      = \"{name}\"{suffix}\nvfs.iVersion   = {i_version}\nvfs.szOsFile   = {sz_os_file}\nvfs.mxPathname = {mx_pathname}\n"
    ));
}

/// `.vfsinfo ?DB?` (`sqlite/src/shell.c.in:14209-14221`).
fn dot_cmd_vfsinfo(p: &mut ShellState, az: &[String], n_arg: usize) -> i32 {
    let z_db_name = if n_arg == 2 { az[1].as_str() } else { "main" };
    if let Some(vfs_name) = current_db_vfs_name(p, z_db_name) {
        print_vfs_block(p, &vfs_name, false);
    }
    0
}

/// `.vfslist` (`sqlite/src/shell.c.in:14223-14240`).
fn dot_cmd_vfslist(p: &mut ShellState) -> i32 {
    let current = current_db_vfs_name(p, "main");
    let mut names: Vec<String> = Vec::new();
    for vfs in sqliters::vfs::vfs_list() {
        let name = vfs.name().to_owned();
        if !names.contains(&name) {
            names.push(name);
        }
    }
    #[cfg(unix)]
    const BUILTINS: [&str; 6] = ["unix", "apndvfs", "memdb", "unix-excl", "unix-dotfile", "unix-none"];
    #[cfg(windows)]
    const BUILTINS: [&str; 6] = [
        "win32",
        "apndvfs",
        "memdb",
        "win32-longpath",
        "win32-none",
        "win32-longpath-none",
    ];
    for &b in &BUILTINS {
        if !names.iter().any(|n| n == b) {
            names.push(b.to_owned());
        }
    }
    for (idx, name) in names.iter().enumerate() {
        let is_cur = current.as_deref() == Some(name.as_str());
        print_vfs_block(p, name, is_cur);
        if idx + 1 < names.len() {
            p.outs("-----------------------------------\n");
        }
    }
    0
}

/// `.vfsname ?DB?` (`sqlite/src/shell.c.in:14242-14252`).
fn dot_cmd_vfsname(p: &mut ShellState, az: &[String], n_arg: usize) -> i32 {
    let z_db_name = if n_arg == 2 { az[1].as_str() } else { "main" };
    if let Some(ref db) = p.db
        && let Ok(Some(vfs_name)) = db.file_control_vfsname(Some(z_db_name))
    {
        p.outs(&format!("{vfs_name}\n"));
    }
    0
}

fn meta_command_body(
    p: &mut ShellState,
    az: &[String],
    a0: &str,
    n: usize,
    c: u8,
    n_arg: usize,
) -> i32 {
    let mut rc = 0;
    if c == b'e' && n == 6 && a0 == "elseif" {
        return dot_cmd_elseif(p);
    } else if c == b'e' && n == 4 && a0 == "else" {
        return dot_cmd_else(p);
    } else if c == b'e' && n == 5 && a0 == "endif" {
        return dot_cmd_endif(p);
    } else if c == b'i' && n == 2 && a0 == "if" {
        return dot_cmd_if(p);
    } else if c == b's' && a0 == "safe" {
        return dot_cmd_safe(p);
    } else if c == b'a' && pfx(a0, "archive") {
        // shell.c.in:11048-11052
        if !p.open_db(false) {
            return 1;
        }
        if p.fail_if_safe_mode("cannot run .archive in safe mode") {
            return 1;
        }
        return crate::archive::ar_dot_command(p, false, &az[..n_arg]);
    } else if c == b'a' && pfx(a0, "auth") && sqliters::types::omit::has_authorization() {
        return dot_cmd_auth(p, az, n_arg);
    } else if (c == b'b' && n >= 3 && pfx(a0, "backup")) || (c == b's' && n >= 3 && pfx(a0, "save"))
    {
        let mut z_dest: Option<&str> = None;
        let mut z_db: Option<&str> = None;
        let mut b_async = false;
        if p.fail_if_safe_mode(&format!("cannot run .{a0} in safe mode")) {
            return 1;
        }
        for (j, zf) in az.iter().enumerate().take(n_arg).skip(1) {
            if zf.starts_with('-') {
                let z = if zf.starts_with("--") {
                    &zf[1..]
                } else {
                    zf.as_str()
                };
                if z == "-append" {
                    ceprintln!("Error: the appendvfs is not supported by this shell");
                    return 1;
                } else if z == "-async" {
                    b_async = true;
                } else {
                    p.dot_cmd_error(
                        j,
                        Some("unknown option"),
                        Some("should be -append or -async"),
                    );
                    return 1;
                }
            } else if z_dest.is_none() {
                z_dest = Some(zf);
            } else if z_db.is_none() {
                z_db = z_dest;
                z_dest = Some(zf);
            } else {
                ceprintln!("Usage: .backup ?DB? ?OPTIONS? FILENAME");
                return 1;
            }
        }
        let Some(z_dest) = z_dest else {
            ceprintln!("missing FILENAME argument on .backup");
            return 1;
        };
        let z_db = z_db.unwrap_or("main");
        let dest = match Connection::open_with_flags(
            z_dest,
            OpenFlags(OpenFlags::READWRITE.0 | OpenFlags::CREATE.0 | OpenFlags::URI.0),
        ) {
            Ok(d) => d,
            Err(_) => {
                ceprintln!("Error: cannot open \"{z_dest}\"");
                return 1;
            }
        };
        if b_async {
            let _ = dest.execute_batch("PRAGMA synchronous=OFF; PRAGMA journal_mode=OFF;");
        }
        if !p.open_db(false) {
            return 1;
        }
        match run_backup(p.db(), z_db, &dest, "main", false) {
            Ok(()) => rc = 0,
            Err((_, msg)) => {
                ceprintln!("Error: {msg}");
                rc = 1;
            }
        }
        let _ = dest.try_close();
    } else if c == b'b' && n >= 3 && pfx(a0, "bail") {
        if n_arg == 2 {
            p.bail_on_error = boolean_value(&az[1]) != 0;
        } else {
            ceprintln!("Usage: .bail on|off");
            rc = 1;
        }
    } else if c == b'b' && n >= 3 && pfx(a0, "binary") {
        ceprintln!("The \".binary\" command is deprecated.");
        rc = 1;
    } else if c == b'b' && n >= 3 && pfx(a0, "breakpoint") {
    } else if c == b'c' && a0 == "cd" {
        if p.fail_if_safe_mode("cannot run .cd in safe mode") {
            return 1;
        }
        if n_arg == 2 {
            if std::env::set_current_dir(&az[1]).is_err() {
                ceprintln!("Cannot change to directory \"{}\"", az[1]);
                rc = 1;
            }
        } else {
            ceprintln!("Usage: .cd DIRECTORY");
            rc = 1;
        }
    } else if c == b'c' && n >= 3 && pfx(a0, "changes") {
        if n_arg == 2 {
            if boolean_value(&az[1]) != 0 {
                p.shell_flgs |= SHFLG_COUNT_CHANGES;
            } else {
                p.shell_flgs &= !SHFLG_COUNT_CHANGES;
            }
        } else {
            ceprintln!("Usage: .changes on|off");
            rc = 1;
        }
    } else if c == b'c' && n >= 3 && pfx(a0, "check") {
        rc = dot_cmd_check(p);
    } else if c == b'c' && pfx(a0, "clone") {
        rc = dot_cmd_clone(p);
    } else if c == b'c' && pfx(a0, "connection") {
        if n_arg == 1 {
            for i in 0..p.aux.len() {
                let active = p.i_aux == i;
                let open = if active { true } else { p.aux[i].db.is_some() };
                let z_file = if !open {
                    "(not open)".to_owned()
                } else {
                    match p.aux[i].z_db_filename.as_deref() {
                        None => "(memory)".to_owned(),
                        Some("") => "(temporary-file)".to_owned(),
                        Some(f) => f.to_owned(),
                    }
                };
                if active {
                    p.stdouts(&format!("ACTIVE {i}: {z_file}\n"));
                } else if p.aux[i].db.is_some() {
                    p.stdouts(&format!("       {i}: {z_file}\n"));
                }
            }
        } else if n_arg == 2 && az[1].len() == 1 && az[1].as_bytes()[0].is_ascii_digit() {
            let i = usize::from(az[1].as_bytes()[0] - b'0');
            if p.i_aux != i && i < p.aux.len() {
                let cur = p.i_aux;
                p.aux[cur].db = p.db.take();
                p.i_aux = i;
                p.db = p.aux[i].db.take();
            }
        } else if n_arg == 3
            && az[1] == "close"
            && az[2].len() == 1
            && az[2].as_bytes()[0].is_ascii_digit()
        {
            let i = usize::from(az[2].as_bytes()[0] - b'0');
            if i >= p.aux.len() {
            } else if p.i_aux == i {
                ceprintln!("cannot close the active database connection");
                rc = 1;
            } else if let Some(db) = p.aux[i].db.take() {
                let _ = db.try_close();
            }
        } else {
            ceprintln!("Usage: .connection [close] [CONNECTION-NUMBER]");
            rc = 1;
        }
    } else if c == b'c' && n == 4 && (a0 == "crlf" || a0 == "crnl") {
        if n_arg == 2 {
            p.mode.m_flags &= !MFLG_CRLF;
        }
        ceprintln!(
            "crlf is {}",
            if p.mode.m_flags & MFLG_CRLF != 0 {
                "ON"
            } else {
                "OFF"
            }
        );
    } else if c == b'd' && n > 1 && pfx(a0, "databases") {
        if !p.open_db(false) {
            return 1;
        }
        match database_list(p.db()) {
            Err(e) => {
                ceprintln!("Error: {}", e.message);
                rc = 1;
            }
            Ok(list) => {
                let ro = p.db().is_readonly();
                let in_txn = !p.db().is_autocommit();
                for (i, (name, file)) in list.iter().enumerate() {
                    // (Transaction state per schema is not exposed by the core: a write
                    // transaction is reported for main while a BEGIN is open.)
                    let txn = if in_txn && i == 0 { " write-txn" } else { "" };
                    let rdonly = ro && i == 0;
                    p.outs(&format!(
                        "{name}: {} {}{txn}\n",
                        if file.is_empty() {
                            "\"\""
                        } else {
                            file.as_str()
                        },
                        if rdonly { "r/o" } else { "r/w" }
                    ));
                }
            }
        }
    } else if c == b'd' && n >= 3 && pfx(a0, "dbconfig") {
        if !p.open_db(false) {
            return 1;
        }
        let mut found = false;
        for (ii, name) in A_DBCONFIG.iter().enumerate() {
            if n_arg > 1 && az[1] != *name {
                continue;
            }
            found = true;
            let set: Option<i32> = if n_arg >= 3 { Some(boolean_value(&az[2])) } else { None };
            // shell.c.in:11197 (trunk b11a745): forbid enabling fts3_tokenizer in safe mode.
            if *name == "fts3_tokenizer"
                && set.is_some_and(|v| v != 0)
                && p.fail_if_safe_mode("cannot enable fts3_tokenizer in safe mode")
            {
                return 1;
            }
            let v = dbconfig_access(p, ii, set);
            p.outs(&format!(
                "{name:>19} {}\n",
                if v != 0 { "on" } else { "off" }
            ));
            if n_arg > 1 {
                break;
            }
        }
        if n_arg > 1 && !found {
            p.dot_cmd_error(
                1,
                Some("unknown dbconfig"),
                Some("Enter \".dbconfig\" with no arguments for a list"),
            );
            rc = 1;
        }
    } else if c == b'd' && n >= 3 && pfx(a0, "dbinfo") {
        rc = dot_cmd_dbinfo(p, &az);
    } else if c == b'd' && n >= 3 && pfx(a0, "dbtotxt") {
        rc = dot_cmd_dbtotxt(p);
    } else if c == b'd' && n == 8 && pfx(a0, "diskused") {
        if !p.open_db(false) {
            return 1;
        }
        let mut z_schema: Option<String> = None;
        for ii in 1..az.len() {
            let z = &az[ii];
            if z.starts_with('-') {
                p.dot_cmd_error(ii, Some("unknown option"), None);
                return 1;
            }
            if z_schema.is_some() {
                p.dot_cmd_error(ii, Some("unknown argument"), None);
                return 1;
            }
            z_schema = Some(z.clone());
        }
        let z_sql = format!(
            "SELECT diskused({})",
            z_schema.as_deref().map_or_else(|| "NULL".to_owned(), sql_q)
        );
        p.mode_push();
        p.mode_change(crate::MODE_BATCH);
        let _ = crate::shell_exec(p, &z_sql);
        p.mode_pop();
    } else if c == b'd' && pfx(a0, "dump") {
        rc = dot_cmd_dump(p);
    } else if c == b'e' && pfx(a0, "echo") {
        if n_arg == 2 {
            if boolean_value(&az[1]) != 0 {
                p.mode.m_flags |= MFLG_ECHO;
            } else {
                p.mode.m_flags &= !MFLG_ECHO;
            }
        } else {
            ceprintln!("Usage: .echo on|off");
            rc = 1;
        }
    } else if c == b'e' && pfx(a0, "eqp") {
        // dotCmdEqp() (shell.c.in:10443)
        if n_arg == 2 || n_arg == 3 {
            match az[1].as_str() {
                "full" => p.mode.auto_eqp = 3,
                "trigger" => p.mode.auto_eqp = 2,
                "trace" => {
                    // (only available in a debug build, as in the C shell)
                    ceprintln!("\".eqp trace\" is only available in debug builds");
                    return 1;
                }
                other => p.mode.auto_eqp = boolean_value(other) as u8,
            }
            p.z_eqp_file = None;
            if n_arg == 3 {
                let mut z_out = az[2].as_str();
                let mut b_append = false;
                if p.fail_if_safe_mode("cannot redirect .eqp output in safe mode") {
                    return 1;
                }
                if let Some(r) = z_out.strip_prefix('>') {
                    z_out = r;
                }
                if let Some(r) = z_out.strip_prefix('>') {
                    b_append = true;
                    z_out = r;
                }
                p.z_eqp_file = Some(z_out.to_owned());
                if !b_append {
                    let _ = std::fs::remove_file(z_out);
                }
            }
        } else {
            ceprintln!("Usage: .eqp off|on|trace|trigger|full [OUTPUTFILE]");
            rc = 1;
        }
    } else if c == b'e' && pfx(a0, "exit") {
        if n_arg > 1 {
            let code = integer_value(&az[1]) as i32;
            if code != 0 {
                // cli_exit(): the captured output goes to stdout first
                if let Some(b) = crate::capture_end() {
                    let _ = p.stdout.write_all(&b);
                    let _ = p.stdout.flush();
                }
                p.exit_code = Some(code);
                return 2;
            }
        }
        rc = 2;
    } else if c == b'e' && pfx(a0, "explain") {
        if n_arg >= 2 {
            p.mode.auto_explain = if az[1] == "auto" {
                1
            } else {
                boolean_value(&az[1]) as u8
            };
        }
    } else if c == b'e' && pfx(a0, "expert") {
        // shell.c.in:11535-11548 & 4233-4287 (`expertDotCommand`)
        if p.b_safe_mode {
            ceprintln!("Cannot run experimental commands such as \"{a0}\" in safe mode");
            return 1;
        }
        if !p.open_db(false) {
            return 1;
        }
        let mut verbose = false;
        let mut i_sample: i32 = 0;
        let mut i = 1usize;
        while i < n_arg {
            let mut z = az[i].as_str();
            if z.starts_with("--") {
                z = &z[1..];
            }
            if z.len() >= 2 && "-verbose".starts_with(z) {
                verbose = true;
            } else if z.len() >= 2 && "-sample".starts_with(z) {
                if i + 1 == n_arg {
                    ceprintln!("option requires an argument: {z}");
                    return 0;
                }
                i += 1;
                i_sample = integer_value(&az[i]) as i32;
                if !(0..=100).contains(&i_sample) {
                    ceprintln!("value out of range: {}", az[i]);
                    return 0;
                }
            } else {
                ceprintln!("unknown option: {z}");
                return 0;
            }
            i += 1;
        }
        match sqliters::core::misc_ext::expert::SqliteExpert::new(p.db()) {
            Ok(mut expert) => {
                expert.config_sample(i_sample);
                p.expert = Some(crate::ExpertInfo { expert, verbose });
            }
            Err(err) => {
                ceprintln!("sqlite3_expert_new: {err}");
            }
        }
    } else if c == b'f' && pfx(a0, "filectrl") {
        return dot_cmd_filectrl(p);
    } else if c == b'f' && pfx(a0, "fullschema") {
        let mut b_indent = 0;
        let mut b_unsafe = false;
        for a in az.iter().take(n_arg).skip(1) {
            if option_match(a, "indent") {
                b_indent = 1;
            } else if option_match(a, "unsafe") {
                b_unsafe = true;
            } else {
                ceprintln!("Usage: .fullschema ?--indent? ?--unsafe?");
                return 1;
            }
        }
        if !p.open_db(false) {
            return 1;
        }
        let unsafe_ok = b_unsafe || p.has_flag(SHFLG_SCHEMA_UNSAFE);
        let sql = "SELECT sql FROM  (SELECT sql sql, type type, tbl_name tbl_name, name name, rowid x     FROM sqlite_schema UNION ALL   SELECT sql, type, tbl_name, name, rowid FROM sqlite_temp_schema) WHERE type!='meta' AND sql NOTNULL  AND name NOT LIKE 'sqlite__%' ESCAPE '_' ORDER BY x";
        let ok = match query_text(p.db(), sql) {
            Ok(rows) => {
                for r in rows {
                    let s = shell_complete_sql(
                        &r.first().cloned().flatten().unwrap_or_default(),
                        8,
                        unsafe_ok,
                    );
                    let s = if b_indent != 0 && !s.is_empty() {
                        shell_format_schema(&s, b_indent, unsafe_ok)
                    } else {
                        s
                    };
                    p.outs(&s);
                    p.outs(";\n");
                }
                true
            }
            Err(_) => false,
        };
        if ok {
            let mut has = [false; 5];
            let mut do_stats = false;
            if let Ok(rows) = query_text(
                p.db(),
                "SELECT substr(name,12,1) FROM sqlite_schema WHERE name GLOB 'sqlite_stat[134]'",
            ) {
                for r in rows {
                    if let Some(k) = r
                        .first()
                        .cloned()
                        .flatten()
                        .and_then(|x| x.parse::<usize>().ok())
                        && k < 5
                    {
                        has[k] = true;
                        do_stats = true;
                    }
                }
            }
            if !do_stats {
                p.outs("/* No STAT tables available */\n");
            } else {
                p.outs("ANALYZE sqlite_schema;\n");
                let saved = p.mode.clone();
                p.mode.spec.b_titles = QRF_NO;
                p.mode.e_mode = MODE_INSERT;
                p.mode.spec.e_text = QRF_TEXT_SQL;
                p.mode.spec.n_char_limit = 0;
                p.mode.spec.z_row_sep = Some(";\n".to_owned());
                if has[1] {
                    p.mode.spec.z_table_name = Some("sqlite_stat1".to_owned());
                    exec_quiet(p, "SELECT * FROM sqlite_stat1");
                }
                if has[4] {
                    p.mode.spec.z_table_name = Some("sqlite_stat4".to_owned());
                    exec_quiet(p, "SELECT * FROM sqlite_stat4");
                }
                p.mode = saved;
                p.outs("ANALYZE sqlite_schema;\n");
            }
        }
    } else if c == b'h' && pfx(a0, "headers") {
        if n_arg == 2 {
            if az[1] == "always" {
                p.mode.spec.b_titles = QRF_ALWAYS;
            } else {
                p.mode.spec.b_titles = if boolean_value(&az[1]) != 0 {
                    QRF_YES
                } else {
                    QRF_NO
                };
            }
            p.mode.m_flags |= MFLG_HDR;
            p.mode.spec.e_title = mode_info(p.mode.e_mode).e_hdr;
        } else {
            ceprintln!("Usage: .headers off|on|always");
            rc = 1;
        }
    } else if c == b'h' && pfx(a0, "help") {
        if n_arg >= 2 {
            if show_help(p, Some(&az[1])) == 0 {
                p.outs(&format!("Nothing matches '{}'\n", az[1]));
            }
        } else {
            show_help(p, None);
        }
    } else if c == b'i' && pfx(a0, "import") {
        rc = crate::import::dot_cmd_import(p);
    } else if c == b'i' && pfx(a0, "imposter") {
        if !(n_arg == 3 || (n_arg == 2 && az[1].eq_ignore_ascii_case("off"))) {
            ceprint!("Usage: .imposter INDEX IMPOSTER\n       .imposter off\n");
            return 1;
        }
        if !p.open_db(false) {
            return 1;
        }
        if n_arg == 2 {
            let _ = p.db().test_control_imposter("main", 0, 1);
            return 0;
        }
        rc = dot_cmd_imposter(p, &az[1], &az[2]);
    } else if c == b'i' && (pfx(a0, "indices") || pfx(a0, "indexes")) {
        let mut all_flag = false;
        let mut sys_flag = false;
        let mut expr_flag = false;
        let mut z_pattern: Option<&str> = None;
        for (i, a) in az.iter().enumerate().take(n_arg).skip(1) {
            if a.starts_with('-') {
                let mut z = &a[1..];
                if let Some(r) = z.strip_prefix('-') {
                    z = r;
                }
                match z {
                    "all" | "a" => all_flag = true,
                    "sys" => {
                        sys_flag = true;
                        all_flag = false;
                    }
                    "expr" => {
                        expr_flag = true;
                        all_flag = false;
                    }
                    "debug" => {}
                    _ => {
                        p.dot_cmd_error(i, Some("unknown option"), None);
                        return 1;
                    }
                }
            } else if z_pattern.is_none() {
                z_pattern = Some(a);
            } else {
                p.dot_cmd_error(i, Some("unknown argument"), None);
                return 1;
            }
        }
        if !p.open_db(false) {
            return 1;
        }
        let mut sql = String::from(
            "SELECT if(t.schema='main',i.name,t.schema||'.'||i.name)\nFROM pragma_table_list t, pragma_index_list(t.name,t.schema) i\n",
        );
        let mut sep = "WHERE";
        if expr_flag {
            all_flag = false;
            sql.push_str(&format!(
                "{sep} (EXISTS(SELECT 1 FROM pragma_index_xinfo(i.name) WHERE cid=-2)\n       OR\n       EXISTS(SELECT cid FROM pragma_table_xinfo(t.name) WHERE hidden=2 INTERSECT  SELECT cid FROM pragma_index_info(i.name)))\n"
            ));
            sep = "AND";
        }
        if sys_flag {
            sql.push_str(&format!(
                "{sep} i.name LIKE 'sqlite__autoindex__%' ESCAPE '_'\n"
            ));
            sep = "AND";
        } else if !all_flag {
            sql.push_str(&format!("{sep} i.name NOT LIKE 'sqlite__%' ESCAPE '_'\n"));
            sep = "AND";
        }
        if let Some(pat) = z_pattern {
            sql.push_str(&format!(
                "{sep} i.name LIKE '%{}%'\n",
                pat.replace('\'', "''")
            ));
        }
        sql.push_str("ORDER BY 1");
        p.mode_push();
        p.mode_change(MODE_SPLIT);
        exec_quiet(p, &sql);
        p.mode_pop();
    } else if c == b'i' && pfx(a0, "intck") {
        if !p.open_db(false) {
            return 1;
        }
        let mut i_arg: i64 = 0;
        if n_arg == 2 {
            i_arg = crate::integer_value(&az[1]);
            if i_arg == 0 {
                if az[1] == "register" {
                    let _ = sqliters::core::misc_ext::intck::register(p.db(), true);
                    return 0;
                }
                i_arg = -1;
            }
        }
        if (n_arg != 1 && n_arg != 2) || i_arg < 0 {
            ceprint!("Usage: .intck STEPS_PER_UNLOCK\n");
            return 1;
        }
        rc = intck_database_cmd(p, i_arg);
    } else if c == b'l' && n >= 5 && pfx(a0, "limits") {
        if !p.open_db(false) {
            return 1;
        }
        if n_arg == 1 {
            for (i, name) in A_LIMIT.iter().enumerate() {
                let v = limit_access(p, i, None);
                p.stdouts(&format!("{name:>20} {v}\n"));
            }
        } else if n_arg > 3 {
            ceprintln!("Usage: .limit NAME ?NEW-VALUE?");
            return 1;
        } else {
            let mut i_limit: Option<usize> = None;
            for (i, name) in A_LIMIT.iter().enumerate() {
                let n2 = az[1].len();
                if name.len() >= n2 && name.as_bytes()[..n2].eq_ignore_ascii_case(az[1].as_bytes())
                {
                    if i_limit.is_none() {
                        i_limit = Some(i);
                    } else {
                        ceprintln!("ambiguous limit: \"{}\"", az[1]);
                        return 1;
                    }
                }
            }
            let Some(i_limit) = i_limit else {
                ceprintln!(
                    "unknown limit: \"{}\"\nenter \".limits\" with no arguments for a list.",
                    az[1]
                );
                return 1;
            };
            if n_arg == 3 {
                limit_access(p, i_limit, Some(integer_value(&az[2]) as i32));
            } else {
                let v = limit_access(p, i_limit, None);
                p.stdouts(&format!("{:>20} {v}\n", A_LIMIT[i_limit]));
            }
        }
    } else if c == b'l' && n > 2 && pfx(a0, "lint") {
        if !p.open_db(false) {
            return 1;
        }
        lint_dot_command(p, &az);
    } else if c == b'l' && pfx(a0, "load") {
        // shell.c.in:12146-12170
        if p.fail_if_safe_mode("cannot run .load in safe mode") {
            return 1;
        }
        if n_arg < 2 || az[1].is_empty() {
            ceprintln!("Usage: .load FILE ?ENTRYPOINT?");
            return 1;
        }
        let z_file = az[1].as_str();
        let z_proc = if n_arg >= 3 { Some(az[2].as_str()) } else { None };
        if !p.open_db(false) {
            return 1;
        }
        if let Some(db) = p.db.as_ref() {
            let _ = db.db_config_enable_load_extension(Some(true));
            let res = db.load_extension(z_file, z_proc);
            if p.b_safe_mode_persist {
                let _ = db.db_config_enable_load_extension(Some(false));
            }
            if let Err(err) = res {
                ceprintln!("Error: {}", err.message);
                rc = 1;
            }
        }
    } else if c == b'l' && pfx(a0, "log") {
        if n_arg != 2 {
            ceprintln!("Usage: .log FILENAME");
            rc = 1;
        } else {
            let mut z_file = az[1].as_str();
            if p.b_safe_mode && z_file != "on" && z_file != "off" {
                p.stdouts("cannot set .log to anything other than \"on\" or \"off\"\n");
                z_file = "off";
            }
            if z_file == "on" {
                z_file = "stdout";
            }
            let target = trace_output_file_open(p, z_file);
            *p.log_out.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = target;
        }
    } else if c == b'm' && pfx(a0, "mode") {
        rc = dot_cmd_mode(p);
    } else if c == b'n' && a0 == "nonce" {
        if n_arg != 2 {
            ceprintln!("Usage: .nonce NONCE");
            rc = 1;
        } else if p.z_nonce.as_deref() != Some(az[1].as_str()) {
            ceprintln!("line {}: incorrect nonce: \"{}\"", p.lineno, az[1]);
            p.exit_code = Some(1);
            return 1;
        } else {
            p.set_safe_mode(false);
            return 0;
        }
    } else if c == b'n' && pfx(a0, "nullvalue") {
        if n_arg == 2 {
            p.mode.spec.z_null = Some(az[1].clone());
        } else {
            ceprintln!("Usage: .nullvalue STRING");
            rc = 1;
        }
    } else if c == b'o' && pfx(a0, "open") && n >= 2 {
        let mut z_fn: Option<&str> = None;
        let mut new_flag = false;
        let mut readonly = p.b_safe_mode;
        let mut create = !p.b_safe_mode;
        let mut nofollow = false;
        let mut deser = false;
        let mut hexdb = false;
        let mut append = false;
        let mut normal = false;
        let mut zip = false;
        // (--maxsize sets p->szMax, which .open then resets to 0 before it opens the
        // database: only the command line's -maxsize limits a --deserialize database)
        let mut sz_max: i64 = 0;
        let mut i_name = 1usize;
        while i_name < n_arg {
            let z = az[i_name].as_str();
            if option_match(z, "new") {
                new_flag = true;
            } else if option_match(z, "zip") && !p.b_safe_mode {
                (deser, hexdb, append, normal, zip) = (false, false, false, false, true);
            } else if option_match(z, "append") && !p.b_safe_mode {
                (deser, hexdb, append, normal, zip) = (false, false, true, false, false);
            } else if option_match(z, "readonly") {
                readonly = true;
                create = false;
            } else if option_match(z, "exclusive") {
            } else if option_match(z, "ifexists") {
                create = false;
            } else if option_match(z, "nofollow") {
                nofollow = true;
            } else if option_match(z, "deserialize") {
                (deser, hexdb, append, normal, zip) = (true, false, false, false, false);
            } else if option_match(z, "hexdb") {
                (deser, hexdb, append, normal, zip) = (false, true, false, false, false);
            } else if option_match(z, "normal") {
                (deser, hexdb, append, normal, zip) = (false, false, false, true, false);
            } else if option_match(z, "maxsize") && i_name + 1 < n_arg {
                i_name += 1;
                sz_max = crate::integer_value(&az[i_name]);
            } else if z.starts_with('-') {
                ceprintln!("unknown option: {z}");
                return 1;
            } else if z_fn.is_some() {
                ceprintln!("extra argument: \"{z}\"");
                return 1;
            } else {
                z_fn = Some(z);
            }
            i_name += 1;
        }
        if let Some(db) = p.db.take()
            && let Err(e) = db.try_close()
        {
            ceprintln!("Error: sqlite3_close() returns 5: {e}");
        }
        let cur = p.i_aux;
        p.aux[cur].z_db_filename = None;
        p.open_readonly = readonly;
        p.open_create = create;
        p.open_flags_set = true;
        p.open_nofollow = nofollow;
        p.open_deserialize = deser;
        p.open_hexdb = hexdb;
        p.open_kind = if zip {
            crate::SHELL_OPEN_ZIPFILE
        } else if append {
            crate::SHELL_OPEN_APPENDVFS
        } else if normal {
            crate::SHELL_OPEN_NORMAL
        } else {
            crate::SHELL_OPEN_UNSPEC
        };
        let _ = sz_max;
        p.sz_max = 0;
        if z_fn.is_none() && hexdb {
            // (a --hexdb database without a file name comes from the following input lines)
            p.open_db(true);
        }
        if let Some(f) = z_fn {
            if new_flag && !p.b_safe_mode {
                let del_owned;
                let del = if let Some(r) = f.strip_prefix("file:") {
                    del_owned = shell_filename_from_uri(r);
                    del_owned.as_str()
                } else {
                    f
                };
                let _ = std::fs::remove_file(del);
                let _ = std::fs::remove_file(format!("{del}-journal"));
                let _ = std::fs::remove_file(format!("{del}-wal"));
                let _ = std::fs::remove_file(format!("{del}-shm"));
            }
            if p.b_safe_mode
                && !hexdb
                && f != ":memory:"
                && p.fail_if_safe_mode("cannot open disk-based database files in safe mode")
            {
                return 1;
            }
            p.aux[cur].z_db_filename = Some(f.to_owned());
            p.open_db(true);
        }
        if p.db.is_none() {
            p.aux[cur].z_db_filename = None;
            if !p.open_db(false) {
                return 1;
            }
        }
    } else if (c == b'o' && (pfx(a0, "output") || pfx(a0, "once")))
        || (c == b'e' && a0 == "excel")
        || (c == b'w' && a0 == "www")
    {
        rc = dot_cmd_output(p);
    } else if c == b'p' && n >= 3 && pfx(a0, "parameter") {
        if !p.open_db(false) {
            return 1;
        }
        let bind_table_init = |p: &mut ShellState| {
            let db = p.db();
            let def = db.db_config_defensive(None);
            db.db_config_defensive(Some(false));
            let wr = db.db_config_writable_schema(None);
            db.db_config_writable_schema(Some(true));
            let _ = db.execute_batch(
                "CREATE TABLE IF NOT EXISTS temp.sqlite_parameters(\n  key TEXT PRIMARY KEY,\n  value\n) WITHOUT ROWID;",
            );
            db.db_config_writable_schema(Some(wr));
            db.db_config_defensive(Some(def));
        };
        if n_arg == 2 && az[1] == "clear" {
            let _ = p
                .db()
                .execute_batch("DROP TABLE IF EXISTS temp.sqlite_parameters;");
        } else if n_arg == 2 && az[1] == "list" {
            let len = db_int(
                p.db(),
                "SELECT max(length(key)) FROM temp.sqlite_parameters;",
            )
            .min(40);
            if len > 0
                && let Ok(rows) = query_text(
                    p.db(),
                    "SELECT key, quote(value) FROM temp.sqlite_parameters;",
                )
            {
                for r in rows {
                    let k = r.first().cloned().flatten().unwrap_or_default();
                    let v = r.get(1).cloned().flatten().unwrap_or_default();
                    p.outs(&format!("{k:<w$} {v}\n", w = len as usize));
                }
            }
        } else if n_arg == 2 && az[1] == "init" {
            bind_table_init(p);
        } else if n_arg == 4 && az[1] == "set" {
            bind_table_init(p);
            let key = sql_q(&az[2]);
            let sql1 = format!(
                "REPLACE INTO temp.sqlite_parameters(key,value)VALUES({key},{});",
                az[3]
            );
            let db = p.db();
            let ok = match db.prepare(&sql1) {
                Ok(mut st) => {
                    let _ = st.step();
                    let _ = st.finalize();
                    true
                }
                Err(_) => false,
            };
            if !ok {
                let sql2 = format!(
                    "REPLACE INTO temp.sqlite_parameters(key,value)VALUES({key},{});",
                    sql_q(&az[3])
                );
                match db.prepare(&sql2) {
                    Ok(mut st) => {
                        let _ = st.step();
                        let _ = st.finalize();
                    }
                    Err(e) => {
                        let m = e.message.clone();
                        p.outs(&format!("Error: {m}\n"));
                        rc = 1;
                    }
                }
            }
        } else if n_arg == 3 && az[1] == "unset" {
            let sql = format!(
                "DELETE FROM temp.sqlite_parameters WHERE key={}",
                sql_q(&az[2])
            );
            let _ = p.db().execute_batch(&sql);
        } else {
            show_help(p, Some("parameter"));
            rc = 1;
        }
    } else if c == b'p' && n >= 3 && pfx(a0, "print") {
        let mut s = String::new();
        for (i, a) in az.iter().enumerate().take(n_arg).skip(1) {
            if i > 1 {
                s.push(' ');
            }
            s.push_str(a);
        }
        s.push('\n');
        p.outs(&s);
    } else if c == b'p' && n >= 3 && pfx(a0, "progress") {
        // shell.c.in:12424-12480 (`do_meta_command` `.progress`)
        let mut nn: i32 = 0;
        let mut flg: u32 = 0;
        let mut mx: u32 = 0;
        let mut tm: f64 = 0.0;
        let mut i = 1;
        while i < n_arg {
            let arg = az[i].as_str();
            if let Some(rest) = arg.strip_prefix('-') {
                let z = rest.strip_prefix('-').unwrap_or(rest);
                if z == "quiet" || z == "q" {
                    flg |= crate::SHELL_PROGRESS_QUIET;
                    i += 1;
                    continue;
                }
                if z == "reset" {
                    flg |= crate::SHELL_PROGRESS_RESET;
                    i += 1;
                    continue;
                }
                if z == "once" {
                    flg |= crate::SHELL_PROGRESS_ONCE;
                    i += 1;
                    continue;
                }
                if z == "timeout" {
                    if i + 1 >= n_arg {
                        p.dot_cmd_error(i, Some("missing argument"), None);
                        return 1;
                    }
                    i += 1;
                    tm = az[i].trim().parse::<f64>().unwrap_or(0.0);
                    if tm > 0.0 {
                        flg = crate::SHELL_PROGRESS_QUIET | crate::SHELL_PROGRESS_TMOUT;
                        if nn == 0 {
                            nn = 100;
                        }
                    }
                    i += 1;
                    continue;
                }
                if z == "limit" {
                    if i + 1 >= n_arg {
                        ceprintln!("Error: missing argument on --limit");
                        return 1;
                    }
                    i += 1;
                    mx = integer_value(&az[i]) as i32 as u32;
                    i += 1;
                    continue;
                }
                ceprintln!("Error: unknown option: \"{arg}\"");
                return 1;
            } else {
                nn = integer_value(arg) as i32;
                i += 1;
            }
        }
        {
            let mut ps = p.progress_state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            ps.flg_progress = flg;
            ps.mx_progress = mx;
            ps.n_progress = 0;
            ps.tm_progress = tm;
            ps.start_time = None;
        }
        if !p.open_db(false) {
            return 1;
        }
        if nn > 0 {
            p.has_progress_handler = true;
            let ps_arc = std::sync::Arc::clone(&p.progress_state);
            let out_arc = std::sync::Arc::clone(&p.out_sink);
            let _ = p.db().progress_handler(
                nn,
                Some(Box::new(move || {
                    // shell.c.in:3520-3545 (`progress_handler`)
                    let mut ps = ps_arc.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    ps.n_progress = ps.n_progress.wrapping_add(1);
                    if (ps.flg_progress & crate::SHELL_PROGRESS_TMOUT) != 0
                        && let Some(t0) = ps.start_time
                    {
                        let elapsed = t0.elapsed().as_secs_f64();
                        if elapsed >= ps.tm_progress {
                            let msg = format!("Progress timeout after {elapsed:.6} seconds\n");
                            out_arc
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .write(msg.as_bytes());
                            return true;
                        }
                    }
                    if ps.mx_progress > 0 && ps.n_progress >= ps.mx_progress {
                        let msg = format!("Progress limit reached ({})\n", ps.n_progress);
                        out_arc
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .write(msg.as_bytes());
                        if (ps.flg_progress & crate::SHELL_PROGRESS_RESET) != 0 {
                            ps.n_progress = 0;
                        }
                        if (ps.flg_progress & crate::SHELL_PROGRESS_ONCE) != 0 {
                            ps.mx_progress = 0;
                        }
                        return true;
                    }
                    if (ps.flg_progress & crate::SHELL_PROGRESS_QUIET) == 0 {
                        let msg = format!("Progress {}\n", ps.n_progress);
                        out_arc
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .write(msg.as_bytes());
                    }
                    false
                })),
            );
        } else {
            p.has_progress_handler = false;
            let _ = p.db().progress_handler(0, None);
        }
    } else if c == b'p' && pfx(a0, "prompt") {
        let mut cnt = 0usize;
        let mut no_opt = false;
        for i in 1..n_arg {
            let zf = az[i].as_str();
            if zf.starts_with('-') && !no_opt {
                let mut z = if zf.starts_with("--") { &zf[1..] } else { zf };
                if z == "-hard-reset" {
                    crate::prompt::set_env_override("SQLITE_PS1", None);
                    crate::prompt::set_env_override("SQLITE_PS2", None);
                    z = &z[5..];
                }
                if z == "-reset" {
                    p.prompts = [None, None];
                } else if z == "-show" {
                    let a = p.prompt_string(false);
                    let b = p.prompt_string(true);
                    p.stdouts(&format!("Main prompt:  '{a}'\nContinuation: '{b}'\n"));
                } else if z == "-color" {
                    crate::prompt::set_env_override("NO_COLOR", None);
                } else if z == "-no-color" {
                    crate::prompt::set_env_override("NO_COLOR", Some("1"));
                } else if z == "-" {
                    no_opt = true;
                } else {
                    p.dot_cmd_error(i, Some("unknown option"), None);
                    return 1;
                }
            } else if cnt > 1 {
                p.dot_cmd_error(i, Some("extra argument"), None);
                return 1;
            } else if !p.dot.ab_quot[i] && !zf.bytes().any(|ch| !ch.is_ascii_lowercase()) {
                p.dot_cmd_error(i, Some("use quotes around the prompt string"), None);
                rc = 1;
            } else {
                p.prompts[cnt] = Some(zf.to_owned());
                cnt += 1;
            }
        }
    } else if c == b'q' && pfx(a0, "quit") {
        rc = 2;
    } else if c == b'r' && n == 4 && a0 == "read" {
        if p.m_if != 0 {
            // (the heredoc of a skipped .read is read and discarded)
            if n_arg == 2 && is_here_doc(&az[1]) {
                capture_here_doc(p, &az[1][2..]);
            }
            return 0;
        }
        if n_arg != 2 {
            ceprintln!("Usage: .read FILE");
            return 1;
        }
        if !is_here_doc(&az[1]) && p.fail_if_safe_mode("cannot run .read in safe mode") {
            return 1;
        }
        let heredoc = if is_here_doc(&az[1]) && !az[1].starts_with('|') {
            Some(capture_here_doc(p, &az[1][2..]))
        } else {
            None
        };
        let saved_in = p.input.take();
        // (savedLineno is read after the heredoc was captured)
        let saved_lineno = p.lineno;
        if let Some(script) = heredoc {
            p.input = Some(Box::new(std::io::Cursor::new(script)));
            rc = i32::from(process_input(p, "<heredoc>"));
        } else if let Some(cmd) = az[1].strip_prefix('|') {
            match Command::new("/bin/sh")
                .arg("-c")
                .arg(cmd)
                .stdout(Stdio::piped())
                .spawn()
            {
                Ok(mut child) => {
                    let _ = p.stdout.flush();
                    if let Some(out) = child.stdout.take() {
                        p.input = Some(Box::new(BufReader::new(out)));
                        rc = i32::from(process_input(p, "<pipe>"));
                    }
                    p.input = None;
                    let _ = child.wait();
                }
                Err(_) => {
                    ceprintln!("Error: cannot open \"{}\"", az[1]);
                    rc = 1;
                }
            }
        } else {
            match crate::open_chr_source(&az[1]) {
                None => {
                    ceprintln!("Error: cannot open \"{}\"", az[1]);
                    rc = 1;
                }
                Some(r) => {
                    p.input = Some(r);
                    rc = i32::from(process_input(p, &az[1]));
                }
            }
        }
        p.input = saved_in;
        p.lineno = saved_lineno;
    } else if c == b'r' && pfx(a0, "recover") {
        if !p.open_db(false) {
            return 1;
        }
        rc = recover_database_cmd(p, az);
    } else if c == b'r' && n >= 3 && pfx(a0, "restore") {
        if p.fail_if_safe_mode("cannot run .restore in safe mode") {
            return 1;
        }
        let (z_src, z_db) = if n_arg == 2 {
            (az[1].as_str(), "main")
        } else if n_arg == 3 {
            (az[2].as_str(), az[1].as_str())
        } else {
            ceprintln!("Usage: .restore ?DB? FILE");
            return 1;
        };
        // shell.c.in:12690 (trunk b67e86f): fail on non-existing source file instead of creating one.
        let src = match Connection::open_with_flags(
            z_src,
            OpenFlags(OpenFlags::READWRITE.0 | OpenFlags::URI.0),
        ) {
            Ok(s) => s,
            Err(_) => {
                ceprintln!("Error: cannot open \"{z_src}\"");
                return 1;
            }
        };
        if !p.open_db(false) {
            return 1;
        }
        match run_backup(&src, "main", p.db(), z_db, true) {
            Ok(()) => rc = 0,
            Err((code, msg)) => {
                if code == 5 || code == 6 {
                    ceprintln!("Error: source database is busy");
                } else {
                    ceprintln!("Error: {msg}");
                }
                rc = 1;
            }
        }
        let _ = src.try_close();
    } else if c == b's' && (pfx(a0, "scanstats") || pfx(a0, "scanstatus")) {
        if n_arg == 2 {
            p.mode.scanstats_on = match az[1].as_str() {
                "vm" => 3,
                "est" => 2,
                other => boolean_value(other) as u8,
            };
            if !p.open_db(false) {
                return 1;
            }
            let _ = p
                .db()
                .db_config_stmt_scanstatus(Some(p.mode.scanstats_on != 0));
            if !sqliters::types::stmt_scanstatus_enabled() {
                ceprintln!("Warning: .scanstats not available in this build.");
            } else if !sqliters::types::bytecode_vtab_enabled() && p.mode.scanstats_on == 3 {
                ceprintln!("Warning: \".scanstats vm\" not available in this build.");
            }
        } else {
            ceprintln!("Usage: .scanstats on|off|est");
            rc = 1;
        }
    } else if c == b's' && pfx(a0, "schema") {
        rc = dot_cmd_schema(p);
    } else if (c == b's' && n == 11 && pfx(a0, "selecttrace"))
        || (c == b't' && n == 9 && pfx(a0, "treetrace"))
    {
        let mask = if n_arg >= 2 {
            integer_value(&az[1]) as u32
        } else {
            u32::MAX
        };
        sqliters::types::set_tree_trace(mask);
    } else if c == b's' && n >= 4 && pfx(a0, "selftest") {
        return dot_cmd_selftest(p);
    } else if c == b's' && pfx(a0, "separator") {
        if !(2..=3).contains(&n_arg) {
            ceprintln!("Usage: .separator COL ?ROW?");
            rc = 1;
        }
        if n_arg >= 2 {
            p.mode.spec.z_column_sep = Some(az[1].clone());
        }
        if n_arg >= 3 {
            p.mode.spec.z_row_sep = Some(az[2].clone());
        }
    } else if c == b's' && n >= 4 && pfx(a0, "sha3sum") {
        if !p.open_db(false) {
            return 1;
        }
        rc = dot_cmd_sha3sum(p, &az);
    } else if c == b's' && (pfx(a0, "shell") || pfx(a0, "system")) {
        if p.fail_if_safe_mode(&format!("cannot run .{a0} in safe mode")) {
            return 1;
        }
        if n_arg < 2 {
            ceprintln!("Usage: .system COMMAND");
            return 1;
        }
        let mut cmd = String::new();
        for (i, a) in az.iter().enumerate().take(n_arg).skip(1) {
            if i > 1 {
                cmd.push(' ');
            }
            if a.contains(' ') {
                cmd.push_str(&format!("\"{a}\""));
            } else {
                cmd.push_str(a);
            }
        }
        // (system() shares the stdio of the shell: nothing buffered here may come later.)
        let x = match Command::new("/bin/sh").arg("-c").arg(&cmd).status() {
            Ok(st) => {
                use std::os::unix::process::ExitStatusExt;
                st.into_raw()
            }
            Err(_) => -1,
        };
        if x != 0 {
            ceprintln!("System command returns {x}");
        }
    } else if c == b's' && pfx(a0, "show") {
        if n_arg != 1 {
            ceprintln!("Usage: .show");
            return 1;
        }
        const BOOL: [&str; 4] = ["off", "on", "trigger", "full"];
        let m = &p.mode;
        let mut s = String::new();
        s.push_str(&format!(
            "{:>12.12}: {}\n",
            "echo",
            BOOL[usize::from(m.m_flags & MFLG_ECHO != 0)]
        ));
        s.push_str(&format!(
            "{:>12.12}: {}\n",
            "eqp",
            BOOL[usize::from(m.auto_eqp & 3)]
        ));
        s.push_str(&format!(
            "{:>12.12}: {}\n",
            "explain",
            if m.auto_explain != 0 { "auto" } else { "off" }
        ));
        s.push_str(&format!(
            "{:>12.12}: {}\n",
            "headers",
            if m.spec.b_titles == QRF_ALWAYS {
                "always"
            } else {
                BOOL[usize::from(m.spec.b_titles == QRF_YES)]
            }
        ));
        let name = mode_info(m.e_mode).name;
        if matches!(
            m.spec.e_style,
            QRF_STYLE_COLUMN | QRF_STYLE_BOX | QRF_STYLE_TABLE | QRF_STYLE_MARKDOWN
        ) {
            s.push_str(&format!(
                "{:>12.12}: {name} --wrap {} --wordwrap {} --{}quote\n",
                "mode",
                m.spec.n_wrap,
                if m.spec.b_word_wrap == QRF_YES {
                    "on"
                } else {
                    "off"
                },
                if m.spec.e_text == QRF_TEXT_SQL {
                    ""
                } else {
                    "no"
                }
            ));
        } else {
            s.push_str(&format!("{:>12.12}: {name}\n", "mode"));
        }
        s.push_str(&format!(
            "{:>12.12}: {}\n",
            "nullvalue",
            c_string(m.spec.z_null.as_deref().unwrap_or(""))
        ));
        s.push_str(&format!(
            "{:>12.12}: {}\n",
            "output",
            if p.outfile.is_empty() {
                "stdout"
            } else {
                &p.outfile
            }
        ));
        s.push_str(&format!(
            "{:>12.12}: {}\n",
            "colseparator",
            c_string(m.spec.z_column_sep.as_deref().unwrap_or(""))
        ));
        s.push_str(&format!(
            "{:>12.12}: {}\n",
            "rowseparator",
            c_string(m.spec.z_row_sep.as_deref().unwrap_or(""))
        ));
        s.push_str(&format!("{:>12.12}:", "stats"));
        if p.m_stats == 0 {
            s.push_str(" off\n");
        } else {
            let mut ms = p.m_stats;
            if ms & CLISTAT_ALL == CLISTAT_ALL {
                s.push_str(" all");
                ms &= !CLISTAT_ALL;
            }
            if ms & CLISTAT_ON == CLISTAT_ON {
                s.push_str(" on");
                ms &= !CLISTAT_ON;
            }
            if ms & CLISTAT_XSTMT != 0 {
                s.push_str(" xstmt");
            } else if ms & CLISTAT_STMT != 0 {
                s.push_str(" stmt");
            } else if ms & CLISTAT_VMSTEP != 0 {
                s.push_str(" vmstep");
            }
            if ms & CLISTAT_XMEM != 0 {
                s.push_str(" xmem");
            } else if ms & CLISTAT_MEM != 0 {
                s.push_str(" mem");
            }
            if ms & CLISTAT_IO != 0 {
                s.push_str(" io");
            }
            if ms & CLISTAT_ZIPVFS != 0 {
                s.push_str(" zipvfs");
            }
            if ms & CLISTAT_RESET != 0 {
                s.push_str(" reset");
            }
            s.push('\n');
        }
        s.push_str(&format!("{:>12.12}: ", "width"));
        for w in &m.spec.a_width {
            s.push_str(&format!("{w} "));
        }
        s.push('\n');
        s.push_str(&format!(
            "{:>12.12}: {}\n",
            "filename",
            p.db_filename().unwrap_or("")
        ));
        p.outs(&s);
    } else if c == b's' && pfx(a0, "stats") {
        let saved = p.m_stats;
        if n_arg == 1 {
            p.m_stats = CLISTAT_ALL;
            display_stats(p, None);
            p.m_stats = saved;
            return 0;
        }
        let mut m_new = 0u8;
        let mut b_once = false;
        for ii in 1..n_arg {
            let mut z = az[ii].as_str();
            if z.starts_with('-') {
                z = &z[1..];
                if z.starts_with('-') && z.len() > 1 {
                    z = &z[1..];
                }
            }
            match z {
                "stmt" => m_new |= CLISTAT_STMT | CLISTAT_VMSTEP,
                "xstmt" => m_new |= CLISTAT_STMT | CLISTAT_XSTMT | CLISTAT_VMSTEP,
                "vmstep" => m_new |= CLISTAT_VMSTEP,
                "mem" => m_new |= CLISTAT_MEM,
                "xmem" => m_new |= CLISTAT_XMEM | CLISTAT_MEM,
                "io" => {
                    // shell.c.in:10538 (trunk fdce23b): Linux-only check applies to "io", not "all".
                    #[cfg(not(target_os = "linux"))]
                    {
                        p.dot_cmd_error(ii, Some("available only on Linux"), None);
                        return 1;
                    }
                    #[cfg(target_os = "linux")]
                    {
                        m_new |= CLISTAT_IO;
                    }
                }
                "all" => m_new |= CLISTAT_ALL,
                "reset" => m_new |= CLISTAT_RESET,
                "once" => b_once = true,
                "on" | "yes" | "ON" | "YES" => m_new |= CLISTAT_ON,
                "off" | "no" | "OFF" | "NO" => m_new = 0,
                _ if z.as_bytes().first().is_some_and(u8::is_ascii_digit) => {
                    if boolean_value(z) != 0 {
                        m_new |= CLISTAT_ON;
                    } else {
                        m_new = 0;
                    }
                }
                _ => {
                    p.dot_cmd_error(ii, Some("unknown argument"), None);
                    return 1;
                }
            }
        }
        p.m_stats = m_new;
        if b_once {
            display_stats(p, None);
            p.m_stats = saved;
        }
    } else if c == b't' && n > 1 && pfx(a0, "tables") {
        let z_pattern = if n_arg > 1 {
            Some(az[1].as_str())
        } else {
            None
        };
        if !p.open_db(false) {
            return 1;
        }
        let dbs = match database_list(p.db()) {
            Ok(d) => d,
            Err(e) => {
                ceprintln!("Error: {}", e.message);
                return 1;
            }
        };
        let mut sql = String::new();
        for (name, _) in &dbs {
            if !sql.is_empty() {
                sql.push_str(" UNION ALL ");
            }
            if name.eq_ignore_ascii_case("main") {
                sql.push_str("SELECT name FROM ");
            } else {
                sql.push_str(&format!("SELECT {}||'.'||name FROM ", sql_q(name)));
            }
            sql.push_str(&format!("{}.sqlite_schema", sql_w(name)));
            sql.push_str(
                " WHERE type IN ('table','view')   AND name NOT LIKE 'sqlite__%' ESCAPE '_'",
            );
            if let Some(pat) = z_pattern {
                sql.push_str(&format!(" AND name LIKE {}", sql_q(pat)));
            }
        }
        sql.push_str(" ORDER BY 1");
        p.mode_push();
        p.mode_change(MODE_SPLIT);
        exec_quiet(p, &sql);
        p.mode_pop();
    } else if c == b't' && a0 == "testcase" {
        rc = dot_cmd_testcase(p);
    } else if c == b't' && n >= 8 && pfx(a0, "testctrl") {
        rc = dot_cmd_testctrl(p);
    } else if c == b't' && n > 4 && pfx(a0, "timeout") {
        if !p.open_db(false) {
            return 1;
        }
        p.busy_timeout = if n_arg >= 2 { integer_value(&az[1]) } else { 0 };
        let _ = p.db().busy_timeout(p.busy_timeout.max(0) as u64);
    } else if c == b't' && n >= 5 && pfx(a0, "timer") {
        if n_arg == 2 {
            p.enable_timer = if az[1] == "once" {
                1
            } else {
                2 * boolean_value(&az[1]) as u8
            };
        } else {
            ceprintln!("Usage: .timer on|off|once");
            rc = 1;
        }
    } else if c == b't' && pfx(a0, "trace") {
        let mut m_type = 0u32;
        if !p.open_db(false) {
            return 1;
        }
        for z in az.iter().take(n_arg).skip(1) {
            if z.starts_with('-') {
                if option_match(z, "expanded") {
                    p.e_trace_type = crate::SHELL_TRACE_EXPANDED;
                } else if option_match(z, "plain") {
                    p.e_trace_type = crate::SHELL_TRACE_PLAIN;
                } else if cfg!(feature = "normalize") && option_match(z, "normalized") {
                    #[cfg(feature = "normalize")]
                    {
                        p.e_trace_type = crate::SHELL_TRACE_NORMALIZED;
                    }
                } else if option_match(z, "profile") {
                    m_type |= sqliters::core::TRACE_PROFILE;
                } else if option_match(z, "row") {
                    m_type |= sqliters::core::TRACE_ROW;
                } else if option_match(z, "stmt") {
                    m_type |= sqliters::core::TRACE_STMT;
                } else if option_match(z, "close") {
                    m_type |= sqliters::core::TRACE_CLOSE;
                } else {
                    ceprintln!("Unknown option \"{z}\" on \".trace\"");
                    return 1;
                }
            } else {
                // output_file_close(p->traceOut); p->traceOut = output_file_open(p, z);
                p.trace_out = trace_output_file_open(p, z);
            }
        }
        let Some(db) = p.db.as_ref() else { return 1 };
        match p.trace_out.clone() {
            None => {
                let _ = db.trace_v2(0, None);
            }
            Some(out) => {
                if m_type == 0 {
                    m_type = sqliters::core::TRACE_STMT;
                }
                let e_trace_type = p.e_trace_type;
                let _ = db.trace_v2(
                    m_type,
                    Some(Box::new(move |ev| crate::sql_trace_callback(&out, e_trace_type, ev))),
                );
            }
        }
    } else if c == b'v' && pfx(a0, "version") {
        p.outs(&format!("SQLite {SQLITE_VERSION} {}\n", crate::source_id()));
        // (The C shell names its compiler here, e.g. "gcc-15.2.0 (64-bit)".)
        p.outs("rustc (64-bit)\n");
    } else if c == b'v' && pfx(a0, "vfsinfo") {
        return dot_cmd_vfsinfo(p, az, n_arg);
    } else if c == b'v' && pfx(a0, "vfslist") {
        return dot_cmd_vfslist(p);
    } else if c == b'v' && pfx(a0, "vfsname") {
        return dot_cmd_vfsname(p, az, n_arg);
    } else if c == b'w' && pfx(a0, "wheretrace") {
        let mask = if n_arg >= 2 {
            integer_value(&az[1]) as u32
        } else {
            u32::MAX
        };
        sqliters::types::set_where_trace(mask);
    } else if c == b'w' && pfx(a0, "width") {
        let mut a = Vec::new();
        for j in 1..n_arg {
            let w = integer_value(&az[j]).clamp(-QRF_MAX_WIDTH, QRF_MAX_WIDTH);
            a.push(w as i16);
        }
        p.mode.spec.a_width = a;
    } else {
        ceprintln!(
            "Error: unknown command or invalid arguments:  \"{a0}\". Enter \".help\" for help"
        );
        rc = 1;
    }
    rc
}

/// `sqlite3_db_config()` for the `.dbconfig` option at index `ii`: sets it when `set` is
/// given and returns the current value. Options the core has no switch for are kept as
/// shell-side copies (they do not change the core's behaviour).
fn dbconfig_access(p: &mut ShellState, ii: usize, set: Option<i32>) -> i32 {
    let b = set.map(|v| v != 0);
    match A_DBCONFIG[ii] {
        "defensive" => i32::from(p.db().db_config_defensive(b)),
        "dqs_dml" => i32::from(p.db().db_config_dqs_dml(b)),
        "no_ckpt_on_close" => {
            let enabled = set.filter(|&v| v >= 0).map(|v| v > 0);
            i32::from(p.db().db_config_no_ckpt_on_close(enabled))
        }
        "enable_trigger" => i32::from(p.db().db_config_enable_trigger(b)),
        "enable_qpsg" => i32::from(p.db().db_config_enable_qpsg(b)),
        "trigger_eqp" => i32::from(p.db().db_config_trigger_eqp(b)),
        "stmt_scanstatus" => {
            if sqliters::types::stmt_scanstatus_enabled() {
                i32::from(p.db().db_config_stmt_scanstatus(b))
            } else {
                0
            }
        }
        "enable_view" => i32::from(p.db().db_config_enable_view(b)),
        "trusted_schema" => {
            if let Some(v) = b {
                let _ = p.db().set_trusted_schema(v);
            }
            i32::from(p.db().trusted_schema().unwrap_or(false))
        }
        "enable_fkey" => {
            if let Some(v) = b {
                let _ = p.db().execute_batch(if v {
                    "PRAGMA foreign_keys=ON"
                } else {
                    "PRAGMA foreign_keys=OFF"
                });
            }
            db_int(p.db(), "PRAGMA foreign_keys") as i32
        }
        "writable_schema" => i32::from(p.db().db_config_writable_schema(b)),
        #[cfg(feature = "debug")]
        "vdbe_trace" => i32::from(p.db().db_config_vdbe_trace(b)),
        "fts3_tokenizer" => i32::from(p.db().db_config_enable_fts3_tokenizer(b)),
        "reverse_scanorder" => {
            if let Some(v) = b {
                let _ = p.db().execute_batch(if v {
                    "PRAGMA reverse_unordered_selects=ON"
                } else {
                    "PRAGMA reverse_unordered_selects=OFF"
                });
            }
            db_int(p.db(), "PRAGMA reverse_unordered_selects") as i32
        }
        "legacy_alter_table" => {
            if let Some(v) = b {
                let _ = p.db().execute_batch(if v {
                    "PRAGMA legacy_alter_table=ON"
                } else {
                    "PRAGMA legacy_alter_table=OFF"
                });
            }
            db_int(p.db(), "PRAGMA legacy_alter_table") as i32
        }
        _ => {
            if let Some(v) = set {
                p.dbcfg_shadow[ii] = i32::from(v != 0);
            }
            p.dbcfg_shadow[ii]
        }
    }
}

/// `sqlite3_limit()` for the `.limit` entry at index `i`.
fn limit_access(p: &mut ShellState, i: usize, set: Option<i32>) -> i32 {
    // shell.c's aLimit[]: display order, with each name's SQLITE_LIMIT_* code. `.limit` calls
    // sqlite3_limit() on the connection (which caps and clamps the value) and reads it back.
    const LIMIT_CODE: [i32; 17] = [0, 1, 2, 3, 12, 4, 5, 6, 7, 8, 9, 10, 11, 13, 14, 15, 16];
    let code = LIMIT_CODE[i];
    let db = p.db();
    if let Some(v) = set {
        db.limit(code, v);
    }
    let v = db.limit(code, -1);
    p.limits[i] = v;
    #[cfg(unix)]
    if i == 0 {
        p.fsdir_max_length.store(v, std::sync::atomic::Ordering::Relaxed);
    }
    v
}
