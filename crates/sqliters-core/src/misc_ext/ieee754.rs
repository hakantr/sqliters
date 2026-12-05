//! Port of `ext/misc/ieee754.c` (SQLite 3.54.1): the IEEE-754 binary64 functions the SQLite
//! shell registers on every connection (`sqlite3_ieee_init` in `open_db()`), testfixture through
//! `load_static_extension`.

use sqliters_types::{Result, RuntimeValue, Value};

use crate::Connection;
use sqliters_types::FunctionFlags;

fn blob8(v: &Value) -> Option<f64> {
    match v {
        Value::Blob(b) if b.len() == 8 => {
            Some(f64::from_bits(b.iter().fold(0u64, |acc, &x| (acc << 8) | u64::from(x))))
        }
        _ => None,
    }
}

/// `ieee754func()` with one argument: `aux` 0 = "ieee754(M,E)", 1 = mantissa, 2 = exponent.
fn ieee754_decompose(arg: &Value, aux: u8) -> RuntimeValue {
    let r = blob8(arg).unwrap_or_else(|| arg.to_real_lossy());
    let (is_neg, r) = if r < 0.0 { (true, -r) } else { (false, r) };
    let a = r.to_bits() as i64;
    let (m, e) = if a == 0 {
        (0i64, 0i64)
    } else if a == i64::MIN {
        (-1, -1996)
    } else {
        let mut e = a >> 52;
        let mut m = a & ((1i64 << 52) - 1);
        if e == 0 {
            m <<= 1;
        } else {
            m |= 1i64 << 52;
        }
        while e < 1075 && m > 0 && (m & 1) == 0 {
            m >>= 1;
            e += 1;
        }
        if is_neg {
            m = -m;
        }
        (m, e)
    };
    let e = (e - 1075) as i32;
    RuntimeValue::plain(match aux {
        0 => Value::Text(format!("ieee754({m},{e})")),
        1 => Value::Integer(m),
        _ => Value::Integer(i64::from(e)),
    })
}

/// `ieee754func()` with two arguments: the double M * 2^E.
fn ieee754_compose(m: i64, e: i64) -> RuntimeValue {
    let mut e = e.clamp(-10000, 10000);
    let mut m = m;
    let mut is_neg = false;
    if m < 0 {
        if m < -9_223_372_036_854_775_807 {
            return RuntimeValue::null();
        }
        is_neg = true;
        m = -m;
    } else if m == 0 {
        // ieee754.c:184 (C 25ba73b): a zero mantissa gives 0.0 whatever the exponent.
        return RuntimeValue::plain(Value::real(0.0));
    }
    // ieee754.c:171 (C 0835c54): round to nearest, ties to even, as CAST(m AS REAL) does,
    // when a mantissa wider than 53 bits is shifted down.
    let mut rnd = 0i64;
    let mut sticky = 0i64;
    while ((m >> 32) & 0xffe0_0000) != 0 {
        sticky |= rnd;
        rnd = m & 1;
        m >>= 1;
        e += 1;
    }
    if rnd != 0 && (sticky != 0 || (m & 1) != 0) {
        m += 1;
        if (m >> 53) != 0 {
            m >>= 1;
            e += 1;
        }
    }
    while m != 0 && ((m >> 32) & 0xfff0_0000) == 0 {
        m <<= 1;
        e -= 1;
    }
    e += 1075;
    if e <= 0 {
        // Subnormal
        if 1 - e >= 64 {
            m = 0;
        } else {
            m >>= 1 - e;
        }
        e = 0;
    } else if e > 0x7ff {
        e = 0x7ff;
    }
    let mut a = m & ((1i64 << 52) - 1);
    a |= e << 52;
    let mut bits = a as u64;
    if is_neg {
        bits |= 1u64 << 63;
    }
    RuntimeValue::plain(Value::real(f64::from_bits(bits)))
}

/// `sqlite3_ieee_init()`
pub fn register_ieee754(conn: &Connection) -> Result<()> {
    let flags = FunctionFlags::INNOCUOUS;
    for (name, aux) in [("ieee754", 0u8), ("ieee754_mantissa", 1), ("ieee754_exponent", 2)] {
        conn.create_scalar_function(name, 1, flags, move |args| Ok(ieee754_decompose(&args[0].value, aux)))?;
    }
    conn.create_scalar_function("ieee754", 2, flags, |args| {
        Ok(ieee754_compose(args[0].value.to_integer_lossy(), args[1].value.to_integer_lossy()))
    })?;
    conn.create_scalar_function("ieee754_to_blob", 1, flags, |args| {
        Ok(match args[0].value {
            Value::Integer(_) | Value::Real(_) => {
                let bits = args[0].value.to_real_lossy().to_bits();
                RuntimeValue::plain(Value::Blob(bits.to_be_bytes().to_vec()))
            }
            _ => RuntimeValue::null(),
        })
    })?;
    conn.create_scalar_function("ieee754_from_blob", 1, flags, |args| {
        Ok(blob8(&args[0].value).map_or_else(RuntimeValue::null, |r| RuntimeValue::plain(Value::real(r))))
    })?;
    conn.create_scalar_function("ieee754_to_int", 1, flags, |args| {
        Ok(match args[0].value {
            Value::Real(r) => RuntimeValue::plain(Value::Integer(r.to_bits() as i64)),
            _ => RuntimeValue::null(),
        })
    })?;
    conn.create_scalar_function("ieee754_from_int", 1, flags, |args| {
        Ok(match args[0].value {
            Value::Integer(v) => RuntimeValue::plain(Value::real(f64::from_bits(v as u64))),
            _ => RuntimeValue::null(),
        })
    })?;
    conn.create_scalar_function("ieee754_inc", 2, flags, |args| {
        let r = args[0].value.to_real_lossy();
        let n = args[1].value.to_integer_lossy();
        let m2 = r.to_bits().wrapping_add(n as u64);
        Ok(RuntimeValue::plain(Value::real(f64::from_bits(m2))))
    })?;
    Ok(())
}
