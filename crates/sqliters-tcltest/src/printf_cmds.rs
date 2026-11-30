//! test1.c's `sqlite3_mprintf_*` / `sqlite3_snprintf_*` commands: `sqlite3_mprintf()` called
//! with C variadic arguments. The printf engine of the crate runs in its SQL-function form, so
//! each C argument becomes the SQL value that conversion consumes the same way: an `int` read
//! by `%x`/`%o`/`%u` is an `unsigned int`, a `%c` takes a character, `%n` writes nothing.

use sqliters_types::Value;

use crate::expr::{parse_tcl_float, parse_tcl_int};
use crate::interp::{TclControl, TclResult};

/// One variadic argument as the C caller passes it.
#[derive(Clone, Debug)]
enum CArg {
    /// `int`
    Int(i32),
    /// `sqlite_int64` / `long int`
    Wide(i64),
    Dbl(f64),
    /// `char *` (NULL for `None`)
    Str(Option<String>),
}

impl CArg {
    fn int_bits(&self) -> i64 {
        match *self {
            CArg::Int(i) => i64::from(i),
            CArg::Wide(i) => i,
            CArg::Dbl(d) => d as i64,
            CArg::Str(_) => 0,
        }
    }
}

/// The SQL values `sqlite3_str_vappendf` would read from `args` for `fmt` (va_arg per
/// conversion, printf.c).
fn values_for(fmt: &[u8], args: &[CArg]) -> Vec<Value> {
    let mut out = Vec::new();
    let mut next = args.iter();
    let mut take = || next.next().cloned();
    let n = fmt.len();
    let at = |i: usize| if i < n { fmt[i] } else { 0 };
    let mut i = 0usize;
    while i < n {
        if fmt[i] != b'%' {
            i += 1;
            continue;
        }
        i += 1;
        // flags
        while matches!(at(i), b'-' | b'+' | b' ' | b'#' | b'!' | b'0' | b',') {
            i += 1;
        }
        // width
        if at(i) == b'*' {
            out.push(Value::Integer(take().map_or(0, |a| i64::from(a.int_bits() as i32))));
            i += 1;
        } else {
            while at(i).is_ascii_digit() {
                i += 1;
            }
        }
        // precision
        if at(i) == b'.' {
            i += 1;
            if at(i) == b'*' {
                out.push(Value::Integer(take().map_or(0, |a| i64::from(a.int_bits() as i32))));
                i += 1;
            } else {
                while at(i).is_ascii_digit() {
                    i += 1;
                }
            }
        }
        // length
        let mut long = 0;
        if at(i) == b'l' {
            long = 1;
            i += 1;
            if at(i) == b'l' {
                long = 2;
                i += 1;
            }
        }
        let c = at(i);
        i += 1;
        match c {
            b'd' | b'i' | b'r' => {
                let v = take().map_or(0, |a| a.int_bits());
                out.push(Value::Integer(if long > 0 { v } else { i64::from(v as i32) }));
            }
            b'u' | b'x' | b'X' | b'o' => {
                let v = take().map_or(0, |a| a.int_bits());
                out.push(Value::Integer(if long > 0 { v } else { i64::from(v as u32) }));
            }
            b'p' => out.push(Value::Integer(take().map_or(0, |a| a.int_bits()))),
            b'f' | b'e' | b'E' | b'g' | b'G' => {
                let v = match take() {
                    Some(CArg::Dbl(d)) => d,
                    Some(other) => other.int_bits() as f64,
                    None => 0.0,
                };
                out.push(Value::Real(v));
            }
            b'c' => {
                let ch = take().map_or(0, |a| a.int_bits()) as u32;
                out.push(Value::Text(char::from_u32(ch).map_or_else(String::new, String::from)));
            }
            b's' | b'z' | b'q' | b'Q' | b'w' => out.push(match take() {
                Some(CArg::Str(Some(s))) => Value::Text(s),
                Some(CArg::Str(None)) | None => Value::Null,
                Some(other) => Value::Integer(other.int_bits()),
            }),
            _ => {}
        }
    }
    out
}

/// `sqlite3_mprintf(fmt, zString)` as test1.c's *_printf commands call it.
pub(crate) fn mprintf_str(fmt: &str, s: &str) -> String {
    mprintf(fmt, &[CArg::Str(Some(s.to_owned()))])
}

/// `sqlite3_mprintf(fmt, ...)`.
fn mprintf(fmt: &str, args: &[CArg]) -> String {
    let vals = values_for(fmt.as_bytes(), args);
    let bytes = sqliters_vdbe::printf::sqlite_printf(fmt.as_bytes(), &vals).unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `sqlite3_snprintf(n, buf, fmt, ...)` over a buffer holding `buf`: nothing when n<=0, else at
/// most n-1 bytes of the result.
fn snprintf(n: i64, buf: &str, fmt: &str, args: &[CArg]) -> String {
    if n <= 0 {
        return buf.to_owned();
    }
    let vals = values_for(fmt.as_bytes(), args);
    let bytes = sqliters_vdbe::printf::sqlite_printf(fmt.as_bytes(), &vals).unwrap_or_default();
    let keep = bytes.len().min(usize::try_from(n - 1).unwrap_or(0));
    String::from_utf8_lossy(&bytes[..keep]).into_owned()
}

fn wrong(cmd: &str, usage: &str) -> TclControl {
    TclControl::Error(format!("wrong # args: should be \"{cmd} {usage}\""))
}

/// `Tcl_GetInt`: an integer that fits in 32 bits (signed or unsigned).
fn get_int(s: &str) -> TclResult<i32> {
    let v = parse_tcl_int(s.trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{s}\"")))?;
    if (i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&v) {
        Ok(v as i32)
    } else {
        Err(TclControl::Error(format!("integer value too large to represent: \"{s}\"")))
    }
}

fn get_double(s: &str) -> TclResult<f64> {
    parse_tcl_float(s.trim())
        .or_else(|| parse_tcl_int(s.trim()).map(|i| i as f64))
        .ok_or_else(|| TclControl::Error(format!("expected floating-point number but got \"{s}\"")))
}

/// Runs one of the printf commands; `None` when `cmd` is not one of them.
pub(crate) fn dispatch(cmd: &str, args: &[String]) -> Option<TclResult<String>> {
    Some(match cmd {
        "sqlite3_mprintf_int" => (|| {
            let [fmt, a, b, c] = args else { return Err(wrong(cmd, "FORMAT INT INT INT")) };
            Ok(mprintf(fmt, &[CArg::Int(get_int(a)?), CArg::Int(get_int(b)?), CArg::Int(get_int(c)?)]))
        })(),
        "sqlite3_mprintf_int64" => (|| {
            let [fmt, rest @ ..] = args else { return Err(wrong(cmd, "FORMAT INT INT INT")) };
            if rest.len() != 3 {
                return Err(wrong(cmd, "FORMAT INT INT INT"));
            }
            let mut v = Vec::new();
            for a in rest {
                let t = a.trim();
                let n = t.parse::<i64>().map_err(|_| {
                    TclControl::Error("argument is not a valid 64-bit integer".to_owned())
                })?;
                v.push(CArg::Wide(n));
            }
            Ok(mprintf(fmt, &v))
        })(),
        "sqlite3_mprintf_long" => (|| {
            let [fmt, rest @ ..] = args else { return Err(wrong(cmd, "FORMAT INT INT INT")) };
            if rest.len() != 3 {
                return Err(wrong(cmd, "FORMAT INT INT INT"));
            }
            let mut v = Vec::new();
            for a in rest {
                // (long int)b & ((1<<32)-1)
                v.push(CArg::Wide(i64::from(get_int(a)?) & 0xffff_ffff));
            }
            Ok(mprintf(fmt, &v))
        })(),
        "sqlite3_mprintf_str" => (|| {
            if !(3..=4).contains(&args.len()) {
                return Err(wrong(cmd, "FORMAT INT INT ?STRING?"));
            }
            let s = args.get(3).cloned();
            Ok(mprintf(&args[0], &[CArg::Int(get_int(&args[1])?), CArg::Int(get_int(&args[2])?), CArg::Str(s)]))
        })(),
        "sqlite3_snprintf_str" => (|| {
            if !(4..=5).contains(&args.len()) {
                return Err(wrong(cmd, "INT FORMAT INT INT ?STRING?"));
            }
            let n = get_int(&args[0])?;
            if n < 0 {
                return Err(TclControl::Error("N must be non-negative".to_owned()));
            }
            let s = args.get(4).cloned();
            Ok(snprintf(
                i64::from(n),
                "",
                &args[1],
                &[CArg::Int(get_int(&args[2])?), CArg::Int(get_int(&args[3])?), CArg::Str(s)],
            ))
        })(),
        "sqlite3_mprintf_double" => (|| {
            let [fmt, a, b, r] = args else { return Err(wrong(cmd, "FORMAT INT INT DOUBLE")) };
            Ok(mprintf(fmt, &[CArg::Int(get_int(a)?), CArg::Int(get_int(b)?), CArg::Dbl(get_double(r)?)]))
        })(),
        "sqlite3_mprintf_scaled" => (|| {
            let [fmt, a, b] = args else { return Err(wrong(cmd, "FORMAT DOUBLE DOUBLE")) };
            Ok(mprintf(fmt, &[CArg::Dbl(get_double(a)? * get_double(b)?)]))
        })(),
        "sqlite3_mprintf_stronly" => (|| {
            let [fmt, s] = args else { return Err(wrong(cmd, "FORMAT STRING")) };
            Ok(mprintf(fmt, &[CArg::Str(Some(s.clone()))]))
        })(),
        "sqlite3_mprintf_hexdouble" => (|| {
            let [fmt, hex] = args else { return Err(wrong(cmd, "FORMAT STRING")) };
            // sscanf(argv[2], "%08x%08x", &x2, &x1)
            let h = hex.trim();
            let parse = |s: &str| u32::from_str_radix(s, 16).ok();
            let (Some(x2), Some(x1)) = (h.get(..8).and_then(parse), h.get(8..16).and_then(parse)) else {
                return Err(TclControl::Error("2nd argument should be 16-characters of hex".to_owned()));
            };
            let bits = (u64::from(x2) << 32) | u64::from(x1);
            Ok(mprintf(fmt, &[CArg::Dbl(f64::from_bits(bits))]))
        })(),
        "sqlite3_mprintf_z_test" => (|| {
            let Some((sep, rest)) = args.split_first() else { return Err(wrong(cmd, "SEPARATOR ARG0 ARG1 ...")) };
            // zResult = sqlite3_mprintf("%z%s%s", zResult, argv[1], argv[i])
            let mut acc: Option<String> = None;
            for a in rest {
                acc = Some(mprintf("%z%s%s", &[CArg::Str(acc.clone()), CArg::Str(Some(sep.clone())), CArg::Str(Some(a.clone()))]));
            }
            Ok(acc.unwrap_or_default())
        })(),
        "sqlite3_mprintf_n_test" => (|| {
            let [s] = args else { return Err(wrong(cmd, "STRING")) };
            // "%s%n": the count of bytes written before %n
            Ok(mprintf("%s", &[CArg::Str(Some(s.clone()))]).len().to_string())
        })(),
        "sqlite3_snprintf_int" => (|| {
            let [n, fmt, a] = args else { return Err(wrong(cmd, "SIZE FORMAT INT")) };
            // atoi()
            let atoi = |s: &str| -> i64 {
                let t = s.trim_start();
                let (neg, digits) = match t.as_bytes().first() {
                    Some(b'-') => (true, &t[1..]),
                    Some(b'+') => (false, &t[1..]),
                    _ => (false, t),
                };
                let d: String = digits.chars().take_while(char::is_ascii_digit).collect();
                let v = d.parse::<i64>().unwrap_or(0);
                if neg { -v } else { v }
            };
            let n = atoi(n).min(100);
            let a1 = atoi(a) as i32;
            Ok(snprintf(n, "abcdefghijklmnopqrstuvwxyz", fmt, &[CArg::Int(a1)]))
        })(),
        _ => return None,
    })
}
