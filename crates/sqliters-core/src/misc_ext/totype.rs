//! Port of `ext/misc/totype.c` (SQLite trunk 5af112c8): `tointeger(X)` and `toreal(X)`, which
//! return X converted losslessly to an INTEGER or a REAL, or NULL. testfixture loads it with
//! `load_static_extension db totype`.

use sqliters_types::{Result, RuntimeValue, Value};

use crate::Connection;
use sqliters_types::FunctionFlags;

const LARGEST_INT64: i64 = i64::MAX;
const SMALLEST_INT64: i64 = i64::MIN;

/// `totypeIsspace(c)`
fn totype_isspace(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// `totypeIsdigit(c)`
fn totype_isdigit(c: u8) -> bool {
    c.is_ascii_digit()
}

/// `totypeCompare2pow63(zNum)`: compare the 19-character string zNum against
/// 9223372036854775808.
fn totype_compare_2pow63(z_num: &[u8]) -> i32 {
    let pow63 = b"922337203685477580";
    let mut c = 0i32;
    let mut i = 0;
    while c == 0 && i < 18 {
        c = (i32::from(z_num[i]) - i32::from(pow63[i])) * 10;
        i += 1;
    }
    if c == 0 {
        c = i32::from(z_num[18]) - i32::from(b'8');
    }
    c
}

/// `totypeAtoi64(zNum, pNum, length)`: 0 if zNum is a 64-bit integer, 2 for exactly
/// 9223372036854775808, 1 otherwise.
fn totype_atoi64(z: &[u8], p_num: &mut i64) -> i32 {
    let z_end = z.len();
    let mut zn = 0usize;
    let mut u: u64 = 0;
    let mut neg = false;
    let mut c: u8 = 0;
    while zn < z_end && totype_isspace(z[zn]) {
        zn += 1;
    }
    if zn < z_end {
        if z[zn] == b'-' {
            neg = true;
            zn += 1;
        } else if z[zn] == b'+' {
            zn += 1;
        }
    }
    let z_start = zn;
    while zn < z_end && z[zn] == b'0' {
        zn += 1; // Skip leading zeros.
    }
    let mut i = 0usize;
    while zn + i < z_end {
        c = z[zn + i];
        if !c.is_ascii_digit() {
            break;
        }
        u = u.wrapping_mul(10).wrapping_add(u64::from(c - b'0'));
        i += 1;
    }
    if u > LARGEST_INT64 as u64 {
        *p_num = SMALLEST_INT64;
    } else if neg {
        *p_num = -(u as i64);
    } else {
        *p_num = u as i64;
    }
    if (c != 0 && zn + i < z_end) || (i == 0 && z_start == zn) || i > 19 {
        // zNum is empty or contains non-numeric text or is longer than 19 digits
        1
    } else if i < 19 {
        // Less than 19 digits, so we know that it fits in 64 bits
        0
    } else {
        // zNum is a 19-digit number. Compare it against 9223372036854775808.
        let c = totype_compare_2pow63(&z[zn..]);
        if c < 0 {
            0
        } else if c > 0 {
            1
        } else if neg {
            0
        } else {
            2
        }
    }
}

/// `totypeAtoF(z, pResult, length)`: true if the whole text (white space aside) is a number.
/// A valid prefix is still converted.
fn totype_atof(zin: &[u8], p_result: &mut f64) -> bool {
    let z_end = zin.len();
    let mut z = 0usize;
    let mut sign = 1i32; // sign of significand
    let mut s: i64 = 0; // significand
    let mut d = 0i32; // adjust exponent for shifting decimal point
    let mut esign = 1i32; // sign of exponent
    let mut e = 0i32; // exponent
    let mut e_valid = true; // True exponent is either not used or is well-formed
    let mut n_digits = 0i32;
    let at = |k: usize| zin[k];

    *p_result = 0.0; // Default return value, in case of an error

    // skip leading spaces
    while z < z_end && totype_isspace(at(z)) {
        z += 1;
    }
    if z >= z_end {
        return false;
    }

    'calc: {
        // get sign of significand
        if at(z) == b'-' {
            sign = -1;
            z += 1;
        } else if at(z) == b'+' {
            z += 1;
        }

        // skip leading zeroes
        while z < z_end && at(z) == b'0' {
            z += 1;
            n_digits += 1;
        }

        // copy max significant digits to significand
        while z < z_end && totype_isdigit(at(z)) && s < ((LARGEST_INT64 - 9) / 10) {
            s = s * 10 + i64::from(at(z) - b'0');
            z += 1;
            n_digits += 1;
        }

        // skip non-significant significand digits (increase exponent by d to shift decimal
        // left)
        while z < z_end && totype_isdigit(at(z)) {
            z += 1;
            n_digits += 1;
            d += 1;
        }
        if z >= z_end {
            break 'calc;
        }

        // if decimal point is present
        if at(z) == b'.' {
            z += 1;
            // copy digits from after decimal to significand (decrease exponent by d to shift
            // decimal right)
            while z < z_end && totype_isdigit(at(z)) && s < ((LARGEST_INT64 - 9) / 10) {
                s = s * 10 + i64::from(at(z) - b'0');
                z += 1;
                n_digits += 1;
                d -= 1;
            }
            // skip non-significant digits
            while z < z_end && totype_isdigit(at(z)) {
                z += 1;
                n_digits += 1;
            }
        }
        if z >= z_end {
            break 'calc;
        }

        // if exponent is present
        if at(z) == b'e' || at(z) == b'E' {
            z += 1;
            e_valid = false;
            if z >= z_end {
                break 'calc;
            }
            // get sign of exponent
            if at(z) == b'-' {
                esign = -1;
                z += 1;
            } else if at(z) == b'+' {
                z += 1;
            }
            // copy digits to exponent
            while z < z_end && totype_isdigit(at(z)) {
                e = if e < 10000 { e * 10 + i32::from(at(z) - b'0') } else { 10000 };
                z += 1;
                e_valid = true;
            }
        }

        // skip trailing spaces
        if n_digits != 0 && e_valid {
            while z < z_end && totype_isspace(at(z)) {
                z += 1;
            }
        }
    }

    // totype_atof_calc: adjust exponent by d, and update sign
    e = (e * esign) + d;
    if e < 0 {
        esign = -1;
        e *= -1;
    } else {
        esign = 1;
    }

    let result: f64;
    if s == 0 {
        // In the IEEE 754 standard, zero is signed. Add the sign if we've seen at least one
        // digit
        result = if sign < 0 && n_digits != 0 { -0.0 } else { 0.0 };
    } else {
        // attempt to reduce exponent
        if esign > 0 {
            while s < (LARGEST_INT64 / 10) && e > 0 {
                e -= 1;
                s *= 10;
            }
        } else {
            while s % 10 == 0 && e > 0 {
                e -= 1;
                s /= 10;
            }
        }

        // adjust the sign of significand
        s = if sign < 0 { -s } else { s };

        // if exponent, scale significand as appropriate and store in result.
        if e != 0 {
            let mut scale = 1.0f64;
            // attempt to handle extremely small/large numbers better
            if e > 307 && e < 342 {
                while e % 308 != 0 {
                    scale *= 1.0e+1;
                    e -= 1;
                }
                if esign < 0 {
                    result = s as f64 / scale / 1.0e+308;
                } else {
                    result = s as f64 * scale * 1.0e+308;
                }
            } else if e >= 342 {
                if esign < 0 {
                    result = 0.0 * s as f64;
                } else {
                    result = 1e308 * 1e308 * s as f64; // Infinity
                }
            } else {
                // 1.0e+22 is the largest power of 10 than can be represented exactly.
                while e % 22 != 0 {
                    scale *= 1.0e+1;
                    e -= 1;
                }
                while e > 0 {
                    scale *= 1.0e+22;
                    e -= 22;
                }
                if esign < 0 {
                    result = s as f64 / scale;
                } else {
                    result = s as f64 * scale;
                }
            }
        } else {
            result = s as f64;
        }
    }

    // store the result
    *p_result = result;

    // return true if number and no extra non-whitespace characters after
    z >= z_end && n_digits > 0 && e_valid
}

/// `totypeDoubleToInt(r)`: r as an integer, or 0 when it is outside the range.
fn totype_double_to_int(r: f64) -> i64 {
    if r < -9223372036854774784.0 {
        return 0;
    }
    if r > 9223372036854774784.0 {
        return 0;
    }
    r as i64
}

/// `tointegerFunc()`
fn tointeger(v: &Value) -> Value {
    match v {
        Value::Real(r_val) => {
            let i_val = totype_double_to_int(*r_val);
            if *r_val == i_val as f64 {
                return Value::Integer(i_val);
            }
            Value::Null
        }
        Value::Integer(i) => Value::Integer(*i),
        Value::Blob(b) => {
            // little-endian host: memcpy(&iVal, zBlob, 8)
            match <[u8; 8]>::try_from(b.as_slice()) {
                Ok(bytes) => Value::Integer(i64::from_le_bytes(bytes)),
                Err(_) => Value::Null,
            }
        }
        Value::Text(t) => {
            let z = t.as_bytes();
            if !z.is_empty() && !totype_isspace(z[0]) {
                let mut i_val = 0i64;
                if totype_atoi64(z, &mut i_val) == 0 {
                    return Value::Integer(i_val);
                }
            }
            Value::Null
        }
        Value::Null | Value::RawText(_) => Value::Null,
    }
}

/// `torealFunc()`
fn toreal(v: &Value) -> Value {
    match v {
        Value::Real(r) => Value::real(*r),
        Value::Integer(i_val) => {
            let r_val = *i_val as f64;
            if *i_val == totype_double_to_int(r_val) {
                return Value::real(r_val);
            }
            Value::Null
        }
        Value::Blob(b) => {
            // TOTYPE_LITTLEENDIAN: the blob is the big-endian image of the double
            match <[u8; 8]>::try_from(b.as_slice()) {
                Ok(bytes) => Value::real(f64::from_be_bytes(bytes)),
                Err(_) => Value::Null,
            }
        }
        Value::Text(t) => {
            let z = t.as_bytes();
            if !z.is_empty() && !totype_isspace(z[0]) && !totype_isspace(z[z.len() - 1]) {
                let mut r_val = 0.0;
                if totype_atof(z, &mut r_val) {
                    return Value::real(r_val);
                }
            }
            Value::Null
        }
        Value::Null | Value::RawText(_) => Value::Null,
    }
}

/// `sqlite3_totype_init()`
pub fn register_totype(conn: &Connection) -> Result<()> {
    let flags = FunctionFlags::INNOCUOUS | FunctionFlags::DETERMINISTIC;
    conn.create_scalar_function("tointeger", 1, flags, |args| Ok(RuntimeValue::plain(tointeger(&args[0].value))))?;
    conn.create_scalar_function("toreal", 1, flags, |args| Ok(RuntimeValue::plain(toreal(&args[0].value))))?;
    Ok(())
}
