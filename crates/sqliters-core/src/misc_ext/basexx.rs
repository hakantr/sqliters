//! Ports of `ext/misc/base64.c` and `ext/misc/base85.c` (SQLite 3.54.1): `base64(X)`,
//! `base85(X)` and `is_base85(T)`, which the SQLite shell registers on every connection
//! (`sqlite3_base64_init` / `sqlite3_base85_init` in `open_db()`).

use sqliters_types::{ErrorCode, FunctionFlags, Result, RuntimeValue, SqliteError, Value};

use crate::Connection;

const PC: u8 = 0x80; // pad character
const WS: u8 = 0x81; // whitespace
const ND: u8 = 0x82; // not above or digit-value

#[rustfmt::skip]
const B64_DIGIT_VALUES: [u8; 128] = [
    ND,ND,ND,ND, ND,ND,ND,ND, ND,WS,WS,WS, WS,WS,ND,ND,
    ND,ND,ND,ND, ND,ND,ND,ND, ND,ND,ND,ND, ND,ND,ND,ND,
    WS,ND,ND,ND, ND,ND,ND,ND, ND,ND,ND,62, ND,ND,ND,63,
    52,53,54,55, 56,57,58,59, 60,61,ND,ND, ND,PC,ND,ND,
    ND, 0, 1, 2,  3, 4, 5, 6,  7, 8, 9,10, 11,12,13,14,
    15,16,17,18, 19,20,21,22, 23,24,25,ND, ND,ND,ND,ND,
    ND,26,27,28, 29,30,31,32, 33,34,35,36, 37,38,39,40,
    41,42,43,44, 45,46,47,48, 49,50,51,ND, ND,ND,ND,ND,
];
const B64_NUMERALS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_DARK_MAX: i32 = 72;

/// `BX_DV_PROTO(c)`: a byte at or above 0x80 is 0x80 (PC).
fn bx_dv(c: u8) -> u8 {
    if c < 0x80 { B64_DIGIT_VALUES[c as usize] } else { 0x80 }
}

/// `toBase64()`: newline after each 72 output characters and at the end.
fn to_base64(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() / 3 * 4 + input.len() / 54 + 6);
    let mut n_col = 0;
    let mut nb_in = input.len() as i64;
    let mut p = 0usize;
    while nb_in >= 3 {
        let (a, b, c) = (input[p], input[p + 1], input[p + 2]);
        out.push(B64_NUMERALS[(a >> 2) as usize]);
        out.push(B64_NUMERALS[(((a << 4) | (b >> 4)) & 0x3f) as usize]);
        out.push(B64_NUMERALS[(((b & 0xf) << 2) | (c >> 6)) as usize]);
        out.push(B64_NUMERALS[(c & 0x3f) as usize]);
        nb_in -= 3;
        p += 3;
        n_col += 4;
        if n_col >= B64_DARK_MAX || nb_in <= 0 {
            out.push(b'\n');
            n_col = 0;
        }
    }
    if nb_in > 0 {
        let nco = nb_in + 1;
        let mut qv: u64 = u64::from(input[p]);
        p += 1;
        for nbe in 1..3 {
            qv <<= 8;
            if nbe < nb_in {
                qv |= u64::from(input[p]);
                p += 1;
            }
        }
        let mut quad = [0u8; 4];
        for nbe in (0..4).rev() {
            quad[nbe as usize] = if nbe < nco { B64_NUMERALS[(qv & 0x3f) as usize] } else { b'=' };
            qv >>= 6;
        }
        out.extend_from_slice(&quad);
        out.push(b'\n');
    }
    out
}

/// `fromBase64()`
fn from_base64(input: &[u8]) -> Vec<u8> {
    let byte = |i: usize| input.get(i).copied().unwrap_or(0);
    let mut out = Vec::with_capacity(input.len() / 4 * 3 + 3);
    let mut nc_in = input.len() as i64;
    if nc_in > 0 && input[nc_in as usize - 1] == b'\n' {
        nc_in -= 1;
    }
    let mut p = 0usize;
    while nc_in > 0 && byte(p) != b'=' {
        const NBOI: [i32; 5] = [0, 0, 1, 2, 3];
        // skipNonB64()
        let mut use_ = p;
        let mut nc = nc_in;
        while nc > 0 {
            nc -= 1;
            let c = byte(use_);
            if c == 0 || bx_dv(c) < 0x80 {
                break;
            }
            use_ += 1;
        }
        nc_in -= (use_ - p) as i64;
        p = use_;
        let mut nti = nc_in.min(4) as i32;
        nc_in -= i64::from(nti);
        let mut nbo = NBOI[nti as usize];
        if nbo == 0 {
            break;
        }
        let mut qv: u64 = 0;
        for nac in 0..4 {
            let c = if nac < nti {
                let c = byte(p);
                p += 1;
                c
            } else {
                B64_NUMERALS[0]
            };
            let mut bdp = bx_dv(c);
            match bdp {
                ND | WS | PC => {
                    if bdp == ND {
                        nc_in = 0;
                    }
                    if bdp == ND || bdp == WS {
                        nti = nac;
                    }
                    bdp = 0;
                    nbo -= 1;
                }
                _ => {}
            }
            qv = (qv << 6) | u64::from(bdp);
        }
        let b = [(qv >> 16) as u8, (qv >> 8) as u8, qv as u8];
        if nbo > 0 {
            out.extend_from_slice(&b[..nbo.min(3) as usize]);
        } else {
            // (`pOut += nbo` also moves back when every character of the group was a pad)
            out.truncate(out.len().saturating_sub(nbo.unsigned_abs() as usize));
        }
    }
    out
}

/// `B85_CLASS(c)` on C's signed `char`: a byte at or above 0x80 is negative, class 0.
fn b85_class(c: u8) -> usize {
    let c = c as i8 as i32;
    usize::from(c >= b'#' as i32) + usize::from(c > b'&' as i32) + usize::from(c >= b'*' as i32)
        + usize::from(c > b'z' as i32)
}

const B85_C_OFFSET: [u8; 5] = [0, b'#', 0, b'*' - 4, 0];

fn is_b85(c: u8) -> bool {
    b85_class(c) & 1 == 1
}

fn b85_numeral(dn: u8) -> u8 {
    if dn < 4 { dn + b'#' } else { dn - 4 + b'*' }
}

const B85_DARK_MAX: i32 = 80;

/// `toBase85(..., "\n")`
fn to_base85(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() / 4 * 5 + input.len() / 64 + 8);
    let mut n_col = 0;
    let mut p = 0;
    let mut nb_in = input.len();
    while nb_in >= 4 {
        let mut qbv = (u64::from(input[p]) << 24)
            | (u64::from(input[p + 1]) << 16)
            | (u64::from(input[p + 2]) << 8)
            | u64::from(input[p + 3]);
        let mut five = [0u8; 5];
        for nco in (0..5).rev() {
            let nqv = qbv / 85;
            five[nco] = b85_numeral((qbv - 85 * nqv) as u8);
            qbv = nqv;
        }
        out.extend_from_slice(&five);
        nb_in -= 4;
        p += 4;
        n_col += 5;
        if n_col >= B85_DARK_MAX {
            out.push(b'\n');
            n_col = 0;
        }
    }
    if nb_in > 0 {
        let nco = nb_in + 1;
        let mut qv = u64::from(input[p]);
        p += 1;
        for _ in 1..nb_in {
            qv = (qv << 8) | u64::from(input[p]);
            p += 1;
        }
        n_col += nco as i32;
        let mut tail = vec![0u8; nco];
        for k in (0..nco).rev() {
            tail[k] = b85_numeral((qv % 85) as u8);
            qv /= 85;
        }
        out.extend_from_slice(&tail);
    }
    if n_col > 0 {
        out.push(b'\n');
    }
    out
}

/// `fromBase85()`
fn from_base85(input: &[u8]) -> Vec<u8> {
    let byte = |i: usize| input.get(i).copied().unwrap_or(0);
    let mut out = Vec::with_capacity(input.len() / 5 * 4 + 4);
    let mut nc_in = input.len() as i64;
    if nc_in > 0 && input[nc_in as usize - 1] == b'\n' {
        nc_in -= 1;
    }
    let mut p = 0usize;
    while nc_in > 0 {
        const NBOI: [i32; 6] = [0, 0, 1, 2, 3, 4];
        // skipNonB85()
        let mut use_ = p;
        let mut nc = nc_in;
        while nc > 0 {
            nc -= 1;
            let c = byte(use_);
            if c == 0 || is_b85(c) {
                break;
            }
            use_ += 1;
        }
        nc_in -= (use_ - p) as i64;
        p = use_;
        let mut nti = nc_in.min(5) as i32;
        let mut nbo = NBOI[nti as usize];
        if nbo == 0 {
            break;
        }
        let mut qv: u64 = 0;
        while nti > 0 {
            let c = byte(p);
            p += 1;
            let cdo = B85_C_OFFSET[b85_class(c)];
            nc_in -= 1;
            if cdo == 0 {
                break;
            }
            qv = 85u64.wrapping_mul(qv).wrapping_add(u64::from(c - cdo));
            nti -= 1;
        }
        nbo -= nti;
        let b = [(qv >> 24) as u8, (qv >> 16) as u8, (qv >> 8) as u8, qv as u8];
        if nbo > 0 {
            out.extend_from_slice(&b[4 - nbo.min(4) as usize..]);
        }
    }
    out
}

fn text_bytes(v: &RuntimeValue) -> Vec<u8> {
    match &v.value {
        Value::Text(s) => v.raw_utf8_text().map_or_else(|| s.as_bytes().to_vec(), <[u8]>::to_vec),
        other => other.to_text_lossy().into_bytes(),
    }
}

fn err(msg: &str) -> SqliteError {
    SqliteError::new(ErrorCode::Error, msg)
}

/// The text a base64 / base85 encoding gives (always ASCII).
fn ascii(bytes: Vec<u8>) -> RuntimeValue {
    RuntimeValue::plain(Value::Text(String::from_utf8(bytes).unwrap_or_default()))
}

/// `sqlite3_base64_init()` and `sqlite3_base85_init()`
pub fn register_basexx(conn: &Connection) -> Result<()> {
    let coder = FunctionFlags::DETERMINISTIC | FunctionFlags::INNOCUOUS | FunctionFlags::DIRECTONLY;
    conn.create_scalar_function("base64", 1, coder, |args| {
        let nv_max = i64::from(sqliters_vdbe::functions::current_length_limit());
        match &args[0].value {
            Value::Blob(b) => {
                let nv = b.len() as i64;
                let mut nc = 4 * ((nv + 2) / 3);
                nc += (nc + i64::from(B64_DARK_MAX - 1)) / i64::from(B64_DARK_MAX) + 1;
                if nv_max < nc {
                    return Err(err("blob expanded to base64 too big"));
                }
                Ok(ascii(to_base64(b)))
            }
            Value::Text(_) => {
                let bytes = text_bytes(&args[0]);
                let nb = 3 * ((bytes.len() as i64 + 3) / 4);
                if nv_max < nb {
                    return Err(err("blob from base64 may be too big"));
                }
                Ok(RuntimeValue::plain(Value::Blob(from_base64(&bytes))))
            }
            _ => Err(err("base64 accepts only blob or text")),
        }
    })?;
    conn.create_scalar_function(
        "is_base85",
        1,
        FunctionFlags::DETERMINISTIC | FunctionFlags::INNOCUOUS,
        |args| match &args[0].value {
            Value::Text(_) => {
                let bytes = text_bytes(&args[0]);
                // allBase85(): base85 numerals and isspace() up to the first NUL
                let all = bytes
                    .iter()
                    .take_while(|&&c| c != 0)
                    .all(|&c| is_b85(c) || matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r'));
                Ok(RuntimeValue::plain(Value::Integer(i64::from(all))))
            }
            Value::Null => Ok(RuntimeValue::null()),
            _ => Err(err("is_base85 accepts only text or NULL")),
        },
    )?;
    conn.create_scalar_function("base85", 1, coder, |args| {
        let nv_max = i64::from(sqliters_vdbe::functions::current_length_limit());
        match &args[0].value {
            Value::Blob(b) => {
                let nv = b.len() as i64;
                let nc = 5 * (nv / 4) + nv % 4 + nv / 64 + 1 + 2;
                if nv_max < nc {
                    return Err(err("blob expanded to base85 too big"));
                }
                Ok(ascii(to_base85(b)))
            }
            Value::Text(_) => {
                let bytes = text_bytes(&args[0]);
                let nv = bytes.len() as i64;
                let nb = 4 * (nv / 5) + nv % 5;
                if nv_max < nb {
                    return Err(err("blob from base85 may be too big"));
                }
                Ok(RuntimeValue::plain(Value::Blob(from_base85(&bytes))))
            }
            _ => Err(err("base85 accepts only blob or text.")),
        }
    })?;
    Ok(())
}
