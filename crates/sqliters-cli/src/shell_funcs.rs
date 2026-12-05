//! Small SQL functions the SQLite shell registers in `open_db()` (shell.c.in, 3.54.1):
//! strtod(X), dtostr(X[,N]) and usleep(X), plus ext/misc/strdup.c's strdup(X).
use sqliters::{Connection, FunctionFlags, Result, RuntimeValue, SqliteError, Value};

/// C `strtod(z, 0)` (glibc): the longest prefix that is a number; 0.0 when there is none.
fn c_strtod(z: &[u8]) -> f64 {
    let mut i = 0;
    while i < z.len() && matches!(z[i], b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
        i += 1;
    }
    let mut neg = false;
    if i < z.len() && (z[i] == b'+' || z[i] == b'-') {
        neg = z[i] == b'-';
        i += 1;
    }
    let rest = &z[i..];
    let lower: Vec<u8> = rest.iter().take(8).map(u8::to_ascii_lowercase).collect();
    let v = if lower.starts_with(b"inf") {
        f64::INFINITY
    } else if lower.starts_with(b"nan") {
        f64::NAN
    } else if lower.len() >= 2 && lower[0] == b'0' && lower[1] == b'x' && rest.get(2).is_some_and(|c| c.is_ascii_hexdigit() || (*c == b'.' && rest.get(3).is_some_and(u8::is_ascii_hexdigit))) {
        hex_float(&rest[2..])
    } else {
        // [digits][.digits][e[+-]digits] with at least one mantissa digit
        let mut j = 0;
        let mut digits = 0;
        while j < rest.len() && rest[j].is_ascii_digit() {
            j += 1;
            digits += 1;
        }
        if j < rest.len() && rest[j] == b'.' {
            j += 1;
            while j < rest.len() && rest[j].is_ascii_digit() {
                j += 1;
                digits += 1;
            }
        }
        if digits == 0 {
            return 0.0;
        }
        if j < rest.len() && (rest[j] == b'e' || rest[j] == b'E') {
            let mut k = j + 1;
            if k < rest.len() && (rest[k] == b'+' || rest[k] == b'-') {
                k += 1;
            }
            if k < rest.len() && rest[k].is_ascii_digit() {
                while k < rest.len() && rest[k].is_ascii_digit() {
                    k += 1;
                }
                j = k;
            }
        }
        let text = String::from_utf8_lossy(&rest[..j]);
        let text = if text.starts_with('.') { format!("0{text}") } else { text.into_owned() };
        text.parse::<f64>().unwrap_or(0.0)
    };
    if neg { -v } else { v }
}

/// The value of hex digits [.hex digits] [p[+-]digits] (after "0x").
fn hex_float(z: &[u8]) -> f64 {
    let mut mant: u128 = 0;
    let mut exp: i64 = 0;
    let mut i = 0;
    let mut seen_point = false;
    while i < z.len() {
        let c = z[i];
        if c == b'.' && !seen_point {
            seen_point = true;
        } else if let Some(d) = (c as char).to_digit(16) {
            if mant >> 120 == 0 {
                mant = (mant << 4) | u128::from(d);
                if seen_point {
                    exp -= 4;
                }
            } else if !seen_point {
                exp += 4;
            }
        } else {
            break;
        }
        i += 1;
    }
    if i < z.len() && (z[i] == b'p' || z[i] == b'P') {
        let mut k = i + 1;
        let mut eneg = false;
        if k < z.len() && (z[k] == b'+' || z[k] == b'-') {
            eneg = z[k] == b'-';
            k += 1;
        }
        if k < z.len() && z[k].is_ascii_digit() {
            let mut e: i64 = 0;
            while k < z.len() && z[k].is_ascii_digit() {
                e = (e * 10 + i64::from(z[k] - b'0')).min(100_000);
                k += 1;
            }
            exp += if eneg { -e } else { e };
        }
    }
    (mant as f64) * 2f64.powi(exp.clamp(-2000, 2000) as i32)
}

/// C `snprintf("%#+.*e", n, r)`
fn c_dtostr(r: f64, n: usize) -> String {
    if r.is_infinite() {
        return if r < 0.0 { "-inf".to_owned() } else { "+inf".to_owned() };
    }
    if r.is_nan() {
        return if r.is_sign_negative() { "-nan".to_owned() } else { "+nan".to_owned() };
    }
    let s = format!("{:+.*e}", n, r);
    let (mant, exp) = s.split_once('e').unwrap_or((&s, "0"));
    let e: i32 = exp.parse().unwrap_or(0);
    format!("{mant}e{}{:02}", if e < 0 { '-' } else { '+' }, e.unsigned_abs())
}

/// shell_prompt_test(PROMPT,PRIOR,FILENAME,FLAGS) (`shellExpandPrompt()`), registered with
/// any number of arguments.
pub(crate) fn register_prompt_test(db: &Connection, env: crate::prompt::SharedPromptEnv) -> Result<()> {
    db.create_scalar_function("shell_prompt_test", -1, FunctionFlags::NONE, move |args| {
        let text = |v: &Value| match v {
            Value::Null => None,
            other => Some(other.to_text_lossy()),
        };
        let texts: Vec<Option<String>> = args.iter().take(3).map(|a| text(&a.value)).collect();
        let flags = args.get(3).map_or(0, |a| a.value.to_integer_lossy() as i32);
        let env = env.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(match crate::prompt::shell_expand_prompt(&env, &texts, flags) {
            Some(z) => RuntimeValue::plain(Value::Text(z)),
            None => RuntimeValue::null(),
        })
    })
}

/// `editFunc()`: edit(VALUE[,EDITOR]) writes VALUE to a temporary file, runs EDITOR (else
/// $VISUAL) on it with system(), and returns the file's new content (a BLOB for a BLOB,
/// otherwise text, with CR LF turned back into LF unless VALUE held CR LF).
fn edit_func(args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let fail = |msg: &str| Err(SqliteError::new(sqliters::ErrorCode::Error, msg));
    let z_editor = if args.len() == 2 {
        match &args[1].value {
            Value::Null => None,
            v => Some(v.to_text_lossy()),
        }
    } else {
        std::env::var_os("VISUAL").map(|v| v.to_string_lossy().into_owned())
    };
    let Some(z_editor) = z_editor else {
        return fail("no editor for edit()");
    };
    if matches!(args[0].value, Value::Null) {
        return fail("NULL input to edit()");
    }
    // (SQLITE_FCNTL_TEMPFILENAME: a name in the VFS's temporary directory)
    let mut r = [0u8; 8];
    sqliters::types::prng::randomness(&mut r);
    let dir = sqliters::vfs::temporary_directory()
        .map_or_else(std::env::temp_dir, std::path::PathBuf::from);
    let z_temp_file = dir.join(format!("etilqs_{:x}", u64::from_ne_bytes(r)));
    let result = (|| {
        let b_bin = matches!(args[0].value, Value::Blob(_));
        let (data, has_crlf) = match &args[0].value {
            Value::Blob(b) => (b.clone(), false),
            v => {
                let t = v.to_text_lossy();
                let crlf = t.contains("\r\n");
                (t.into_bytes(), crlf)
            }
        };
        if std::fs::write(&z_temp_file, &data).is_err() {
            return fail("edit() cannot open temp file");
        }
        let z_cmd = format!("{z_editor} \"{}\"", z_temp_file.display());
        let ok = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&z_cmd)
            .status()
            .is_ok_and(|st| st.success());
        if !ok {
            return fail("EDITOR returned non-zero");
        }
        let Ok(mut p) = std::fs::read(&z_temp_file) else {
            return fail("edit() cannot reopen temp file after edit");
        };
        if b_bin {
            return Ok(RuntimeValue::plain(Value::Blob(p)));
        }
        if !has_crlf {
            // (a new CR LF goes back to LF)
            let mut j = 0;
            let mut i = 0;
            while i < p.len() {
                if p[i] == b'\r' && p.get(i + 1) == Some(&b'\n') {
                    i += 1;
                }
                p[j] = p[i];
                j += 1;
                i += 1;
            }
            p.truncate(j);
        }
        Ok(RuntimeValue::plain(Value::Text(String::from_utf8_lossy(&p).into_owned())))
    })();
    let _ = std::fs::remove_file(&z_temp_file);
    result
}

/// edit(VALUE) and edit(VALUE,EDITOR) (registered unless the system has no system()).
pub(crate) fn register_edit(db: &Connection) -> Result<()> {
    for n_arg in [1, 2] {
        db.create_scalar_function("edit", n_arg, FunctionFlags::NONE, edit_func)?;
    }
    Ok(())
}

pub(crate) fn register_shell_funcs(db: &Connection) -> Result<()> {
    db.create_scalar_function("strtod", 1, FunctionFlags::NONE, |args| {
        let z = match &args[0].value {
            Value::Null => return Ok(RuntimeValue::null()),
            Value::Blob(b) => b.clone(),
            other => other.to_text_lossy().into_bytes(),
        };
        let z: Vec<u8> = z.into_iter().take_while(|&c| c != 0).collect();
        Ok(RuntimeValue::plain(Value::real(c_strtod(&z))))
    })?;
    for n_arg in [1, 2] {
        db.create_scalar_function("dtostr", n_arg, FunctionFlags::NONE, |args| {
            let r = args[0].value.to_real_lossy();
            // (shell.c.in:2074: the second argument is read as 64 bits before it is clamped)
            let nn = if args.len() >= 2 { args[1].value.to_integer_lossy() } else { 26 };
            Ok(RuntimeValue::plain(Value::Text(c_dtostr(r, nn.clamp(1, 350) as usize))))
        })?;
    }
    db.create_scalar_function("usleep", 1, FunctionFlags::NONE, |args| {
        let sleep = args[0].value.to_integer_lossy() as i32;
        // sqlite3_sleep(sleep/1000): milliseconds
        let ms = sleep / 1000;
        if ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(ms as u64));
        }
        Ok(RuntimeValue::plain(Value::Integer(i64::from(sleep))))
    })?;
    // ext/misc/strdup.c
    db.create_scalar_function("strdup", 1, FunctionFlags::NONE, |args| {
        Ok(match &args[0].value {
            Value::Null => RuntimeValue::null(),
            Value::Blob(b) => RuntimeValue::plain(Value::Blob(b.clone())),
            other => {
                let t = other.to_text_lossy();
                RuntimeValue::plain(Value::Text(t.split('\0').next().unwrap_or("").to_owned()))
            }
        })
    })?;
    Ok(())
}

/// `capable(X)` (shell.c.in:1913 `shellCapable()`): true if the build has capability X: a
/// VFS, a function, a module or a compile-time option of that name, or one of the special
/// names "vtab", "fkey", "load_ext", "unsafe" and "unsafe-testing".
/// `state` is bit 0: `p->bSafeMode`, bit 1: `SHFLG_TestingMode`.
pub(crate) fn register_capable(db: &Connection, state: std::sync::Arc<std::sync::atomic::AtomicU8>) -> Result<()> {
    db.register_scoped_scalar_function("capable", 1, FunctionFlags::NONE, move |args, mut sql| {
        if matches!(args[0].value, Value::Null) {
            return Ok(RuntimeValue::null());
        }
        let z = args[0].value.to_text_lossy();
        let st = state.load(std::sync::atomic::Ordering::Relaxed);
        let ci = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
        let mut res = false;
        let mut invert = false;
        let mut z_name = z.as_str();
        'finished: {
            // Check available VFS names (the unix VFSes and the memdb VFS)
            if ["unix", "unix-dotfile", "unix-excl", "unix-none", "memdb"].iter().any(|v| ci(z_name, v)) {
                res = true;
                break 'finished;
            }
            // Special case:  capable('unsafe') is true if not in safe mode
            if ci(z_name, "unsafe") && st & 1 == 0 {
                res = true;
                break 'finished;
            }
            // Special case:  capable('unsafe-testing') is true if the CLI was launched
            // with the --unsafe-testing flag
            if ci(z_name, "unsafe-testing") {
                res = st & 2 != 0;
                break 'finished;
            }
            // Check special cases like "vtab" and "fkey"
            for (from, to) in [("vtab", "OMIT_VIRTUALTABLE"), ("fkey", "OMIT_FOREIGN_KEY"), ("load_ext", "OMIT_LOAD_EXTENSION")] {
                if ci(z_name, from) {
                    z_name = to;
                    invert = true;
                    break;
                }
            }
            // Run pragmas listing compile-time options, virtual tables, and functions
            let Some(sql) = sql.as_mut() else { break 'finished };
            for q in ["PRAGMA compile_options", "PRAGMA module_list", "PRAGMA function_list"] {
                if let Ok(r) = sql.run_one(q)
                    && r.rows.iter().any(|row| row.get(0).is_some_and(|v| ci(z_name, &v.to_text_lossy())))
                {
                    res = true;
                    break;
                }
            }
        }
        if invert {
            res = !res;
        }
        Ok(RuntimeValue::plain(Value::Integer(i64::from(res))))
    })
}

/// `dualrep(X)` (shell.c.in:5426): returns X.  C returns a value that is both numeric and
/// text at the same time; the core's value type cannot hold both, so X is returned as is.
pub(crate) fn register_dualrep(db: &Connection) -> Result<()> {
    db.create_scalar_function("dualrep", 1, FunctionFlags::NONE, |args| Ok(args[0].clone()))
}

/// ext/misc/tryeval.c: `tryeval(SQL...)` and `expire(V[,N])`.
pub(crate) fn register_tryeval(db: &Connection) -> Result<()> {
    // 2cb96ee: the nesting depth of tryeval() is limited to 10 ("tryeval-extension-depth" client
    // data of the connection in C).
    let depth_cell = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
    db.register_scoped_scalar_function("tryeval", -1, FunctionFlags::NONE, move |args, mut sql| {
        let mut b_fail = false;
        let Some(sql) = sql.as_mut() else { return Ok(RuntimeValue::null()) };
        let prior = depth_cell.load(std::sync::atomic::Ordering::SeqCst);
        let depth = prior + 1;
        if depth > 10 {
            return Err(SqliteError::new(sqliters::ErrorCode::Error, "tryeval() nested too deep"));
        }
        depth_cell.store(depth, std::sync::atomic::Ordering::SeqCst);
        let result = (|| {
        for a in args {
            if matches!(a.value, Value::Null) {
                continue;
            }
            let z_sql = a.value.to_text_lossy();
            if z_sql == "FAIL" {
                b_fail = true;
                continue;
            }
            match sql.run_one(&z_sql) {
                Ok(q) => {
                    let first = q.rows.iter().find_map(|row| row.get(0).filter(|v| !matches!(v, Value::Null)));
                    if let Some(v) = first {
                        return Ok(RuntimeValue::plain(v.clone()));
                    }
                    if b_fail && let Some(e) = q.step_error {
                        return Err(e);
                    }
                }
                Err(e) => {
                    if b_fail {
                        return Err(e);
                    }
                }
            }
        }
        Ok(RuntimeValue::null())
        })();
        depth_cell.store(prior, std::sync::atomic::Ordering::SeqCst);
        result
    })?;
    // (SQLITE_TESTCTRL_EXPIRE_STMTS is not available: the argument is returned as is.)
    for n_arg in [1, 2] {
        db.create_scalar_function("expire", n_arg, FunctionFlags::DETERMINISTIC, |args| Ok(args[0].clone()))?;
    }
    Ok(())
}
