//! Port of SQLite's `src/json.c` (trunk check-in 5af112c8): the JSON text parser, the JSONB
//! encoding, path lookup and edits, the SQL functions, the aggregates and the `json_each` /
//! `json_tree` cursor.
//!
//! The functions keep the names and the structure of the C routines (`jsonLookupStep()` is
//! [`lookup_step`], `jsonBlobEdit()` is [`JsonParse::blob_edit`], ...). C pointers into the
//! JSON text or the JSONB blob are indexes here; reads past the end of a buffer give 0, which
//! is what the C code sees because both buffers are NUL terminated.
#![forbid(unsafe_code)]

mod each;
mod funcs;

use std::borrow::Cow;
use std::sync::Arc;

use crate::fp::real_to_text;
use crate::{ErrorCode, Result, RuntimeValue, SqliteError, Value};

pub use each::*;
pub use funcs::{
    DirectJsonResult, JsonGroupAccum, call_json_function, call_json_function_cached,
    eval_json_arrow, eval_json_arrow_path_str, eval_jsonb_extract_direct, eval_jsonb_text_direct,
    eval_jsonb_value_into, is_json_function_name, json_function_flags, json_subtype_flags,
    CompiledJsonArrowPath,
};
#[cfg(feature = "x-json-strict-keys")]
pub use funcs::json_dedup_value;

/// `JSON_SUBTYPE`: Ascii for "J". The "subtype" set for text JSON values passed through using
/// `sqlite3_result_subtype()` and `sqlite3_value_subtype()` (`json.c:344`).
pub const JSON_SUBTYPE: u32 = 74;

/// JSONB element types (`json.c:171`).
pub const JSONB_NULL: u8 = 0;
pub const JSONB_TRUE: u8 = 1;
pub const JSONB_FALSE: u8 = 2;
pub const JSONB_INT: u8 = 3;
pub const JSONB_INT5: u8 = 4;
pub const JSONB_FLOAT: u8 = 5;
pub const JSONB_FLOAT5: u8 = 6;
pub const JSONB_TEXT: u8 = 7;
pub const JSONB_TEXTJ: u8 = 8;
pub const JSONB_TEXT5: u8 = 9;
pub const JSONB_TEXTRAW: u8 = 10;
pub const JSONB_ARRAY: u8 = 11;
pub const JSONB_OBJECT: u8 = 12;

/// `jsonbType[]`: human-readable names for the JSONB values (`json.c:189`).
pub const JSONB_TYPE: [&str; 17] = [
    "null", "true", "false", "integer", "integer", "real", "real", "text", "text", "text", "text",
    "array", "object", "", "", "", "",
];

/// `JSON_CACHE_ID` / `JSON_CACHE_SIZE` (`json.c:291`).
pub const JSON_CACHE_ID: i64 = -429938;
pub const JSON_CACHE_SIZE: usize = 4;

/// `JSON_INVALID_CHAR`: returned by [`unescape_one_char`] on a syntax error (`json.c:298`).
const JSON_INVALID_CHAR: u32 = 0x99999;

/// `JsonString.eErr` values (`json.c:333`).
pub const JSTRING_OOM: u8 = 0x01;
pub const JSTRING_MALFORMED: u8 = 0x02;
pub const JSTRING_TOODEEP: u8 = 0x04;
pub const JSTRING_ERR: u8 = 0x08;

/// Function flags passed through `sqlite3_user_data()` (`json.c:350`).
pub const JSON_JSON: i32 = 0x01;
pub const JSON_SQL: i32 = 0x02;
pub const JSON_ABPATH: i32 = 0x03;
pub const JSON_ISSET: i32 = 0x04;
pub const JSON_AINS: i32 = 0x08;
pub const JSON_BLOB: i32 = 0x10;

/// `JSON_INSERT_TYPE(X)`.
#[inline]
pub const fn json_insert_type(x: i32) -> i32 {
    (x & 0xC) >> 2
}

/// `JsonParse.eEdit` (`json.c:425`).
pub const JEDIT_DEL: u8 = 1;
pub const JEDIT_REPL: u8 = 2;
pub const JEDIT_INS: u8 = 3;
pub const JEDIT_SET: u8 = 4;
pub const JEDIT_AINS: u8 = 5;

/// `JSON_MAX_DEPTH` (`json.c:441`).
pub const JSON_MAX_DEPTH: u32 = 1000;

/// Flags of `jsonParseFuncArg()` (`json.c:450`).
pub const JSON_EDITABLE: u32 = 0x01;
pub const JSON_KEEPERROR: u32 = 0x02;
pub const JSON_NOCACHE: u32 = 0x04;

/// Error returns from `jsonLookupStep()` (`json.c:3181`).
pub const JSON_LOOKUP_ERROR: u32 = 0xffff_ffff;
pub const JSON_LOOKUP_NOTFOUND: u32 = 0xffff_fffe;
pub const JSON_LOOKUP_NOTARRAY: u32 = 0xffff_fffd;
pub const JSON_LOOKUP_TOODEEP: u32 = 0xffff_fffc;
pub const JSON_LOOKUP_PATHERROR: u32 = 0xffff_fffb;

#[inline]
pub const fn json_lookup_iserror(x: u32) -> bool {
    x >= JSON_LOOKUP_PATHERROR
}

/// Return codes of `jsonMergePatch()` (`json.c:4443`).
pub const JSON_MERGE_OK: i32 = 0;
pub const JSON_MERGE_BADTARGET: i32 = 1;
pub const JSON_MERGE_BADPATCH: i32 = 2;
pub const JSON_MERGE_OOM: i32 = 3;
pub const JSON_MERGE_TOODEEP: i32 = 4;

/// `jsonIsOk[]` (`json.c:262`): 0 for control characters, `"`, `'` and `\`.
const fn make_json_is_ok() -> [bool; 256] {
    let mut t = [true; 256];
    let mut i = 0;
    while i < 0x20 {
        t[i] = false;
        i += 1;
    }
    t[b'"' as usize] = false;
    t[b'\'' as usize] = false;
    t[b'\\' as usize] = false;
    t
}
static JSON_IS_OK: [bool; 256] = make_json_is_ok();

/// Returns the length of the leading prefix of `z` whose bytes all satisfy `JSON_IS_OK`
/// (i.e. `b >= 0x20 && b != b'"' && b != b'\'' && b != b'\\'`), using a 16-byte branchless
/// SIMD-vectorizable scan.
#[optimize(speed)]
#[inline]
pub fn json_ok_run_len(z: &[u8]) -> usize {
    let (chunks, rem) = z.as_chunks::<16>();
    let mut offset = 0usize;
    for chunk in chunks {
        let mut bad_mask = 0u16;
        for (i, &b) in chunk.iter().enumerate() {
            let is_bad = u16::from(b < 0x20)
                | u16::from(b == b'"')
                | u16::from(b == b'\'')
                | u16::from(b == b'\\');
            bad_mask |= is_bad << i;
        }
        if bad_mask != 0 {
            return offset + bad_mask.trailing_zeros() as usize;
        }
        offset += 16;
    }
    for &b in rem {
        if !JSON_IS_OK[b as usize] {
            break;
        }
        offset += 1;
    }
    offset
}

/// Returns the length of the leading prefix of `z` whose bytes all satisfy
/// `JSON_IS_OK[b] || b == b'\''` (i.e. `b >= 0x20 && b != b'"' && b != b'\\'`), using a
/// 16-byte branchless SIMD-vectorizable scan.
#[optimize(speed)]
#[inline]
pub fn json_ok_or_squote_run_len(z: &[u8]) -> usize {
    let (chunks, rem) = z.as_chunks::<16>();
    let mut offset = 0usize;
    for chunk in chunks {
        let mut bad_mask = 0u16;
        for (i, &b) in chunk.iter().enumerate() {
            let is_bad = u16::from(b < 0x20) | u16::from(b == b'"') | u16::from(b == b'\\');
            bad_mask |= is_bad << i;
        }
        if bad_mask != 0 {
            return offset + bad_mask.trailing_zeros() as usize;
        }
        offset += 16;
    }
    for &b in rem {
        if !JSON_IS_OK[b as usize] && b != b'\'' {
            break;
        }
        offset += 1;
    }
    offset
}

/// `jsonIsspace()`: tab, newline, carriage return and space.
#[inline]
pub(crate) const fn json_isspace(c: u8) -> bool {
    matches!(c, 0x09 | 0x0a | 0x0d | 0x20)
}

#[inline]
pub(crate) const fn is_digit(c: u8) -> bool {
    c.is_ascii_digit()
}
#[inline]
pub(crate) const fn is_xdigit(c: u8) -> bool {
    c.is_ascii_hexdigit()
}
#[inline]
pub(crate) const fn is_alpha(c: u8) -> bool {
    c.is_ascii_alphabetic()
}
#[inline]
pub(crate) const fn is_alnum(c: u8) -> bool {
    c.is_ascii_alphanumeric()
}
/// `sqlite3JsonId1(x)`: `sqlite3CtypeMap[x] & 0x42` (letter, `$`, `_` and bytes >= 0x80).
#[inline]
pub(crate) const fn json_id1(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'$' || c == b'_' || c >= 0x80
}
/// `sqlite3JsonId2(x)`: `sqlite3CtypeMap[x] & 0x46`.
#[inline]
pub(crate) const fn json_id2(c: u8) -> bool {
    json_id1(c) || c.is_ascii_digit()
}

/// `sqlite3HexToInt()` / `jsonHexToInt()`.
#[inline]
fn json_hex_to_int(h: u8) -> u32 {
    let h = u32::from(h);
    (h + 9 * (1 & (h >> 6))) & 0xf
}

/// `jsonHexToInt4()`: convert a 4-byte hex string into an integer.
fn json_hex_to_int4(z: &[u8]) -> u32 {
    (json_hex_to_int(zget(z, 0)) << 12)
        + (json_hex_to_int(zget(z, 1)) << 8)
        + (json_hex_to_int(zget(z, 2)) << 4)
        + json_hex_to_int(zget(z, 3))
}

/// A NUL terminated read: bytes past the end of `z` read as 0.
#[inline]
pub(crate) fn zget(z: &[u8], i: usize) -> u8 {
    z.get(i).copied().unwrap_or(0)
}

/// `jsonIs2Hex()`
fn json_is2hex(z: &[u8]) -> bool {
    is_xdigit(zget(z, 0)) && is_xdigit(zget(z, 1))
}

/// `jsonIs4Hex()`
fn json_is4hex(z: &[u8]) -> bool {
    json_is2hex(z) && json_is2hex(z.get(2..).unwrap_or(&[]))
}

/// `jsonIs4HexB()`: if `z[0]` is 'u' and is followed by exactly 4 hexadecimal characters,
/// set `*op` to JSONB_TEXTJ and return true.
fn json_is4hex_b(z: &[u8], op: &mut u8) -> bool {
    if zget(z, 0) != b'u' {
        return false;
    }
    if !json_is4hex(z.get(1..).unwrap_or(&[])) {
        return false;
    }
    *op = JSONB_TEXTJ;
    true
}

/// `sqlite3StrNICmp(&z[i], lit, lit.len()) == 0` with `lit` in lower case.
fn strnicmp_eq(z: &[u8], i: usize, lit: &[u8]) -> bool {
    lit.iter().enumerate().all(|(k, &l)| zget(z, i + k).to_ascii_lowercase() == l)
}

/// `strncmp(&z[i], lit, lit.len()) == 0`
fn strncmp_eq(z: &[u8], i: usize, lit: &[u8]) -> bool {
    lit.iter().enumerate().all(|(k, &l)| zget(z, i + k) == l)
}

/// `json5Whitespace()` (`json.c:889`): the number of bytes of JSON5 whitespace at `z[pos..]`.
///
/// JSON5 whitespace is U+0009 ... U+000d, U+0020, U+00a0, U+1680, U+2000 ... U+200a, U+2028,
/// U+2029, U+202f, U+205f, U+3000, U+feff, and comments.
pub(crate) fn json5_whitespace(zin: &[u8], pos: usize) -> usize {
    let z = |i: usize| zget(zin, pos + i);
    let mut n = 0usize;
    loop {
        match z(n) {
            0x09 | 0x0a | 0x0b | 0x0c | 0x0d | 0x20 => {
                n += 1;
            }
            b'/' => {
                if z(n + 1) == b'*' && z(n + 2) != 0 {
                    let mut j = n + 3;
                    while z(j) != b'/' || z(j - 1) != b'*' {
                        if z(j) == 0 {
                            return n;
                        }
                        j += 1;
                    }
                    n = j + 1;
                } else if z(n + 1) == b'/' {
                    let mut j = n + 2;
                    loop {
                        let c = z(j);
                        if c == 0 {
                            break;
                        }
                        if c == b'\n' || c == b'\r' {
                            break;
                        }
                        if 0xe2 == c && 0x80 == z(j + 1) && (0xa8 == z(j + 2) || 0xa9 == z(j + 2)) {
                            j += 2;
                            break;
                        }
                        j += 1;
                    }
                    n = j;
                    if z(n) != 0 {
                        n += 1;
                    }
                } else {
                    return n;
                }
            }
            0xc2 => {
                if z(n + 1) == 0xa0 {
                    n += 2;
                } else {
                    return n;
                }
            }
            0xe1 => {
                if z(n + 1) == 0x9a && z(n + 2) == 0x80 {
                    n += 3;
                } else {
                    return n;
                }
            }
            0xe2 => {
                if z(n + 1) == 0x80 {
                    let c = z(n + 2);
                    if c < 0x80 {
                        return n;
                    }
                    if c <= 0x8a || c == 0xa8 || c == 0xa9 || c == 0xaf {
                        n += 3;
                    } else {
                        return n;
                    }
                } else if z(n + 1) == 0x81 && z(n + 2) == 0x9f {
                    n += 3;
                } else {
                    return n;
                }
            }
            0xe3 => {
                if z(n + 1) == 0x80 && z(n + 2) == 0x80 {
                    n += 3;
                } else {
                    return n;
                }
            }
            0xef => {
                if z(n + 1) == 0xbb && z(n + 2) == 0xbf {
                    n += 3;
                } else {
                    return n;
                }
            }
            _ => return n,
        }
    }
}

/// `sqlite3Utf8ReadLimited()`: one character of at most `n` bytes; returns (char, bytes used).
fn utf8_read_limited(z: &[u8], n: u32) -> (u32, u32) {
    // sqlite3Utf8Trans1[c-0xc0]
    const TRANS1: [u8; 64] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d,
        0x1e, 0x1f, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c,
        0x0d, 0x0e, 0x0f, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x00, 0x01, 0x02, 0x03,
        0x00, 0x01, 0x00, 0x00,
    ];
    let mut n = n;
    let mut c = u32::from(zget(z, 0));
    let mut i = 1u32;
    if c >= 0xc0 {
        c = u32::from(TRANS1[(c - 0xc0) as usize]);
        if n > 4 {
            n = 4;
        }
        while i < n && (zget(z, i as usize) & 0xc0) == 0x80 {
            c = (c << 6) + u32::from(0x3f & zget(z, i as usize));
            i += 1;
        }
    }
    (c, i)
}

/// `jsonBytesToBypass()` (`json.c:2990`): the number of escaped newlines to be ignored.
fn json_bytes_to_bypass(z: &[u8], n: u32) -> u32 {
    let mut i = 0u32;
    while i + 1 < n {
        if zget(z, i as usize) != b'\\' {
            return i;
        }
        let c1 = zget(z, i as usize + 1);
        if c1 == b'\n' {
            i += 2;
            continue;
        }
        if c1 == b'\r' {
            if i + 2 < n && zget(z, i as usize + 2) == b'\n' {
                i += 3;
            } else {
                i += 2;
            }
            continue;
        }
        if 0xe2 == c1
            && i + 3 < n
            && 0x80 == zget(z, i as usize + 2)
            && (0xa8 == zget(z, i as usize + 3) || 0xa9 == zget(z, i as usize + 3))
        {
            i += 4;
            continue;
        }
        break;
    }
    i
}

/// `jsonUnescapeOneChar()` (`json.c:3033`): decode the escape sequence at `z[0..n]` (including
/// the leading backslash). Returns (the character, the number of bytes in the sequence); the
/// character is `JSON_INVALID_CHAR` on a syntax error.
pub(crate) fn unescape_one_char(z: &[u8], n: u32) -> (u32, u32) {
    debug_assert!(n > 0);
    if n < 2 {
        return (JSON_INVALID_CHAR, n);
    }
    match zget(z, 1) {
        b'u' => {
            if n < 6 {
                return (JSON_INVALID_CHAR, n);
            }
            // json.c:3112 (trunk a1b1732): \u escape must be followed by 4 hex digits
            if !json_is4hex(&z[2..]) {
                return (JSON_INVALID_CHAR, 6);
            }
            let v = json_hex_to_int4(&z[2..]);
            if (v & 0xfc00) == 0xd800
                && n >= 12
                && zget(z, 6) == b'\\'
                && zget(z, 7) == b'u'
                && json_is4hex(&z[8..])
            {
                let vlo = json_hex_to_int4(&z[8..]);
                if (vlo & 0xfc00) == 0xdc00 {
                    return (((v & 0x3ff) << 10) + (vlo & 0x3ff) + 0x10000, 12);
                }
            }
            (v, 6)
        }
        b'b' => (0x08, 2),
        b'f' => (0x0c, 2),
        b'n' => (u32::from(b'\n'), 2),
        b'r' => (u32::from(b'\r'), 2),
        b't' => (u32::from(b'\t'), 2),
        b'v' => (0x0b, 2),
        b'0' => {
            // JSON5 requires that the \0 escape not be followed by a digit (json.c:3070).
            (if n > 2 && is_digit(zget(z, 2)) { JSON_INVALID_CHAR } else { 0 }, 2)
        }
        b'\'' | b'"' | b'/' | b'\\' => (u32::from(zget(z, 1)), 2),
        b'x' => {
            if n < 4 {
                return (JSON_INVALID_CHAR, n);
            }
            // json.c:3156 (trunk 0b2dd11): \x escape must be followed by two hex digits
            if !json_is2hex(&z[2..]) {
                return (JSON_INVALID_CHAR, 4);
            }
            ((json_hex_to_int(zget(z, 2)) << 4) | json_hex_to_int(zget(z, 3)), 4)
        }
        0xe2 | b'\r' | b'\n' => {
            let n_skip = json_bytes_to_bypass(z, n);
            if n_skip == 0 {
                (JSON_INVALID_CHAR, n)
            } else if n_skip == n {
                (0, n)
            } else if zget(z, n_skip as usize) == b'\\' {
                let (c, sz) = unescape_one_char(&z[n_skip as usize..], n - n_skip);
                (c, n_skip + sz)
            } else {
                let (c, sz) = utf8_read_limited(&z[n_skip as usize..], n - n_skip);
                (c, n_skip + sz)
            }
        }
        _ => (JSON_INVALID_CHAR, 2),
    }
}

/// `jsonLabelCompareEscaped()` (`json.c:3101`): compare two object labels, at least one of
/// which contains an escape sequence.
fn json_label_compare_escaped(
    zleft: &[u8],
    raw_left: bool,
    zright: &[u8],
    raw_right: bool,
) -> bool {
    let (mut l, mut r) = (0usize, 0usize);
    let (mut n_left, mut n_right) = (zleft.len() as u32, zright.len() as u32);
    loop {
        let c_left;
        if n_left == 0 {
            c_left = 0;
        } else if raw_left || zleft[l] != b'\\' {
            let c = u32::from(zleft[l]);
            if c >= 0xc0 {
                let (cc, sz) = utf8_read_limited(&zleft[l..], n_left);
                c_left = cc;
                l += sz as usize;
                n_left -= sz;
            } else {
                c_left = c;
                l += 1;
                n_left -= 1;
            }
        } else {
            let (c, n) = unescape_one_char(&zleft[l..], n_left);
            c_left = c;
            l += n as usize;
            n_left -= n;
        }
        let c_right;
        if n_right == 0 {
            c_right = 0;
        } else if raw_right || zright[r] != b'\\' {
            let c = u32::from(zright[r]);
            if c >= 0xc0 {
                let (cc, sz) = utf8_read_limited(&zright[r..], n_right);
                c_right = cc;
                r += sz as usize;
                n_right -= sz;
            } else {
                c_right = c;
                r += 1;
                n_right -= 1;
            }
        } else {
            let (c, n) = unescape_one_char(&zright[r..], n_right);
            c_right = c;
            r += n as usize;
            n_right -= n;
        }
        if c_left != c_right {
            return false;
        }
        if c_left == 0 {
            return true;
        }
    }
}

/// `jsonLabelCompare()` (`json.c:3158`): compare two object labels.
pub(crate) fn json_label_compare(zleft: &[u8], raw_left: bool, zright: &[u8], raw_right: bool) -> bool {
    if raw_left && raw_right {
        // Simplest case: neither label contains escapes.
        zleft == zright
    } else {
        json_label_compare_escaped(zleft, raw_left, zright, raw_right)
    }
}

/// `jsonConvertInteger()` result (`json.c:2403`).
pub(crate) enum JsonInt {
    /// 0: the value is an integer
    Int(i64),
    /// 1: the value is a double
    Real(f64),
    /// 2: syntax error
    Syntax,
}

/// `jsonConvertInteger()`: convert a JSONB integer literal into either an integer (if it is
/// small enough) or into a double. Include the sign.
pub(crate) fn json_convert_integer(zin: &[u8]) -> JsonInt {
    let sz = zin.len() as u32;
    let mut k = 0u32;
    let mut b_neg = false;
    let mut u: u64 = 0;
    let mut r_overflow = 1.0f64;
    if sz == 0 {
        return JsonInt::Syntax;
    }
    if zin[0] == b'-' {
        b_neg = true;
        k = 1;
    } else if zin[0] == b'+' {
        k = 1;
    }
    if k + 2 < sz && zin[k as usize] == b'0' && (zin[k as usize + 1] == b'x' || zin[k as usize + 1] == b'X') {
        k += 2;
        loop {
            let c = zin[k as usize];
            if !is_xdigit(c) {
                return JsonInt::Syntax;
            } else if (u >> 60) != 0 {
                r_overflow *= 16.0;
            } else {
                u = u * 16 + u64::from(json_hex_to_int(c));
            }
            k += 1;
            if k >= sz {
                break;
            }
        }
    } else if k >= sz {
        return JsonInt::Syntax;
    } else {
        loop {
            let c = zin[k as usize];
            if !is_digit(c) {
                return JsonInt::Syntax;
            } else if (u >> 60) != 0 {
                r_overflow *= 10.0;
            } else {
                u = u * 10 + u64::from(c - b'0');
            }
            k += 1;
            if k >= sz {
                break;
            }
        }
    }
    if r_overflow > 1.0 || (u > 0x7fff_ffff_ffff_ffff && (!b_neg || u > 0x8000_0000_0000_0000)) {
        let mut r = r_overflow * (u as f64);
        if b_neg {
            r = -r;
        }
        JsonInt::Real(r)
    } else {
        let mut i = u as i64;
        if b_neg && u != 0x8000_0000_0000_0000 {
            i = -i;
        }
        JsonInt::Int(i)
    }
}

// ---------------------------------------------------------------------------------------------
// Byte storage
// ---------------------------------------------------------------------------------------------

/// A byte buffer that is owned (and so editable), shared with the parse cache, or borrowed
/// from a function argument (`nBlobAlloc==0`).
#[derive(Debug, Clone)]
pub enum Bytes<'a> {
    Borrowed(&'a [u8]),
    Owned(Vec<u8>),
    Shared(Arc<Vec<u8>>),
}

impl Default for Bytes<'_> {
    fn default() -> Self {
        Bytes::Borrowed(&[])
    }
}

impl<'a> Bytes<'a> {
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Bytes::Borrowed(s) => s,
            Bytes::Owned(v) => v,
            Bytes::Shared(a) => a,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// JsonString
// ---------------------------------------------------------------------------------------------

/// `JsonString` (`json.c:316`): a string under construction. Errors that C reports through
/// `sqlite3_result_error(p->pCtx, ...)` are kept in `ctx_err`.
#[derive(Debug)]
pub struct JsonString {
    pub buf: Vec<u8>,
    n_alloc: u64,
    /// True while `zBuf` is the static `zSpace[]` (the string has never outgrown 100 bytes).
    pub b_static: bool,
    pub e_err: u8,
    /// The message `sqlite3_result_error(pCtx, ...)` was given.
    pub ctx_err: Option<&'static str>,
    /// `p->pCtx` is set for a text result: `jsonStringGrow()` refuses to grow beyond this many
    /// bytes + 1 (json.c:586-600). `None`: no `pCtx` yet, or a JSONB result (exempt).
    pub mx: Option<u64>,
    /// `jsonStringReset()` ran because of an error: later appends write into discarded space.
    dead: bool,
    /// Budget share held for heap-grown `buf` (dropped on `zero()`/`reset()`/`Drop`).
    guard: crate::membudget::MemGuard,
}

impl Clone for JsonString {
    fn clone(&self) -> Self {
        let mut buf = Vec::new();
        let mut guard = crate::membudget::MemGuard::none();
        let mut e_err = self.e_err;
        let mut dead = self.dead;
        if !self.buf.is_empty() {
            if !self.b_static {
                match crate::membudget::try_alloc_bytes(
                    self.buf.len(),
                    crate::membudget::Kind::Heap,
                ) {
                    Ok((mut v, g)) => {
                        v.extend_from_slice(&self.buf);
                        buf = v;
                        guard = g;
                    }
                    Err(_) => {
                        e_err |= JSTRING_OOM;
                        dead = true;
                    }
                }
            } else {
                buf = self.buf.clone();
            }
        }
        JsonString {
            buf,
            n_alloc: self.n_alloc,
            b_static: self.b_static,
            e_err,
            ctx_err: self.ctx_err,
            mx: self.mx,
            dead,
            guard,
        }
    }
}

impl Default for JsonString {
    fn default() -> Self {
        Self::new()
    }
}

impl JsonString {
    /// `jsonStringInit()`
    pub fn new() -> Self {
        JsonString {
            buf: Vec::new(),
            n_alloc: 100,
            b_static: true,
            e_err: 0,
            ctx_err: None,
            mx: None,
            dead: false,
            guard: crate::membudget::MemGuard::none(),
        }
    }

    /// `jsonStringZero()`
    fn zero(&mut self) {
        self.buf = Vec::new();
        self.n_alloc = 100;
        self.b_static = true;
        self.guard = crate::membudget::MemGuard::none();
    }

    /// `jsonStringReset()`
    pub fn reset(&mut self) {
        self.zero();
    }

    /// Reset error flags when reusing a cursor's `JsonString` (`json.c:5584`, trunk `7d7f091`).
    pub fn clear_error(&mut self) {
        self.e_err = 0;
        self.ctx_err = None;
        self.dead = false;
    }

    /// `jsonStringTooDeep()`
    pub fn too_deep(&mut self) {
        self.e_err |= JSTRING_TOODEEP;
        self.ctx_err = Some("JSON nested too deep");
        self.reset();
        self.dead = true;
    }

    /// `jsonStringGrow()` (`json.c:586-625`): checks `mx`, charges `MemBudget`, and reserves
    /// heap capacity with `try_reserve` before accepting additional bytes.
    fn grow(&mut self, n: u64) -> bool {
        if self.b_static && self.e_err != 0 {
            return true;
        }
        let mut total = if n < self.n_alloc { self.n_alloc * 2 } else { self.n_alloc + n + 10 };
        if let Some(mx) = self.mx
            && self.e_err == 0
        {
            // json.c:589-604: do not grow a text result beyond SQLITE_LIMIT_LENGTH; the extra
            // byte is for the zero terminator.
            if self.used() + n > mx + 1 {
                self.e_err |= JSTRING_ERR;
                self.ctx_err = Some("string or blob too big");
                self.reset();
                self.dead = true;
                return true;
            }
            if total > mx + 1 {
                total = mx + 1;
            }
            if total <= self.used() + n {
                total = self.used() + n + 1;
            }
        }
        let Ok(total_usize) = usize::try_from(total) else {
            self.e_err |= JSTRING_OOM;
            self.reset();
            self.dead = true;
            return true;
        };
        let Ok(new_guard) =
            crate::membudget::charge(total_usize, crate::membudget::Kind::Heap)
        else {
            self.e_err |= JSTRING_OOM;
            self.reset();
            self.dead = true;
            return true;
        };
        let extra = total_usize.saturating_sub(self.buf.len());
        if self.buf.try_reserve(extra).is_err() {
            self.e_err |= JSTRING_OOM;
            self.reset();
            self.dead = true;
            return true;
        }
        self.guard = new_guard;
        self.b_static = false;
        self.n_alloc = total;
        false
    }

    #[inline]
    fn used(&self) -> u64 {
        self.buf.len() as u64
    }

    /// `jsonAppendRaw()`
    pub fn append_raw(&mut self, z: &[u8]) {
        if z.is_empty() {
            return;
        }
        self.append_raw_nz(z);
    }

    /// `jsonAppendRawNZ()`
    pub fn append_raw_nz(&mut self, z: &[u8]) {
        if self.dead {
            return;
        }
        if z.len() as u64 + self.used() >= self.n_alloc && self.grow(z.len() as u64) {
            return;
        }
        self.buf.extend_from_slice(z);
    }

    /// `jsonAppendChar()`
    #[inline]
    pub fn append_char(&mut self, c: u8) {
        if self.dead {
            return;
        }
        if self.used() >= self.n_alloc && self.grow(1) {
            return;
        }
        self.buf.push(c);
    }

    /// `jsonStringTrimOneChar()`
    pub fn trim_one_char(&mut self) {
        if self.e_err == 0 {
            self.buf.pop();
        }
    }

    /// `jsonStringTerminate()`: make sure there is a zero terminator on zBuf[].
    pub fn terminate(&mut self) -> bool {
        self.append_char(0);
        self.trim_one_char();
        self.e_err == 0
    }

    /// `jsonAppendSeparator()`: append a comma separator unless the previous character is
    /// '[' or '{'.
    pub fn append_separator(&mut self) {
        let Some(&c) = self.buf.last() else { return };
        if c == b'[' || c == b'{' {
            return;
        }
        self.append_char(b',');
    }

    /// `jsonAppendControlChar()`: the canonical JSON representation of a control character.
    fn append_control_char(&mut self, c: u8) {
        const A_SPECIAL: [u8; 32] = [
            0, 0, 0, 0, 0, 0, 0, 0, b'b', b't', b'n', 0, b'f', b'r', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0,
        ];
        if self.dead {
            return;
        }
        if A_SPECIAL[c as usize] != 0 {
            self.buf.push(b'\\');
            self.buf.push(A_SPECIAL[c as usize]);
        } else {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            self.buf.extend_from_slice(&[b'\\', b'u', b'0', b'0', HEX[(c >> 4) as usize], HEX[(c & 0xf) as usize]]);
        }
    }

    /// `jsonAppendString()` (`json.c:757`): append `z` in double-quotes, escaping `"`, `\` and
    /// the control characters.
    #[optimize(speed)]
    pub fn append_string(&mut self, z: &[u8]) {
        if self.dead {
            return;
        }
        let n = z.len() as u64;
        if n + self.used() + 2 >= self.n_alloc && self.grow(n + 2) {
            return;
        }
        self.buf.push(b'"');
        let mut z = z;
        loop {
            let k = json_ok_run_len(z);
            if k >= z.len() {
                self.buf.extend_from_slice(z);
                break;
            }
            if k > 0 {
                self.buf.extend_from_slice(&z[..k]);
                z = &z[k..];
            }
            let c = z[0];
            let rest = z.len() as u64;
            if c == b'"' || c == b'\\' {
                if self.used() + rest + 3 > self.n_alloc && self.grow(rest + 3) {
                    return;
                }
                self.buf.push(b'\\');
                self.buf.push(c);
            } else if c == b'\'' {
                self.buf.push(c);
            } else {
                if self.used() + rest + 7 > self.n_alloc && self.grow(rest + 7) {
                    return;
                }
                self.append_control_char(c);
            }
            z = &z[1..];
        }
        self.buf.push(b'"');
    }

    /// `jsonPrintf(100, p, "%!0.17g", r)`
    fn append_real(&mut self, r: f64) {
        if r.is_infinite() {
            self.append_raw(if r > 0.0 { b"9.0e+999" } else { b"-9.0e+999" });
        } else if r.is_nan() {
            self.append_raw(b"NaN");
        } else {
            self.append_raw(real_to_text(r).as_bytes());
        }
    }

    /// `jsonPrintf(100, p, "%lld", v)`
    fn append_i64(&mut self, v: i64) {
        self.append_raw(v.to_string().as_bytes());
    }

    /// `jsonAppendSqlValue()` (`json.c:861`): append an SQL value (such as a function
    /// parameter) to the JSON string under construction.
    pub fn append_sql_value(&mut self, v: &RuntimeValue) {
        match &v.value {
            Value::Null => self.append_raw_nz(b"null"),
            Value::Real(r) => self.append_real(*r),
            Value::Integer(i) => self.append_raw(i.to_string().as_bytes()),
            Value::Text(_) | Value::RawText(_) => {
                let z = value_text(v).unwrap_or(Cow::Borrowed(&[]));
                if u32::from(v.subtype) == JSON_SUBTYPE {
                    self.append_raw(&z);
                } else {
                    self.append_string(&z);
                }
            }
            Value::Blob(b) => {
                let mut px = JsonParse::new();
                if json_arg_is_jsonb(b, &mut px) {
                    translate_blob_to_text(&mut px, 0, self);
                } else if self.e_err == 0 {
                    self.ctx_err = Some("JSON cannot hold BLOB values");
                    self.e_err = JSTRING_ERR;
                    self.reset();
                    self.dead = true;
                }
            }
        }
    }

    /// The error for a `ctx_err` message recorded by `sqlite3_result_error*(p->pCtx)`.
    pub fn result_error_for(&self, m: &'static str) -> SqliteError {
        if m == "string or blob too big" {
            SqliteError::new(ErrorCode::TooBig, m)
        } else {
            SqliteError::new(ErrorCode::Error, m)
        }
    }

    /// The error `jsonReturnString()` reports for `e_err != 0`.
    fn result_error(&self) -> SqliteError {
        let msg = if self.e_err & JSTRING_OOM != 0 {
            "out of memory"
        } else if self.e_err & JSTRING_TOODEEP != 0 {
            self.ctx_err.unwrap_or("JSON nested too deep")
        } else if self.e_err & JSTRING_MALFORMED != 0 {
            "malformed JSON"
        } else {
            self.ctx_err.unwrap_or("malformed JSON")
        };
        let code = if msg == "out of memory" {
            ErrorCode::NoMem
        } else if msg == "string or blob too big" {
            ErrorCode::TooBig
        } else {
            ErrorCode::Error
        };
        SqliteError::new(code, msg)
    }
}

/// `sqlite3_value_text()` of a function argument: NULL gives `None`; a BLOB is read as text.
pub(crate) fn value_text(v: &RuntimeValue) -> Option<Cow<'_, [u8]>> {
    match &v.value {
        Value::Null => None,
        Value::Text(s) => Some(Cow::Borrowed(v.raw_utf8_text().unwrap_or(s.as_bytes()))),
        Value::Blob(b) | Value::RawText(b) => Some(Cow::Borrowed(b)),
        Value::Integer(i) => Some(Cow::Owned(i.to_string().into_bytes())),
        Value::Real(r) => Some(Cow::Owned(real_to_text(*r).into_bytes())),
    }
}

// ---------------------------------------------------------------------------------------------
// JsonParse
// ---------------------------------------------------------------------------------------------

/// `JsonParse` (`json.c:394`): a parsed JSON value.
///
/// `a_blob` holds the JSONB; when it is `Bytes::Owned` its length is `nBlobAlloc` and `n_blob`
/// the bytes in use; otherwise `nBlobAlloc` is 0 (borrowed from an argument or shared with the
/// parse cache).
#[derive(Debug, Clone)]
pub struct JsonParse<'a> {
    pub a_blob: Bytes<'a>,
    pub n_blob: u32,
    /// Json text used for parsing (`zJson`); `None` when the input was JSONB.
    pub z_json: Option<Bytes<'a>>,
    pub n_json: u32,
    pub i_err: u32,
    pub i_depth: u16,
    pub n_err: u8,
    pub oom: bool,
    pub b_json_is_rcstr: bool,
    /// True if the input uses non-standard features like JSON5.
    pub has_nonstd: bool,
    pub b_read_only: bool,
    /// True if `a_blob` came from an edit (e.g. `json_set`), not a fresh parse of `z_json`
    /// (`json.c:389`, trunk `e1ad308`).
    pub b_edited: bool,
    /// Edit operation to apply (JEDIT_*).
    pub e_edit: u8,
    /// Size change due to the edit.
    pub delta: i32,
    pub n_ins: u32,
    /// Location of the label if the search landed on an object value.
    pub i_label: u32,
    /// Index if the search landed on an array element.
    pub i_array_idx: u32,
    /// Content to be inserted.
    pub a_ins: Option<Arc<Vec<u8>>>,
}

impl Default for JsonParse<'_> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a> JsonParse<'a> {
    pub fn new() -> Self {
        JsonParse {
            a_blob: Bytes::Borrowed(&[]),
            n_blob: 0,
            z_json: None,
            n_json: 0,
            i_err: 0,
            i_depth: 0,
            n_err: 0,
            oom: false,
            b_json_is_rcstr: false,
            has_nonstd: false,
            b_read_only: false,
            b_edited: false,
            e_edit: 0,
            delta: 0,
            n_ins: 0,
            i_label: 0,
            i_array_idx: 0,
            a_ins: None,
        }
    }

    /// A parse of a borrowed JSONB blob (not editable).
    pub fn from_blob(blob: &'a [u8]) -> Self {
        let mut p = JsonParse::new();
        p.n_blob = blob.len() as u32;
        p.a_blob = Bytes::Borrowed(blob);
        p
    }

    /// `aBlob[i]`; reads past the buffer give 0.
    #[inline]
    pub fn at(&self, i: u32) -> u8 {
        self.a_blob.as_slice().get(i as usize).copied().unwrap_or(0)
    }

    /// The bytes `aBlob[i..i+n]` (clamped to the buffer).
    #[inline]
    pub fn slice(&self, i: u32, n: u32) -> &[u8] {
        let s = self.a_blob.as_slice();
        let a = (i as usize).min(s.len());
        let b = (i as usize + n as usize).min(s.len());
        &s[a..b]
    }

    /// `nBlobAlloc`
    #[inline]
    pub fn n_blob_alloc(&self) -> u32 {
        match &self.a_blob {
            Bytes::Owned(v) => v.len() as u32,
            _ => 0,
        }
    }

    /// The JSONB in use.
    pub fn blob(&self) -> &[u8] {
        self.slice(0, self.n_blob)
    }

    /// The bytes of `zJson`.
    pub fn zjson(&self) -> &[u8] {
        match &self.z_json {
            Some(b) => b.as_slice(),
            None => &[],
        }
    }

    fn owned_mut(&mut self) -> &mut Vec<u8> {
        if !matches!(self.a_blob, Bytes::Owned(_)) {
            let v = self.a_blob.as_slice()[..(self.n_blob as usize).min(self.a_blob.as_slice().len())].to_vec();
            self.a_blob = Bytes::Owned(v);
        }
        match &mut self.a_blob {
            Bytes::Owned(v) => v,
            _ => unreachable!(),
        }
    }

    /// `jsonParseReset()`: reclaim all memory held by the parse.
    pub fn reset(&mut self) {
        self.z_json = None;
        self.n_json = 0;
        self.b_json_is_rcstr = false;
        if self.n_blob_alloc() > 0 {
            self.a_blob = Bytes::Borrowed(&[]);
            self.n_blob = 0;
        }
    }

    /// Turn the blob into an `Arc` the parse cache can share (moves an owned buffer).
    fn share_blob(&mut self) -> Arc<Vec<u8>> {
        let n = self.n_blob as usize;
        let arc = match std::mem::take(&mut self.a_blob) {
            Bytes::Shared(a) if a.len() == n => a,
            Bytes::Shared(a) => Arc::new(a[..n.min(a.len())].to_vec()),
            Bytes::Owned(mut v) => {
                v.truncate(n);
                Arc::new(v)
            }
            Bytes::Borrowed(s) => Arc::new(s[..n.min(s.len())].to_vec()),
        };
        self.a_blob = Bytes::Shared(Arc::clone(&arc));
        arc
    }

    // ------------------------------------------------------------------------------------
    // Utility routines for the binary BLOB representation (json.c:1237)
    // ------------------------------------------------------------------------------------

    /// `jsonBlobExpand()`: expand `aBlob` so that it holds at least `n` bytes. Returns true on
    /// an error.
    fn blob_expand(&mut self, n: u64) -> bool {
        let mut t: u64 = if self.n_blob_alloc() == 0 { 100 } else { u64::from(self.n_blob_alloc()) * 2 };
        if t < n {
            t = n + 100;
        }
        if t >= 0x7fff_ffff {
            self.oom = true;
            return true;
        }
        match &mut self.a_blob {
            Bytes::Owned(v) => v.resize(t as usize, 0),
            other => *other = Bytes::Owned(vec![0u8; t as usize]),
        }
        false
    }

    /// `jsonBlobMakeEditable()`: make `aBlob` editable (copying it out of the argument).
    /// Returns true on success.
    pub fn blob_make_editable(&mut self, n_extra: u32) -> bool {
        debug_assert!(!self.b_read_only);
        if self.oom {
            return false;
        }
        if self.n_blob_alloc() > 0 {
            return true;
        }
        let old = std::mem::take(&mut self.a_blob);
        let n_size = u64::from(self.n_blob) + u64::from(n_extra);
        if self.blob_expand(n_size) {
            return false;
        }
        let n = self.n_blob as usize;
        let src = old.as_slice();
        let n = n.min(src.len());
        self.owned_mut()[..n].copy_from_slice(&src[..n]);
        true
    }

    /// `jsonBlobAppendOneByte()`
    pub fn blob_append_one_byte(&mut self, c: u8) {
        if self.n_blob >= self.n_blob_alloc() {
            // jsonBlobExpandAndAppendOneByte()
            self.blob_expand(u64::from(self.n_blob) + 1);
            if !self.oom {
                let n = self.n_blob as usize;
                self.owned_mut()[n] = c;
                self.n_blob += 1;
            }
        } else {
            let n = self.n_blob as usize;
            self.owned_mut()[n] = c;
            self.n_blob += 1;
        }
    }

    /// `jsonBlobAppendNode()` (`json.c:1352`): append a node type byte together with the
    /// payload size and possibly also the payload. If `payload` is `None` the array is
    /// resized so that it can hold the payload, but the payload is not appended and `n_blob`
    /// is left pointing to where the first byte of payload will eventually be.
    pub fn blob_append_node(&mut self, e_type: u8, sz_payload: u64, payload: Option<&[u8]>) {
        if u64::from(self.n_blob) + sz_payload + 9 > u64::from(self.n_blob_alloc()) {
            // jsonBlobExpandAndAppendNode()
            if self.blob_expand(u64::from(self.n_blob) + sz_payload + 9) {
                return;
            }
            self.blob_append_node(e_type, sz_payload, payload);
            return;
        }
        let n0 = self.n_blob as usize;
        let hdr: usize;
        {
            let a = &mut self.owned_mut()[n0..];
            if sz_payload <= 11 {
                a[0] = e_type | ((sz_payload as u8) << 4);
                hdr = 1;
            } else if sz_payload <= 0xff {
                a[0] = e_type | 0xc0;
                a[1] = (sz_payload & 0xff) as u8;
                hdr = 2;
            } else if sz_payload <= 0xffff {
                a[0] = e_type | 0xd0;
                a[1] = ((sz_payload >> 8) & 0xff) as u8;
                a[2] = (sz_payload & 0xff) as u8;
                hdr = 3;
            } else {
                a[0] = e_type | 0xe0;
                a[1] = ((sz_payload >> 24) & 0xff) as u8;
                a[2] = ((sz_payload >> 16) & 0xff) as u8;
                a[3] = ((sz_payload >> 8) & 0xff) as u8;
                a[4] = (sz_payload & 0xff) as u8;
                hdr = 5;
            }
        }
        self.n_blob += hdr as u32;
        if let Some(pl) = payload {
            let n = self.n_blob as usize;
            let len = (sz_payload as usize).min(pl.len());
            self.owned_mut()[n..n + len].copy_from_slice(&pl[..len]);
            self.n_blob += sz_payload as u32;
        }
    }

    /// `jsonBlobChangePayloadSize()`: change the payload size for the node at index `i` to be
    /// `sz_payload`. Returns the change in the size of the blob.
    pub fn blob_change_payload_size(&mut self, i: u32, sz_payload: u32) -> i32 {
        if self.oom {
            return 0;
        }
        let i = i as usize;
        let sz_type = self.owned_mut()[i] >> 4;
        let n_extra: i32 = match sz_type {
            0..=11 => 0,
            12 => 1,
            13 => 2,
            14 => 4,
            _ => 8,
        };
        let n_needed: i32 = if sz_payload <= 11 {
            0
        } else if sz_payload <= 0xff {
            1
        } else if sz_payload <= 0xffff {
            2
        } else {
            4
        };
        let delta = n_needed - n_extra;
        if delta != 0 {
            let new_size = (i64::from(self.n_blob) + i64::from(delta)) as u64;
            let n_blob = self.n_blob as usize;
            if delta > 0 {
                if new_size > u64::from(self.n_blob_alloc()) && self.blob_expand(new_size) {
                    return 0;
                }
                let d = delta as usize;
                self.owned_mut().copy_within(i + 1..n_blob, i + 1 + d);
            } else {
                let d = (-delta) as usize;
                self.owned_mut().copy_within(i + 1 + d..n_blob, i + 1);
            }
            self.n_blob = new_size as u32;
        }
        let a = &mut self.owned_mut()[i..];
        if n_needed == 0 {
            a[0] = (a[0] & 0x0f) | ((sz_payload as u8) << 4);
        } else if n_needed == 1 {
            a[0] = (a[0] & 0x0f) | 0xc0;
            a[1] = (sz_payload & 0xff) as u8;
        } else if n_needed == 2 {
            a[0] = (a[0] & 0x0f) | 0xd0;
            a[1] = ((sz_payload >> 8) & 0xff) as u8;
            a[2] = (sz_payload & 0xff) as u8;
        } else {
            a[0] = (a[0] & 0x0f) | 0xe0;
            a[1] = ((sz_payload >> 24) & 0xff) as u8;
            a[2] = ((sz_payload >> 16) & 0xff) as u8;
            a[3] = ((sz_payload >> 8) & 0xff) as u8;
            a[4] = (sz_payload & 0xff) as u8;
        }
        delta
    }

    /// `jsonbPayloadSize()` (`json.c:2150`): the byte at index `i` is a node type-code. Returns
    /// (the offset from `i` to the beginning of the payload, the payload size); the offset is
    /// 0 on error.
    pub fn payload_size(&self, i: u32) -> (u32, u32) {
        if i >= self.n_blob {
            return (0, 0);
        }
        let x = self.at(i) >> 4;
        let sz: u32;
        let n: u32;
        if x <= 11 {
            sz = u32::from(x);
            n = 1;
        } else if x == 12 {
            if i + 1 >= self.n_blob {
                return (0, 0);
            }
            sz = u32::from(self.at(i + 1));
            n = 2;
        } else {
            return self.payload_size_wide(i, x);
        }
        if i64::from(i) + i64::from(sz) + i64::from(n) > i64::from(self.n_blob)
            && i64::from(i) + i64::from(sz) + i64::from(n) > i64::from(self.n_blob) - i64::from(self.delta)
        {
            return (0, 0);
        }
        (n, sz)
    }

    /// `jsonbPayloadSizeWide()`: the cases where the payload size is a 2, 4 or 8 byte integer.
    fn payload_size_wide(&self, i: u32, x: u8) -> (u32, u32) {
        let sz: u32;
        let n: u32;
        let b = |k: u32| u32::from(self.at(i + k));
        if x == 13 {
            if i + 2 >= self.n_blob {
                return (0, 0);
            }
            sz = (b(1) << 8) + b(2);
            n = 3;
        } else if x == 14 {
            if i + 4 >= self.n_blob {
                return (0, 0);
            }
            sz = (b(1) << 24) + (b(2) << 16) + (b(3) << 8) + b(4);
            n = 5;
        } else {
            if i + 8 >= self.n_blob || b(1) != 0 || b(2) != 0 || b(3) != 0 || b(4) != 0 {
                return (0, 0);
            }
            sz = (b(5) << 24) + (b(6) << 16) + (b(7) << 8) + b(8);
            n = 9;
        }
        if i64::from(i) + i64::from(sz) + i64::from(n) > i64::from(self.n_blob)
            && i64::from(i) + i64::from(sz) + i64::from(n) > i64::from(self.n_blob) - i64::from(self.delta)
        {
            return (0, 0);
        }
        (n, sz)
    }

    /// `jsonbArrayCount()`: given that a JSONB_ARRAY object starts at offset `i_root`, return
    /// the number of entries in that array.
    pub fn array_count(&self, i_root: u32) -> u32 {
        let (mut n, sz) = self.payload_size(i_root);
        let i_end = i_root + n + sz;
        let mut k = 0u32;
        let mut i = i_root + n;
        while n > 0 && i < i_end {
            let (n2, sz2) = self.payload_size(i);
            n = n2;
            i += sz2 + n;
            k += 1;
        }
        k
    }

    /// `jsonAfterEditSizeAdjust()`: edit the payload size of the element at `i_root` by the
    /// amount in `delta`.
    pub fn after_edit_size_adjust(&mut self, i_root: u32) {
        debug_assert!(self.delta != 0);
        let n_blob = self.n_blob;
        self.n_blob = self.n_blob_alloc();
        let (_, mut sz) = self.payload_size(i_root);
        self.n_blob = n_blob;
        sz = sz.wrapping_add(self.delta as u32);
        self.delta += self.blob_change_payload_size(i_root, sz);
    }

    /// `jsonBlobOverwrite()` (`json.c:2694`): if the JSONB at `a_ins` can be expanded (by
    /// denormalizing the size field) by `d` bytes, write the expansion at `i_out` and return
    /// true.
    fn blob_overwrite(&mut self, i_out: u32, a_ins: &[u8], d: u32) -> bool {
        // Lookup table for the upper 4 bits of the first byte of the expanded a_ins[]
        const A_TYPE: [u8; 8] = [0xc0, 0xd0, 0, 0xe0, 0, 0, 0, 0xf0];
        let n_ins = a_ins.len() as u32;
        if (a_ins[0] & 0x0f) <= 2 {
            return false; // Cannot enlarge NULL, true, false
        }
        let mut i: u32;
        let sz_hdr: u32;
        match a_ins[0] >> 4 {
            12 => {
                if ((1u32 << d) & 0x8a) == 0 {
                    return false; // d must be 1, 3, or 7
                }
                i = d + 2;
                sz_hdr = 2;
            }
            13 => {
                if d != 2 && d != 6 {
                    return false;
                }
                i = d + 3;
                sz_hdr = 3;
            }
            14 => {
                if d != 4 {
                    return false;
                }
                i = 9;
                sz_hdr = 5;
            }
            15 => return false,
            _ => {
                if ((1u32 << d) & 0x116) == 0 {
                    return false; // d must be 1, 2, 4, or 8
                }
                i = d + 1;
                sz_hdr = 1;
            }
        }
        let out = i_out as usize;
        let v = self.owned_mut();
        v[out] = (a_ins[0] & 0x0f) | A_TYPE[(i - 2) as usize];
        let payload = &a_ins[sz_hdr as usize..];
        v[out + i as usize..out + i as usize + payload.len()].copy_from_slice(payload);
        let mut sz_payload = n_ins - sz_hdr;
        loop {
            i -= 1;
            v[out + i as usize] = (sz_payload & 0xff) as u8;
            if i == 1 {
                break;
            }
            sz_payload >>= 8;
        }
        true
    }

    /// `jsonBlobEdit()` (`json.c:2788`): modify the JSONB blob by removing `n_del` bytes of
    /// content beginning at `i_del`, and replacing them with the bytes in `a_ins`. If
    /// `a_ins` is `None`, `n_ins` bytes of uninitialized space are created at `i_del`.
    pub fn blob_edit(&mut self, i_del: u32, n_del: u32, a_ins: Option<&[u8]>, n_ins: u32) {
        let d = i64::from(n_ins) - i64::from(n_del);
        if d < 0 && d >= -8 {
            if let Some(ins) = a_ins {
                if self.blob_overwrite(i_del, &ins[..n_ins as usize], (-d) as u32) {
                    return;
                }
            }
        }
        if d != 0 {
            if i64::from(self.n_blob) + d > i64::from(self.n_blob_alloc()) {
                self.blob_expand((i64::from(self.n_blob) + d) as u64);
                if self.oom {
                    return;
                }
            }
            let n_blob = self.n_blob as usize;
            let from = (i_del + n_del) as usize;
            let to = (i_del + n_ins) as usize;
            self.owned_mut().copy_within(from..n_blob, to);
            self.n_blob = (i64::from(self.n_blob) + d) as u32;
            self.delta += d as i32;
        }
        if n_ins != 0 {
            if let Some(ins) = a_ins {
                let i = i_del as usize;
                self.owned_mut()[i..i + n_ins as usize].copy_from_slice(&ins[..n_ins as usize]);
            }
        }
    }
}

/// `jsonArgIsJsonb()` (`json.c:3880`): if `blob` is a BLOB argument that seems like a JSONB
/// blob, initialize `p` to point to that JSONB and return true.
///
/// For small BLOBs (having no more than 7 bytes of payload) a full validity check is done. For
/// larger BLOBs only the size of the outermost element is checked.
pub fn json_arg_is_jsonb<'a>(blob: &'a [u8], p: &mut JsonParse<'a>) -> bool {
    p.a_blob = Bytes::Borrowed(blob);
    p.n_blob = blob.len() as u32;
    if p.n_blob > 0 {
        let c = blob[0];
        if (c & 0x0f) <= JSONB_OBJECT {
            let (n, sz) = p.payload_size(0);
            if n > 0
                && sz + n == p.n_blob
                && ((c & 0x0f) > JSONB_FALSE || sz == 0)
                && (sz > 7 || (c != 0x7b && c != 0x5b && !is_digit(c)) || p.validity_check(0, p.n_blob, 1) == 0)
            {
                return true;
            }
        }
    }
    p.a_blob = Bytes::Borrowed(&[]);
    p.n_blob = 0;
    false
}

// ---------------------------------------------------------------------------------------------
// JSONB validity check (json.c:1473)
// ---------------------------------------------------------------------------------------------

impl JsonParse<'_> {
    /// `jsonbValidityCheck()`: check a single element of the JSONB for validity. The element
    /// starts at offset `i` and must end at the last byte before `i_end`. Returns 0 if
    /// everything is correct, else the 1-based byte offset of the error.
    pub fn validity_check(&self, i: u32, i_end: u32, i_depth: u32) -> u32 {
        if i_depth > JSON_MAX_DEPTH {
            return i + 1;
        }
        let (n, sz) = self.payload_size(i);
        if n == 0 {
            return i + 1; // Checked by caller
        }
        if i + n + sz != i_end {
            return i + 1; // Checked by caller
        }
        let mut x = self.at(i) & 0x0f;
        let z = |k: u32| self.at(k);
        match x {
            JSONB_NULL | JSONB_TRUE | JSONB_FALSE => {
                if n + sz == 1 { 0 } else { i + 1 }
            }
            JSONB_INT => {
                if sz < 1 {
                    return i + 1;
                }
                let mut j = i + n;
                if z(j) == b'-' {
                    j += 1;
                    if sz < 2 {
                        return i + 1;
                    }
                }
                let k = i + n + sz;
                if z(j) == b'0' && j + 1 < k {
                    return j + 1;
                }
                while j < k {
                    if is_digit(z(j)) {
                        j += 1;
                    } else {
                        return j + 1;
                    }
                }
                0
            }
            JSONB_INT5 => {
                if sz < 3 {
                    return i + 1;
                }
                let mut j = i + n;
                if z(j) == b'-' {
                    if sz < 4 {
                        return i + 1;
                    }
                    j += 1;
                }
                if z(j) != b'0' {
                    return i + 1;
                }
                if z(j + 1) != b'x' && z(j + 1) != b'X' {
                    return j + 2;
                }
                j += 2;
                let k = i + n + sz;
                while j < k {
                    if is_xdigit(z(j)) {
                        j += 1;
                    } else {
                        return j + 1;
                    }
                }
                0
            }
            JSONB_FLOAT | JSONB_FLOAT5 => {
                let mut seen = 0u8; // 0: initial. 1: '.' seen  2: 'e' seen
                if sz < 2 {
                    return i + 1;
                }
                let mut j = i + n;
                let k = j + sz;
                if z(j) == b'-' {
                    j += 1;
                    if sz < 3 {
                        return i + 1;
                    }
                }
                if z(j) == b'.' {
                    if x == JSONB_FLOAT {
                        return j + 1;
                    }
                    if !is_digit(z(j + 1)) {
                        return j + 1;
                    }
                    j += 2;
                    seen = 1;
                } else if z(j) == b'0' {
                    if x == JSONB_FLOAT {
                        if j + 3 > k {
                            return j + 1;
                        }
                        if z(j + 1) != b'.' && z(j + 1) != b'e' && z(j + 1) != b'E' {
                            return j + 1;
                        }
                        j += 1;
                    } else if is_digit(z(j + 1)) {
                        return j + 1; // A leading zero is not allowed, even in JSON5
                    }
                }
                while j < k {
                    if is_digit(z(j)) {
                        j += 1;
                        continue;
                    }
                    if z(j) == b'.' {
                        if seen > 0 {
                            return j + 1;
                        }
                        if x == JSONB_FLOAT && (j == k - 1 || !is_digit(z(j + 1))) {
                            return j + 1;
                        }
                        seen = 1;
                        j += 1;
                        continue;
                    }
                    if z(j) == b'e' || z(j) == b'E' {
                        if seen == 2 || j == i + n || (j == i + n + 1 && z(i + n) == b'-') {
                            return j + 1;
                        }
                        if j == k - 1 {
                            return j + 1;
                        }
                        if z(j + 1) == b'+' || z(j + 1) == b'-' {
                            j += 1;
                            if j == k - 1 {
                                return j + 1;
                            }
                        }
                        seen = 2;
                        j += 1;
                        continue;
                    }
                    return j + 1;
                }
                if seen == 0 {
                    return i + 1;
                }
                0
            }
            JSONB_TEXT => {
                let payload = self.slice(i + n, sz);
                let ok = json_ok_or_squote_run_len(payload);
                if ok < payload.len() {
                    return i + n + ok as u32 + 1;
                }
                0
            }
            JSONB_TEXTJ | JSONB_TEXT5 => {
                let mut j = i + n;
                let k = j + sz;
                while j < k {
                    let ok = json_ok_or_squote_run_len(self.slice(j, k - j)) as u32;
                    j += ok;
                    if j >= k {
                        break;
                    }
                    if !JSON_IS_OK[z(j) as usize] && z(j) != b'\'' {
                        if z(j) == b'"' {
                            if x == JSONB_TEXTJ {
                                return j + 1;
                            }
                        } else if z(j) <= 0x1f {
                            // Control characters in JSON5 string literals are ok
                            if x == JSONB_TEXTJ {
                                return j + 1;
                            }
                        } else if z(j) != b'\\' || j + 1 >= k {
                            return j + 1;
                        } else if b"\"\\/bfnrt".contains(&z(j + 1)) {
                            j += 1;
                        } else if z(j + 1) == b'u' {
                            if j + 5 >= k {
                                return j + 1;
                            }
                            if !json_is4hex(self.slice(j + 2, 4)) {
                                return j + 1;
                            }
                            j += 1;
                        } else if x != JSONB_TEXT5 {
                            return j + 1;
                        } else {
                            let (c, sz_c) = unescape_one_char(self.slice(j, k - j), k - j);
                            if c == JSON_INVALID_CHAR {
                                return j + 1;
                            }
                            j += sz_c - 1;
                        }
                    }
                    j += 1;
                }
                0
            }
            JSONB_TEXTRAW => 0,
            JSONB_ARRAY => {
                let mut j = i + n;
                let k = j + sz;
                while j < k {
                    let (n, sz) = self.payload_size(j);
                    if n == 0 {
                        return j + 1;
                    }
                    if j + n + sz > k {
                        return j + 1;
                    }
                    let sub = self.validity_check(j, j + n + sz, i_depth + 1);
                    if sub != 0 {
                        return sub;
                    }
                    j += n + sz;
                }
                debug_assert!(j == k);
                0
            }
            JSONB_OBJECT => {
                let mut cnt = 0u32;
                let mut j = i + n;
                let k = j + sz;
                while j < k {
                    let (n, sz) = self.payload_size(j);
                    if n == 0 {
                        return j + 1;
                    }
                    if j + n + sz > k {
                        return j + 1;
                    }
                    if (cnt & 1) == 0 {
                        x = self.at(j) & 0x0f;
                        if !(JSONB_TEXT..=JSONB_TEXTRAW).contains(&x) {
                            return j + 1;
                        }
                    }
                    let sub = self.validity_check(j, j + n + sz, i_depth + 1);
                    if sub != 0 {
                        return sub;
                    }
                    cnt += 1;
                    j += n + sz;
                }
                debug_assert!(j == k);
                if (cnt & 1) != 0 {
                    return j + 1;
                }
                0
            }
            _ => i + 1,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The text parser (json.c:1557)
// ---------------------------------------------------------------------------------------------

/// `aNanInfName[]` (`json.c:1017`): extra floating-point literals to allow in JSON.
const NAN_INF_NAME: [(u8, u8, usize, u8, &[u8]); 5] = [
    (b'i', b'I', 3, JSONB_FLOAT, b"inf"),
    (b'i', b'I', 8, JSONB_FLOAT, b"infinity"),
    (b'n', b'N', 3, JSONB_NULL, b"nan"),
    (b'q', b'Q', 4, JSONB_NULL, b"qnan"),
    (b's', b'S', 4, JSONB_NULL, b"snan"),
];

impl JsonParse<'_> {
    /// `jsonTranslateTextToBlob()` (`json.c:1557`): translate a single element of JSON text at
    /// `z[i]` into its equivalent binary JSONB representation, appended to `aBlob`.
    ///
    /// Returns the index of the first character past the end of the element parsed, or one of
    /// the following special result codes:
    ///
    /// ```text
    ///      0    End of input
    ///     -1    Syntax error or OOM
    ///     -2    '}' seen   \
    ///     -3    ']' seen    \___  For these returns, iErr is set to
    ///     -4    ',' seen    /     the index in zJson[] of the seen character
    ///     -5    ':' seen   /
    /// ```
    pub fn translate_text_to_blob(&mut self, z: &[u8], i: u32) -> i32 {
        let mut i = i;
        let zc = |k: u32| zget(z, k as usize);
        loop {
            // json_parse_restart:
            match zc(i) {
                b'{' => {
                    // Parse object
                    let i_this = self.n_blob;
                    self.blob_append_node(JSONB_OBJECT, u64::from(self.n_json.wrapping_sub(i)), None);
                    self.i_depth = self.i_depth.wrapping_add(1);
                    if u32::from(self.i_depth) > JSON_MAX_DEPTH {
                        self.i_err = i;
                        return -1;
                    }
                    let i_start = self.n_blob;
                    let mut j = i + 1;
                    loop {
                        let i_blob = self.n_blob;
                        let mut x = self.translate_text_to_blob(z, j);
                        let mut label = false;
                        if x <= 0 {
                            if x == -2 {
                                j = self.i_err;
                                if self.n_blob != i_start {
                                    self.has_nonstd = true;
                                }
                                break;
                            }
                            label = true;
                        }
                        loop {
                            if label {
                                // json_parse_label_identifier:
                                j += json5_whitespace(z, j as usize) as u32;
                                let mut op = JSONB_TEXT;
                                if json_id1(zc(j))
                                    || (zc(j) == b'\\' && json_is4hex_b(z.get(j as usize + 1..).unwrap_or(&[]), &mut op))
                                {
                                    let mut k = j + 1;
                                    while (json_id2(zc(k)) && json5_whitespace(z, k as usize) == 0)
                                        || (zc(k) == b'\\'
                                            && json_is4hex_b(z.get(k as usize + 1..).unwrap_or(&[]), &mut op))
                                    {
                                        k += 1;
                                    }
                                    debug_assert!(i_blob == self.n_blob);
                                    self.blob_append_node(op, u64::from(k - j), Some(&z[j as usize..k as usize]));
                                    self.has_nonstd = true;
                                    x = k as i32;
                                } else {
                                    if x != -1 {
                                        self.i_err = j;
                                    }
                                    return -1;
                                }
                            }
                            if self.oom {
                                return -1;
                            }
                            let t = self.at(i_blob) & 0x0f;
                            if !(JSONB_TEXT..=JSONB_TEXTRAW).contains(&t) {
                                if json_id1(zc(j + json5_whitespace(z, j as usize) as u32)) {
                                    // JSON5 unquoted label that spells a keyword or special
                                    // number: true, false, null, NaN, Infinity.
                                    self.n_blob = i_blob;
                                    x = 0;
                                    label = true;
                                    continue;
                                }
                                self.i_err = j;
                                return -1;
                            }
                            break;
                        }
                        j = x as u32;
                        let mut skip_label_value = false;
                        if zc(j) == b':' {
                            j += 1;
                        } else {
                            if json_isspace(zc(j)) {
                                // strspn() is not helpful here
                                loop {
                                    j += 1;
                                    if !json_isspace(zc(j)) {
                                        break;
                                    }
                                }
                                if zc(j) == b':' {
                                    j += 1;
                                    skip_label_value = true;
                                }
                            }
                            if !skip_label_value {
                                x = self.translate_text_to_blob(z, j);
                                if x != -5 {
                                    if x != -1 {
                                        self.i_err = j;
                                    }
                                    return -1;
                                }
                                j = self.i_err + 1;
                            }
                        }
                        // parse_object_value:
                        x = self.translate_text_to_blob(z, j);
                        if x <= 0 {
                            if x != -1 {
                                self.i_err = j;
                            }
                            return -1;
                        }
                        j = x as u32;
                        if zc(j) == b',' {
                            j += 1;
                            continue;
                        } else if zc(j) == b'}' {
                            break;
                        } else {
                            if json_isspace(zc(j)) {
                                j += 1;
                                while json_isspace(zc(j)) {
                                    j += 1;
                                }
                                if zc(j) == b',' {
                                    j += 1;
                                    continue;
                                } else if zc(j) == b'}' {
                                    break;
                                }
                            }
                            x = self.translate_text_to_blob(z, j);
                            if x == -4 {
                                j = self.i_err;
                                j += 1;
                                continue;
                            }
                            if x == -2 {
                                j = self.i_err;
                                break;
                            }
                        }
                        self.i_err = j;
                        return -1;
                    }
                    self.blob_change_payload_size(i_this, self.n_blob - i_start);
                    self.i_depth = self.i_depth.wrapping_sub(1);
                    return (j + 1) as i32;
                }
                b'[' => {
                    // Parse array
                    let i_this = self.n_blob;
                    debug_assert!(i <= self.n_json);
                    self.blob_append_node(JSONB_ARRAY, u64::from(self.n_json.wrapping_sub(i)), None);
                    let i_start = self.n_blob;
                    if self.oom {
                        return -1;
                    }
                    self.i_depth = self.i_depth.wrapping_add(1);
                    if u32::from(self.i_depth) > JSON_MAX_DEPTH {
                        self.i_err = i;
                        return -1;
                    }
                    let mut j = i + 1;
                    loop {
                        let mut x = self.translate_text_to_blob(z, j);
                        if x <= 0 {
                            if x == -3 {
                                j = self.i_err;
                                if self.n_blob != i_start {
                                    self.has_nonstd = true;
                                }
                                break;
                            }
                            if x != -1 {
                                self.i_err = j;
                            }
                            return -1;
                        }
                        j = x as u32;
                        if zc(j) == b',' {
                            j += 1;
                            continue;
                        } else if zc(j) == b']' {
                            break;
                        } else {
                            if json_isspace(zc(j)) {
                                j += 1;
                                while json_isspace(zc(j)) {
                                    j += 1;
                                }
                                if zc(j) == b',' {
                                    j += 1;
                                    continue;
                                } else if zc(j) == b']' {
                                    break;
                                }
                            }
                            x = self.translate_text_to_blob(z, j);
                            if x == -4 {
                                j = self.i_err;
                                j += 1;
                                continue;
                            }
                            if x == -3 {
                                j = self.i_err;
                                break;
                            }
                        }
                        self.i_err = j;
                        return -1;
                    }
                    self.blob_change_payload_size(i_this, self.n_blob - i_start);
                    self.i_depth = self.i_depth.wrapping_sub(1);
                    return (j + 1) as i32;
                }
                c0 @ (b'\'' | b'"') => {
                    // Parse string
                    let mut opcode = JSONB_TEXT;
                    if c0 == b'\'' {
                        self.has_nonstd = true;
                    }
                    let c_delim = zc(i);
                    let mut j = i + 1;
                    loop {
                        if let Some(rem) = z.get(j as usize..) {
                            j += json_ok_run_len(rem) as u32;
                        }
                        let mut c = zc(j);
                        if c == c_delim {
                            break;
                        } else if c == b'\\' {
                            j += 1;
                            c = zc(j);
                            if c == b'"'
                                || c == b'\\'
                                || c == b'/'
                                || c == b'b'
                                || c == b'f'
                                || c == b'n'
                                || c == b'r'
                                || c == b't'
                                || (c == b'u' && json_is4hex(z.get(j as usize + 1..).unwrap_or(&[])))
                            {
                                if opcode == JSONB_TEXT {
                                    opcode = JSONB_TEXTJ;
                                }
                            } else if c == b'\''
                                || c == b'v'
                                || c == b'\n'
                                || (c == b'0' && !is_digit(zc(j + 1))) // Correct implementation
                                || (0xe2 == c && 0x80 == zc(j + 1) && (0xa8 == zc(j + 2) || 0xa9 == zc(j + 2)))
                                || (c == b'x' && json_is2hex(z.get(j as usize + 1..).unwrap_or(&[])))
                            {
                                opcode = JSONB_TEXT5;
                                self.has_nonstd = true;
                            } else if c == b'\r' {
                                if zc(j + 1) == b'\n' {
                                    j += 1;
                                }
                                opcode = JSONB_TEXT5;
                                self.has_nonstd = true;
                            } else {
                                self.i_err = j;
                                return -1;
                            }
                        } else if c <= 0x1f {
                            if c == 0 {
                                self.i_err = j;
                                return -1;
                            }
                            // Control characters are not allowed in canonical JSON string
                            // literals, but are allowed in JSON5 string literals.
                            opcode = JSONB_TEXT5;
                            self.has_nonstd = true;
                        } else if c == b'"' {
                            opcode = JSONB_TEXT5;
                        }
                        j += 1;
                    }
                    let a = (i + 1) as usize;
                    let b = (j as usize).max(a);
                    self.blob_append_node(opcode, u64::from(j - 1 - i), Some(&z[a.min(z.len())..b.min(z.len())]));
                    return (j + 1) as i32;
                }
                b't' => {
                    if strncmp_eq(z, i as usize, b"true") && !is_alnum(zc(i + 4)) {
                        self.blob_append_one_byte(JSONB_TRUE);
                        return (i + 4) as i32;
                    }
                    self.i_err = i;
                    return -1;
                }
                b'f' => {
                    if strncmp_eq(z, i as usize, b"false") && !is_alnum(zc(i + 5)) {
                        self.blob_append_one_byte(JSONB_FALSE);
                        return (i + 5) as i32;
                    }
                    self.i_err = i;
                    return -1;
                }
                c0 @ (b'+' | b'.' | b'-' | b'0'..=b'9') => {
                    // Parse number. t: Bit 0x01: JSON5. Bit 0x02: FLOAT
                    let mut t: u8 = 0;
                    let mut seen_e = false;
                    let mut j: u32 = 0;
                    // 0: parse_number, 1: parse_number_2, 2: parse_number_finish
                    let mut stage = 0u8;
                    if c0 == b'+' {
                        self.has_nonstd = true;
                    } else if c0 == b'.' {
                        if is_digit(zc(i + 1)) {
                            self.has_nonstd = true;
                            t = 0x03;
                            stage = 1;
                        } else {
                            self.i_err = i;
                            return -1;
                        }
                    }
                    if stage == 0 {
                        // parse_number:
                        let c = zc(i);
                        if c <= b'0' {
                            if c == b'0' {
                                if (zc(i + 1) == b'x' || zc(i + 1) == b'X') && is_xdigit(zc(i + 2)) {
                                    self.has_nonstd = true;
                                    t = 0x01;
                                    j = i + 3;
                                    while is_xdigit(zc(j)) {
                                        j += 1;
                                    }
                                    stage = 2;
                                } else if is_digit(zc(i + 1)) {
                                    self.i_err = i + 1;
                                    return -1;
                                }
                            } else {
                                if !is_digit(zc(i + 1)) {
                                    // JSON5 allows for "+Infinity" and "-Infinity" using
                                    // exactly that case. SQLite also allows these in any case
                                    // and it allows "+inf" and "-inf".
                                    if (zc(i + 1) == b'I' || zc(i + 1) == b'i') && strnicmp_eq(z, i as usize + 1, b"inf") {
                                        self.has_nonstd = true;
                                        if zc(i) == b'-' {
                                            self.blob_append_node(JSONB_FLOAT, 6, Some(b"-9e999"));
                                        } else {
                                            self.blob_append_node(JSONB_FLOAT, 5, Some(b"9e999"));
                                        }
                                        return (i + if strnicmp_eq(z, i as usize + 4, b"inity") { 9 } else { 4 }) as i32;
                                    }
                                    if zc(i + 1) == b'.' {
                                        self.has_nonstd = true;
                                        t |= 0x01;
                                        stage = 1;
                                    } else {
                                        self.i_err = i;
                                        return -1;
                                    }
                                } else if zc(i + 1) == b'0' {
                                    if is_digit(zc(i + 2)) {
                                        self.i_err = i + 1;
                                        return -1;
                                    } else if (zc(i + 2) == b'x' || zc(i + 2) == b'X') && is_xdigit(zc(i + 3)) {
                                        self.has_nonstd = true;
                                        t |= 0x01;
                                        j = i + 4;
                                        while is_xdigit(zc(j)) {
                                            j += 1;
                                        }
                                        stage = 2;
                                    }
                                }
                            }
                        }
                        if stage == 0 {
                            stage = 1;
                        }
                    }
                    if stage == 1 {
                        // parse_number_2:
                        j = i + 1;
                        loop {
                            let mut c = zc(j);
                            if is_digit(c) {
                                j += 1;
                                continue;
                            }
                            if c == b'.' {
                                if (t & 0x02) != 0 {
                                    self.i_err = j;
                                    return -1;
                                }
                                t |= 0x02;
                                j += 1;
                                continue;
                            }
                            if c == b'e' || c == b'E' {
                                if zc(j - 1) < b'0' {
                                    if zc(j - 1) == b'.' && j >= i + 2 && is_digit(zc(j - 2)) {
                                        self.has_nonstd = true;
                                        t |= 0x01;
                                    } else {
                                        self.i_err = j;
                                        return -1;
                                    }
                                }
                                if seen_e {
                                    self.i_err = j;
                                    return -1;
                                }
                                t |= 0x02;
                                seen_e = true;
                                c = zc(j + 1);
                                if c == b'+' || c == b'-' {
                                    j += 1;
                                    c = zc(j + 1);
                                }
                                if !c.is_ascii_digit() {
                                    self.i_err = j;
                                    return -1;
                                }
                                j += 1;
                                continue;
                            }
                            break;
                        }
                        if zc(j - 1) < b'0' {
                            if zc(j - 1) == b'.' && j >= i + 2 && is_digit(zc(j - 2)) {
                                self.has_nonstd = true;
                                t |= 0x01;
                            } else {
                                self.i_err = j;
                                return -1;
                            }
                        }
                    }
                    // parse_number_finish:
                    let mut i2 = i;
                    if zc(i2) == b'+' {
                        i2 += 1;
                    }
                    self.blob_append_node(JSONB_INT + t, u64::from(j - i2), Some(&z[i2 as usize..j as usize]));
                    return j as i32;
                }
                b'}' => {
                    self.i_err = i;
                    return -2; // End of {...}
                }
                b']' => {
                    self.i_err = i;
                    return -3; // End of [...]
                }
                b',' => {
                    self.i_err = i;
                    return -4; // List separator
                }
                b':' => {
                    self.i_err = i;
                    return -5; // Object label/value separator
                }
                0 => return 0, // End of file
                0x09 | 0x0a | 0x0d | 0x20 => {
                    i += 1;
                    while json_isspace(zc(i)) {
                        i += 1;
                    }
                    continue; // goto json_parse_restart
                }
                0x0b | 0x0c | b'/' | 0xc2 | 0xe1 | 0xe2 | 0xe3 | 0xef => {
                    let j = json5_whitespace(z, i as usize) as u32;
                    if j > 0 {
                        i += j;
                        self.has_nonstd = true;
                        continue; // goto json_parse_restart
                    }
                    self.i_err = i;
                    return -1;
                }
                c0 => {
                    if c0 == b'n' {
                        if strncmp_eq(z, i as usize, b"null") && !is_alnum(zc(i + 4)) {
                            self.blob_append_one_byte(JSONB_NULL);
                            return (i + 4) as i32;
                        }
                        // fall-through into the default case that checks for NaN
                    }
                    let c = zc(i);
                    for (c1, c2, nn, e_type, z_match) in NAN_INF_NAME {
                        if c != c1 && c != c2 {
                            continue;
                        }
                        if !strnicmp_eq(z, i as usize, z_match) {
                            continue;
                        }
                        if is_alnum(zc(i + nn as u32)) {
                            continue;
                        }
                        if e_type == JSONB_FLOAT {
                            self.blob_append_node(JSONB_FLOAT, 5, Some(b"9e999"));
                        } else {
                            self.blob_append_one_byte(JSONB_NULL);
                        }
                        self.has_nonstd = true;
                        return (i + nn as u32) as i32;
                    }
                    self.i_err = i;
                    return -1; // Syntax error
                }
            }
        }
    }

    /// `jsonConvertTextToBlob()` (`json.c:2083`): parse a complete JSON string held in
    /// `zJson`. Returns the error message `sqlite3_result_error()` would be given when it
    /// fails (the caller reports it only when C passes a `pCtx`).
    pub fn convert_text_to_blob(&mut self) -> std::result::Result<(), &'static str> {
        let zbytes = self.z_json.take().unwrap_or_default();
        let r = self.convert_text_to_blob_z(zbytes.as_slice());
        self.z_json = Some(zbytes);
        match r {
            Ok(()) => Ok(()),
            Err(m) => {
                // jsonParseReset(pParse)
                let keep = self.z_json.take();
                self.reset();
                self.z_json = keep;
                Err(m)
            }
        }
    }

    fn convert_text_to_blob_z(&mut self, z_json: &[u8]) -> std::result::Result<(), &'static str> {
        let mut i = self.translate_text_to_blob(z_json, 0);
        if self.oom {
            i = -1;
        }
        if i > 0 {
            let mut i = i as u32;
            while json_isspace(zget(z_json, i as usize)) {
                i += 1;
            }
            if zget(z_json, i as usize) != 0 {
                i += json5_whitespace(z_json, i as usize) as u32;
                if zget(z_json, i as usize) != 0 {
                    self.i_err = i;
                    return Err("malformed JSON");
                }
                self.has_nonstd = true;
            }
        } else if self.oom {
            return Err("out of memory");
        } else {
            return Err("malformed JSON");
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Blob to text (json.c:2429)
// ---------------------------------------------------------------------------------------------

/// `jsonTranslateBlobToText()` (`json.c:2477`): translate the binary JSONB representation of
/// JSON beginning at `aBlob[i]` into a JSON text string, appended to `out`. Returns the index
/// in `aBlob[]` of the first byte past the end of the element that is translated.
pub fn translate_blob_to_text(p: &mut JsonParse<'_>, i: u32, out: &mut JsonString) -> u32 {
    let (n, sz) = p.payload_size(i);
    if n == 0 {
        out.e_err |= JSTRING_MALFORMED;
        return p.n_blob + 1;
    }
    match p.at(i) & 0x0f {
        JSONB_NULL => {
            out.append_raw_nz(b"null");
            return i + 1;
        }
        JSONB_TRUE => {
            out.append_raw_nz(b"true");
            return i + 1;
        }
        JSONB_FALSE => {
            out.append_raw_nz(b"false");
            return i + 1;
        }
        JSONB_INT | JSONB_FLOAT => {
            if sz == 0 {
                out.e_err |= JSTRING_MALFORMED;
            } else {
                out.append_raw(p.slice(i + n, sz));
            }
        }
        JSONB_INT5 => {
            // Integer literal in hexadecimal notation (jsonTranslateBlobInt5ToText)
            match json_convert_integer(p.slice(i + n, sz)) {
                JsonInt::Int(v) => out.append_i64(v),
                JsonInt::Real(r) => out.append_real(r),
                JsonInt::Syntax => out.e_err |= JSTRING_MALFORMED,
            }
            return i + n + sz;
        }
        JSONB_FLOAT5 => {
            // Float literal missing digits beside "."
            let zin = p.slice(i + n, sz).to_vec();
            let mut k = 0usize;
            if sz == 0 {
                out.e_err |= JSTRING_MALFORMED;
            } else {
                let mut bad = false;
                if zin[0] == b'-' {
                    out.append_char(b'-');
                    if sz <= 1 {
                        out.e_err |= JSTRING_MALFORMED;
                        bad = true;
                    }
                    k = 1;
                }
                if !bad {
                    if zin[k] == b'.' {
                        out.append_char(b'0');
                    }
                    while k < sz as usize {
                        out.append_char(zin[k]);
                        if zin[k] == b'.' && (k + 1 == sz as usize || !is_digit(zin[k + 1])) {
                            out.append_char(b'0');
                        }
                        k += 1;
                    }
                }
            }
        }
        JSONB_TEXT | JSONB_TEXTJ => {
            let zin = p.slice(i + n, sz);
            if out.dead {
                return i + n + sz;
            }
            if out.used() + u64::from(sz) + 2 <= out.n_alloc || !out.grow(u64::from(sz) + 2) {
                out.buf.push(b'"');
                out.buf.extend_from_slice(zin);
                out.buf.push(b'"');
            }
        }
        JSONB_TEXT5 => {
            let all = p.slice(i + n, sz).to_vec();
            let mut zi = 0usize;
            let mut sz2 = sz;
            out.append_char(b'"');
            while sz2 > 0 {
                let k = json_ok_or_squote_run_len(&all[zi..zi + sz2 as usize]);
                if k > 0 {
                    out.append_raw_nz(&all[zi..zi + k]);
                    if k >= sz2 as usize {
                        break;
                    }
                    zi += k;
                    sz2 -= k as u32;
                }
                if all[zi] == b'"' {
                    out.append_raw_nz(b"\\\"");
                    zi += 1;
                    sz2 -= 1;
                    continue;
                }
                if all[zi] <= 0x1f {
                    if out.used() + 7 > out.n_alloc && out.grow(7) {
                        break;
                    }
                    out.append_control_char(all[zi]);
                    zi += 1;
                    sz2 -= 1;
                    continue;
                }
                debug_assert!(all[zi] == b'\\');
                if sz2 < 2 {
                    out.e_err |= JSTRING_MALFORMED;
                    break;
                }
                match all[zi + 1] {
                    b'\'' => out.append_char(b'\''),
                    b'v' => out.append_raw_nz(b"\\u000b"),
                    b'x' => {
                        // json.c:2685 (trunk 0b2dd11): reject \x unless followed by two hex digits
                        if sz2 < 4 || !json_is2hex(&all[zi + 2..zi + 4]) {
                            out.e_err |= JSTRING_MALFORMED;
                            sz2 = 2;
                        } else {
                            out.append_raw_nz(b"\\u00");
                            out.append_raw_nz(&all[zi + 2..zi + 4]);
                            zi += 2;
                            sz2 -= 2;
                        }
                    }
                    b'0' => out.append_raw_nz(b"\\u0000"),
                    b'\r' => {
                        if sz2 > 2 && all[zi + 2] == b'\n' {
                            zi += 1;
                            sz2 -= 1;
                        }
                    }
                    b'\n' => {}
                    0xe2 => {
                        // '\' followed by either U+2028 or U+2029 is ignored as whitespace.
                        if sz2 < 4
                            || 0x80 != all[zi + 2]
                            || (0xa8 != all[zi + 3] && 0xa9 != all[zi + 3])
                        {
                            out.e_err |= JSTRING_MALFORMED;
                            sz2 = 2;
                        } else {
                            zi += 2;
                            sz2 -= 2;
                        }
                    }
                    _ => out.append_raw_nz(&all[zi..zi + 2]),
                }
                debug_assert!(sz2 >= 2);
                zi += 2;
                sz2 -= 2;
            }
            out.append_char(b'"');
        }
        JSONB_TEXTRAW => {
            let zin = p.slice(i + n, sz).to_vec();
            out.append_string(&zin);
        }
        JSONB_ARRAY => {
            out.append_char(b'[');
            let mut j = i + n;
            let i_end = j + sz;
            p.i_depth = p.i_depth.wrapping_add(1);
            if u32::from(p.i_depth) > JSON_MAX_DEPTH {
                out.too_deep();
            }
            while j < i_end && out.e_err == 0 {
                j = translate_blob_to_text(p, j, out);
                out.append_char(b',');
            }
            p.i_depth = p.i_depth.wrapping_sub(1);
            if j > i_end {
                out.e_err |= JSTRING_MALFORMED;
            }
            if sz > 0 {
                out.trim_one_char();
            }
            out.append_char(b']');
        }
        JSONB_OBJECT => {
            let mut x = 0u32;
            out.append_char(b'{');
            let mut j = i + n;
            let i_end = j + sz;
            p.i_depth = p.i_depth.wrapping_add(1);
            if u32::from(p.i_depth) > JSON_MAX_DEPTH {
                out.too_deep();
            }
            while j < i_end && out.e_err == 0 {
                j = translate_blob_to_text(p, j, out);
                out.append_char(if (x & 1) != 0 { b',' } else { b':' });
                x += 1;
            }
            p.i_depth = p.i_depth.wrapping_sub(1);
            if (x & 1) != 0 || j > i_end {
                out.e_err |= JSTRING_MALFORMED;
            }
            if sz > 0 {
                out.trim_one_char();
            }
            out.append_char(b'}');
        }
        _ => {
            out.e_err |= JSTRING_MALFORMED;
        }
    }
    i + n + sz
}

/// `JsonPretty` (`json.c:2694`): context for the recursion of json_pretty().
pub struct JsonPretty<'p, 'a> {
    pub p_parse: &'p mut JsonParse<'a>,
    pub z_indent: Vec<u8>,
    pub n_indent: u32,
}

impl JsonPretty<'_, '_> {
    /// `jsonPrettyIndent()`
    fn indent(&self, out: &mut JsonString) {
        for _ in 0..self.n_indent {
            out.append_raw(&self.z_indent);
        }
    }
}

/// `jsonTranslateBlobToPrettyText()` (`json.c:2737`): a variant of [`translate_blob_to_text`]
/// that "pretty-prints" the output.
pub fn translate_blob_to_pretty_text(pretty: &mut JsonPretty<'_, '_>, mut i: u32, out: &mut JsonString) -> u32 {
    let (n, sz) = pretty.p_parse.payload_size(i);
    if n == 0 {
        out.e_err |= JSTRING_MALFORMED;
        return pretty.p_parse.n_blob + 1;
    }
    match pretty.p_parse.at(i) & 0x0f {
        JSONB_ARRAY => {
            let mut j = i + n;
            let i_end = j + sz;
            out.append_char(b'[');
            if j < i_end {
                out.append_char(b'\n');
                pretty.n_indent += 1;
                if pretty.n_indent >= JSON_MAX_DEPTH {
                    out.too_deep();
                }
                while out.e_err == 0 {
                    pretty.indent(out);
                    j = translate_blob_to_pretty_text(pretty, j, out);
                    if j >= i_end {
                        if j > i_end {
                            out.e_err |= JSTRING_MALFORMED;
                        }
                        break;
                    }
                    out.append_raw_nz(b",\n");
                }
                out.append_char(b'\n');
                pretty.n_indent -= 1;
                pretty.indent(out);
            }
            out.append_char(b']');
            i = i_end;
        }
        JSONB_OBJECT => {
            let mut j = i + n;
            let i_end = j + sz;
            out.append_char(b'{');
            if j < i_end {
                out.append_char(b'\n');
                pretty.n_indent += 1;
                if pretty.n_indent >= JSON_MAX_DEPTH {
                    out.too_deep();
                }
                while out.e_err == 0 {
                    pretty.indent(out);
                    j = translate_blob_to_text(pretty.p_parse, j, out);
                    if j > i_end {
                        out.e_err |= JSTRING_MALFORMED;
                        break;
                    }
                    out.append_raw_nz(b": ");
                    j = translate_blob_to_pretty_text(pretty, j, out);
                    if j >= i_end {
                        break;
                    }
                    out.append_raw_nz(b",\n");
                }
                out.append_char(b'\n');
                pretty.n_indent -= 1;
                pretty.indent(out);
            }
            out.append_char(b'}');
            i = i_end;
        }
        _ => {
            i = translate_blob_to_text(pretty.p_parse, i, out);
        }
    }
    i
}

// ---------------------------------------------------------------------------------------------
// Path lookup and edit (json.c:3181)
// ---------------------------------------------------------------------------------------------

/// A path position: the C `const char *zPath` is the byte slice `buf` (which ends at the
/// first NUL) and an index into it, so that `zPath[-1]` can be read.
#[derive(Clone, Copy)]
pub struct PathPtr<'z> {
    buf: &'z [u8],
    pos: usize,
}

impl<'z> PathPtr<'z> {
    /// The path text, cut at the first NUL like a C string.
    pub fn new(buf: &'z [u8]) -> Self {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        PathPtr { buf: &buf[..end], pos: 0 }
    }
    /// `zPath + pos` for a path that is not NUL terminated by itself.
    pub fn new_at(buf: &'z [u8], pos: usize) -> Self {
        let mut p = PathPtr::new(buf);
        p.pos = pos;
        p
    }
    #[inline]
    fn at(&self, k: usize) -> u8 {
        zget(self.buf, self.pos + k)
    }
    #[inline]
    fn prev(&self) -> u8 {
        if self.pos == 0 { 0 } else { self.buf[self.pos - 1] }
    }
    #[inline]
    fn adv(&self, k: usize) -> Self {
        PathPtr { buf: self.buf, pos: self.pos + k }
    }
    fn tail(&self) -> &'z [u8] {
        self.buf.get(self.pos..).unwrap_or(&[])
    }
}

/// `jsonCreateEditSubstructure()` (`json.c:3201`): populate `p_ins` with binary data that is to
/// be inserted into `p_parse`. Returns the lookup error code, if any.
fn create_edit_substructure(p_parse: &mut JsonParse<'_>, p_ins: &mut JsonParse<'static>, z_tail: PathPtr<'_>) -> u32 {
    static EMPTY_ARRAY: [u8; 1] = [JSONB_ARRAY];
    static EMPTY_OBJECT: [u8; 1] = [JSONB_OBJECT];
    *p_ins = JsonParse::new();
    if z_tail.at(0) == 0 {
        // No substructure. Just insert what is given in pParse.
        let ins = p_parse.a_ins.clone().unwrap_or_default();
        p_ins.n_blob = p_parse.n_ins;
        p_ins.a_blob = Bytes::Shared(ins);
        0
    } else {
        // Construct the binary substructure
        p_ins.n_blob = 1;
        p_ins.a_blob = Bytes::Borrowed(if z_tail.at(0) == b'.' { &EMPTY_OBJECT } else { &EMPTY_ARRAY });
        p_ins.e_edit = p_parse.e_edit;
        p_ins.n_ins = p_parse.n_ins;
        p_ins.a_ins = p_parse.a_ins.clone();
        p_ins.i_depth = p_parse.i_depth.wrapping_add(1);
        if u32::from(p_ins.i_depth) >= JSON_MAX_DEPTH {
            return JSON_LOOKUP_TOODEEP;
        }
        let rc = lookup_step(p_ins, 0, z_tail, 0);
        p_parse.i_depth = p_parse.i_depth.wrapping_sub(1);
        p_parse.oom |= p_ins.oom;
        rc
    }
}

/// `jsonLookupStep()` (`json.c:3257`): search along `z_path` to find the JSON element
/// specified. Returns an index into `aBlob[]` for the start of that element's value.
///
/// If the value found by this routine is the value half of a label/value pair within an
/// object, `i_label` of the parse is set to the start of the corresponding label before
/// returning.
///
/// This routine will also modify the blob if `e_edit` is one of JEDIT_*.
pub fn lookup_step(p_parse: &mut JsonParse<'_>, i_root: u32, z_path: PathPtr<'_>, i_label: u32) -> u32 {
    let mut i_root = i_root;
    if z_path.at(0) == 0 {
        if p_parse.e_edit != 0 && p_parse.blob_make_editable(p_parse.n_ins) {
            let (n, mut sz) = p_parse.payload_size(i_root);
            sz += n;
            let ins = p_parse.a_ins.clone();
            let n_ins = p_parse.n_ins;
            if p_parse.e_edit == JEDIT_DEL {
                if i_label > 0 {
                    sz += i_root - i_label;
                    i_root = i_label;
                }
                p_parse.blob_edit(i_root, sz, None, 0);
            } else if p_parse.e_edit == JEDIT_INS {
                // Already exists, so json_insert() is a no-op
            } else if p_parse.e_edit == JEDIT_AINS {
                // json_array_insert()
                if z_path.prev() != b']' || i_label != 0 {
                    return JSON_LOOKUP_NOTARRAY;
                } else {
                    p_parse.blob_edit(i_root, 0, ins.as_deref().map(|v| v.as_slice()), n_ins);
                }
            } else {
                // json_set() or json_replace()
                p_parse.blob_edit(i_root, sz, ins.as_deref().map(|v| v.as_slice()), n_ins);
            }
        }
        p_parse.i_label = i_label;
        return i_root;
    }
    if z_path.at(0) == b'.' {
        let mut raw_key = true;
        let x = p_parse.at(i_root);
        let z_path = z_path.adv(1);
        let z_key: usize; // offset of the key in the path buffer
        let n_key: u32;
        let i: usize;
        if z_path.at(0) == b'"' {
            z_key = z_path.pos + 1;
            let mut ii = 1usize;
            while z_path.at(ii) != 0 && z_path.at(ii) != b'"' {
                if z_path.at(ii) == b'\\' && z_path.at(ii + 1) != 0 {
                    ii += 1;
                }
                ii += 1;
            }
            n_key = (ii - 1) as u32;
            if z_path.at(ii) != 0 {
                ii += 1;
            } else {
                return JSON_LOOKUP_PATHERROR;
            }
            i = ii;
            raw_key = !z_path.buf[z_key..z_key + n_key as usize].contains(&b'\\');
        } else {
            z_key = z_path.pos;
            let mut ii = 0usize;
            while z_path.at(ii) != 0 && z_path.at(ii) != b'.' && z_path.at(ii) != b'[' {
                ii += 1;
            }
            n_key = ii as u32;
            i = ii;
            if n_key == 0 {
                return JSON_LOOKUP_PATHERROR;
            }
        }
        let key = &z_path.buf[z_key..z_key + n_key as usize];
        if (x & 0x0f) != JSONB_OBJECT {
            return JSON_LOOKUP_NOTFOUND;
        }
        let (n, sz) = p_parse.payload_size(i_root);
        let mut j = i_root + n; // j is the index of a label
        let i_end = j + sz;
        while j < i_end {
            let x = p_parse.at(j) & 0x0f;
            if !(JSONB_TEXT..=JSONB_TEXTRAW).contains(&x) {
                return JSON_LOOKUP_ERROR;
            }
            let (n, sz) = p_parse.payload_size(j);
            if n == 0 {
                return JSON_LOOKUP_ERROR;
            }
            let k = j + n; // k is the index of the label text
            if k + sz >= i_end {
                return JSON_LOOKUP_ERROR;
            }
            let raw_label = x == JSONB_TEXT || x == JSONB_TEXTRAW;
            if json_label_compare(key, raw_key, p_parse.slice(k, sz), raw_label) {
                let v = k + sz; // v is the index of the value
                if (p_parse.at(v) & 0x0f) > JSONB_OBJECT {
                    return JSON_LOOKUP_ERROR;
                }
                let (n, sz) = p_parse.payload_size(v);
                if n == 0 || v + n + sz > i_end {
                    return JSON_LOOKUP_ERROR;
                }
                debug_assert!(j > 0);
                p_parse.i_depth = p_parse.i_depth.wrapping_add(1);
                if u32::from(p_parse.i_depth) >= JSON_MAX_DEPTH {
                    return JSON_LOOKUP_TOODEEP;
                }
                let rc = lookup_step(p_parse, v, z_path.adv(i), j);
                p_parse.i_depth = p_parse.i_depth.wrapping_sub(1);
                if p_parse.delta != 0 {
                    p_parse.after_edit_size_adjust(i_root);
                }
                return rc;
            }
            j = k + sz;
            if (p_parse.at(j) & 0x0f) > JSONB_OBJECT {
                return JSON_LOOKUP_ERROR;
            }
            let (n, sz) = p_parse.payload_size(j);
            if n == 0 {
                return JSON_LOOKUP_ERROR;
            }
            j += n + sz;
        }
        if j > i_end {
            return JSON_LOOKUP_ERROR;
        }
        if p_parse.e_edit >= JEDIT_INS {
            // sqlite3_strglob("*]", &zPath[i]): the rest of the path ends with ']'
            if p_parse.e_edit == JEDIT_AINS && z_path.adv(i).tail().last() != Some(&b']') {
                return JSON_LOOKUP_NOTARRAY;
            }
            let mut ix = JsonParse::new();
            ix.blob_append_node(if raw_key { JSONB_TEXTRAW } else { JSONB_TEXT5 }, u64::from(n_key), None);
            p_parse.oom |= ix.oom;
            let mut v = JsonParse::new();
            let rc = create_edit_substructure(p_parse, &mut v, z_path.adv(i));
            if !json_lookup_iserror(rc) && p_parse.blob_make_editable(ix.n_blob + n_key + v.n_blob) {
                debug_assert!(!p_parse.oom);
                let n_ins = ix.n_blob + n_key + v.n_blob;
                p_parse.blob_edit(j, 0, None, n_ins);
                if !p_parse.oom {
                    let mut k = j;
                    {
                        let dst = p_parse.owned_mut();
                        dst[k as usize..(k + ix.n_blob) as usize].copy_from_slice(ix.blob());
                        k += ix.n_blob;
                        dst[k as usize..(k + n_key) as usize].copy_from_slice(key);
                        k += n_key;
                        dst[k as usize..(k + v.n_blob) as usize].copy_from_slice(v.blob());
                    }
                    if p_parse.delta != 0 {
                        p_parse.after_edit_size_adjust(i_root);
                    }
                }
            }
            v.reset();
            ix.reset();
            return rc;
        }
    } else if z_path.at(0) == b'[' {
        let mut kk: u64 = 0;
        let x = p_parse.at(i_root) & 0x0f;
        if x != JSONB_ARRAY {
            return JSON_LOOKUP_NOTFOUND;
        }
        let (n, sz) = p_parse.payload_size(i_root);
        let mut i = 1usize;
        while is_digit(z_path.at(i)) {
            if kk < 0xffff_ffff {
                kk = kk * 10 + u64::from(z_path.at(i) - b'0');
            }
            // Allow kk to be bigger than any JSON array so that we get NOTFOUND instead of
            // PATHERROR, without overflowing kk.
            i += 1;
        }
        if i < 2 || z_path.at(i) != b']' {
            if z_path.at(1) == b'#' {
                kk = u64::from(p_parse.array_count(i_root));
                i = 2;
                if z_path.at(2) == b'-' && is_digit(z_path.at(3)) {
                    let mut nn: u64 = 0;
                    i = 3;
                    loop {
                        if nn < 0xffff_ffff {
                            nn = nn * 10 + u64::from(z_path.at(i) - b'0');
                        }
                        i += 1;
                        if !is_digit(z_path.at(i)) {
                            break;
                        }
                    }
                    if nn > kk {
                        return JSON_LOOKUP_NOTFOUND;
                    }
                    kk -= nn;
                }
                if z_path.at(i) != b']' {
                    return JSON_LOOKUP_PATHERROR;
                }
            } else {
                return JSON_LOOKUP_PATHERROR;
            }
        }
        let i_elem = kk;
        let mut j = i_root + n;
        let i_end = j + sz;
        while j < i_end {
            if kk == 0 {
                p_parse.i_depth = p_parse.i_depth.wrapping_add(1);
                if u32::from(p_parse.i_depth) >= JSON_MAX_DEPTH {
                    return JSON_LOOKUP_TOODEEP;
                }
                p_parse.i_array_idx = i_elem as u32;
                let rc = lookup_step(p_parse, j, z_path.adv(i + 1), 0);
                p_parse.i_depth = p_parse.i_depth.wrapping_sub(1);
                if p_parse.delta != 0 {
                    p_parse.after_edit_size_adjust(i_root);
                }
                return rc;
            }
            kk -= 1;
            let (n, sz) = p_parse.payload_size(j);
            if n == 0 {
                return JSON_LOOKUP_ERROR;
            }
            j += n + sz;
        }
        if j > i_end {
            return JSON_LOOKUP_ERROR;
        }
        if kk > 0 {
            return JSON_LOOKUP_NOTFOUND;
        }
        if p_parse.e_edit >= JEDIT_INS {
            let mut v = JsonParse::new();
            let rc = create_edit_substructure(p_parse, &mut v, z_path.adv(i + 1));
            if !json_lookup_iserror(rc) && p_parse.blob_make_editable(v.n_blob) {
                debug_assert!(!p_parse.oom);
                let vb = v.blob().to_vec();
                p_parse.blob_edit(j, 0, Some(&vb), v.n_blob);
            }
            v.reset();
            if p_parse.delta != 0 {
                p_parse.after_edit_size_adjust(i_root);
            }
            return rc;
        }
    } else {
        return JSON_LOOKUP_PATHERROR;
    }
    JSON_LOOKUP_NOTFOUND
}

/// `jsonMergePatch()` (`json.c:4486`): RFC-7396 MergePatch for two JSONB blobs. The target is
/// updated in place. The patch is read-only.
pub fn merge_patch(
    p_target: &mut JsonParse<'_>,
    i_target: u32,
    p_patch: &JsonParse<'_>,
    i_patch: u32,
    i_depth: u32,
) -> i32 {
    let x = p_patch.at(i_patch) & 0x0f;
    if x != JSONB_OBJECT {
        // Algorithm line 02
        let (n, sz) = p_patch.payload_size(i_patch);
        // json.c:4653 (trunk a1b1732)
        if n == 0 {
            return JSON_MERGE_BADPATCH;
        }
        let sz_patch = n + sz;
        let (n, sz) = p_target.payload_size(i_target);
        // json.c:4657 (trunk a1b1732)
        if n == 0 {
            return JSON_MERGE_BADTARGET;
        }
        let sz_target = n + sz;
        let patch_bytes = p_patch.slice(i_patch, sz_patch).to_vec();
        p_target.blob_edit(i_target, sz_target, Some(&patch_bytes), sz_patch);
        return if p_target.oom { JSON_MERGE_OOM } else { JSON_MERGE_OK }; // Line 03
    }
    let x = p_target.at(i_target) & 0x0f;
    if x != JSONB_OBJECT {
        // Algorithm line 05
        let (n, sz) = p_target.payload_size(i_target);
        p_target.blob_edit(i_target + n, sz, None, 0);
        let x = p_target.at(i_target);
        p_target.owned_mut()[i_target as usize] = (x & 0xf0) | JSONB_OBJECT;
    }
    let (n, sz) = p_patch.payload_size(i_patch);
    if n == 0 {
        return JSON_MERGE_BADPATCH;
    }
    let mut i_p_cursor = i_patch + n;
    let i_p_end = i_p_cursor + sz;
    let (n, sz) = p_target.payload_size(i_target);
    if n == 0 {
        return JSON_MERGE_BADTARGET;
    }
    let i_t_start = i_target + n;
    let i_t_end_be = i_t_start + sz;

    while i_p_cursor < i_p_end {
        // Algorithm line 07
        let i_p_label = i_p_cursor;
        let e_p_label = p_patch.at(i_p_cursor) & 0x0f;
        if !(JSONB_TEXT..=JSONB_TEXTRAW).contains(&e_p_label) {
            return JSON_MERGE_BADPATCH;
        }
        let (n_p_label, sz_p_label) = p_patch.payload_size(i_p_cursor);
        if n_p_label == 0 {
            return JSON_MERGE_BADPATCH;
        }
        let i_p_value = i_p_cursor + n_p_label + sz_p_label;
        if i_p_value >= i_p_end {
            return JSON_MERGE_BADPATCH;
        }
        let (n_p_value, sz_p_value) = p_patch.payload_size(i_p_value);
        if n_p_value == 0 {
            return JSON_MERGE_BADPATCH;
        }
        i_p_cursor = i_p_value + n_p_value + sz_p_value;
        if i_p_cursor > i_p_end {
            return JSON_MERGE_BADPATCH;
        }

        let mut i_t_cursor = i_t_start;
        let i_t_end = (i64::from(i_t_end_be) + i64::from(p_target.delta)) as u32;
        let mut i_t_label = 0u32;
        let mut n_t_label = 0u32;
        let mut sz_t_label = 0u32;
        let mut i_t_value = 0u32;
        let mut n_t_value = 0u32;
        let mut sz_t_value = 0u32;
        while i_t_cursor < i_t_end {
            i_t_label = i_t_cursor;
            let e_t_label = p_target.at(i_t_cursor) & 0x0f;
            if !(JSONB_TEXT..=JSONB_TEXTRAW).contains(&e_t_label) {
                return JSON_MERGE_BADTARGET;
            }
            (n_t_label, sz_t_label) = p_target.payload_size(i_t_cursor);
            if n_t_label == 0 {
                return JSON_MERGE_BADTARGET;
            }
            i_t_value = i_t_label + n_t_label + sz_t_label;
            if i_t_value >= i_t_end {
                return JSON_MERGE_BADTARGET;
            }
            (n_t_value, sz_t_value) = p_target.payload_size(i_t_value);
            if n_t_value == 0 {
                return JSON_MERGE_BADTARGET;
            }
            if i_t_value + n_t_value + sz_t_value > i_t_end {
                return JSON_MERGE_BADTARGET;
            }
            let is_equal = json_label_compare(
                p_patch.slice(i_p_label + n_p_label, sz_p_label),
                e_p_label == JSONB_TEXT || e_p_label == JSONB_TEXTRAW,
                p_target.slice(i_t_label + n_t_label, sz_t_label),
                e_t_label == JSONB_TEXT || e_t_label == JSONB_TEXTRAW,
            );
            if is_equal {
                break;
            }
            i_t_cursor = i_t_value + n_t_value + sz_t_value;
        }
        let x = p_patch.at(i_p_value) & 0x0f;
        if i_t_cursor < i_t_end {
            // A match was found. Algorithm line 08
            if x == 0 {
                // Patch value is NULL. Algorithm line 09
                p_target.blob_edit(i_t_label, n_t_label + sz_t_label + n_t_value + sz_t_value, None, 0);
                // No OOM on a delete-only edit
                if p_target.oom {
                    return JSON_MERGE_OOM;
                }
            } else {
                // Algorithm line 12
                let saved_delta = p_target.delta;
                p_target.delta = 0;
                if i_depth >= JSON_MAX_DEPTH {
                    return JSON_MERGE_TOODEEP;
                }
                let rc = merge_patch(p_target, i_t_value, p_patch, i_p_value, i_depth + 1);
                if rc != 0 {
                    return rc;
                }
                p_target.delta += saved_delta;
            }
        } else if x > 0 {
            // Algorithm line 13: no match and patch value is not NULL
            let sz_new = sz_p_label + n_p_label;
            if (p_patch.at(i_p_value) & 0x0f) != JSONB_OBJECT {
                // Line 14
                p_target.blob_edit(i_t_end, 0, None, sz_p_value + n_p_value + sz_new);
                if p_target.oom {
                    return JSON_MERGE_OOM;
                }
                let lab = p_patch.slice(i_p_label, sz_new).to_vec();
                let val = p_patch.slice(i_p_value, sz_p_value + n_p_value).to_vec();
                let t = p_target.owned_mut();
                t[i_t_end as usize..(i_t_end + sz_new) as usize].copy_from_slice(&lab);
                t[(i_t_end + sz_new) as usize..(i_t_end + sz_new + sz_p_value + n_p_value) as usize]
                    .copy_from_slice(&val);
            } else {
                p_target.blob_edit(i_t_end, 0, None, sz_new + 1);
                if p_target.oom {
                    return JSON_MERGE_OOM;
                }
                let lab = p_patch.slice(i_p_label, sz_new).to_vec();
                {
                    let t = p_target.owned_mut();
                    t[i_t_end as usize..(i_t_end + sz_new) as usize].copy_from_slice(&lab);
                    t[(i_t_end + sz_new) as usize] = 0x00;
                }
                let saved_delta = p_target.delta;
                p_target.delta = 0;
                if i_depth >= JSON_MAX_DEPTH {
                    return JSON_MERGE_TOODEEP;
                }
                let rc = merge_patch(p_target, i_t_end + sz_new, p_patch, i_p_value, i_depth + 1);
                if rc != 0 {
                    return rc;
                }
                p_target.delta += saved_delta;
            }
        }
    }
    if p_target.delta != 0 {
        p_target.after_edit_size_adjust(i_target);
    }
    if p_target.oom { JSON_MERGE_OOM } else { JSON_MERGE_OK }
}

// ---------------------------------------------------------------------------------------------
// The parse cache (json.c:303, 509, 559)
// ---------------------------------------------------------------------------------------------

/// `JsonCache` (`json.c:308`): a cache mapping JSON text into JSONB blobs. Each entry is a
/// read-only parse that owns (shares) its blob and its text.
#[derive(Debug, Default)]
pub struct JsonCache {
    a: Vec<JsonParse<'static>>,
}

impl JsonCache {
    /// True when no parse is cached.
    pub fn is_empty(&self) -> bool {
        self.a.is_empty()
    }

    /// `jsonCacheInsert()`: insert a new entry into the cache. If the cache is full, expel the
    /// least recently used entry. Cache entries are stored in age order, oldest first.
    pub fn insert(&mut self, mut p_parse: JsonParse<'static>) {
        debug_assert!(p_parse.z_json.is_some());
        debug_assert!(p_parse.delta == 0);
        if self.a.len() >= JSON_CACHE_SIZE {
            self.a.remove(0);
        }
        p_parse.e_edit = 0;
        p_parse.b_read_only = true;
        self.a.push(p_parse);
    }

    /// `jsonCacheSearch()` (`json.c:515-545`, trunk `e1ad308`): search for a cached
    /// translation of the json text supplied by `arg`. A function returning JSONB
    /// (`is_blob == true`) skips entries with `b_edited == true`, because edited JSONB
    /// may differ from a fresh parse of the same text.
    pub fn search(&mut self, arg: &RuntimeValue, is_blob: bool) -> Option<JsonParse<'static>> {
        let Value::Text(_) = &arg.value else { return None };
        let z = value_text(arg)?;
        let i = self.a.iter().position(|e| !(e.b_edited && is_blob) && e.zjson() == &*z)?;
        let last = self.a.len() - 1;
        if i < last {
            let tmp = self.a.remove(i);
            self.a.push(tmp);
        }
        debug_assert!(self.a[last].delta == 0);
        Some(self.a[last].clone())
    }
}

/// The parse cache as the statement's auxdata (`sqlite3_set_auxdata(ctx, JSON_CACHE_ID, ..)`)
/// keeps it.
pub type JsonCacheHandle = Arc<std::sync::Mutex<JsonCache>>;

thread_local! {
    /// The cache of the JSON function call in progress (`sqlite3_get_auxdata(ctx,
    /// JSON_CACHE_ID)`): the built-in function entry points take no auxdata argument.
    static CURRENT_CACHE: std::cell::RefCell<Option<JsonCacheHandle>> = const { std::cell::RefCell::new(None) };
}

/// Makes `cache` the cache of the JSON calls made while the guard lives.
pub struct JsonCacheScope {
    prev: Option<JsonCacheHandle>,
}

impl JsonCacheScope {
    pub fn enter(cache: JsonCacheHandle) -> Self {
        let prev = CURRENT_CACHE.with(|c| c.borrow_mut().replace(cache));
        JsonCacheScope { prev }
    }
}

impl Drop for JsonCacheScope {
    fn drop(&mut self) {
        let prev = self.prev.take();
        CURRENT_CACHE.with(|c| *c.borrow_mut() = prev);
    }
}

/// The cache of the JSON call in progress, if a statement installed one.
pub(crate) fn current_cache() -> Option<JsonCacheHandle> {
    CURRENT_CACHE.with(|c| c.borrow().clone())
}

#[cfg(feature = "x-json-strict-keys")]
thread_local! {
    static STRICT_JSON_KEYS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// RAII scope controlling opt-in duplicate JSON object key rejection (`x-json-strict-keys`).
#[cfg(feature = "x-json-strict-keys")]
pub struct JsonStrictKeysScope {
    prev: bool,
}

#[cfg(feature = "x-json-strict-keys")]
impl JsonStrictKeysScope {
    pub fn enter(strict: bool) -> Self {
        let prev = STRICT_JSON_KEYS.with(|c| c.replace(strict));
        JsonStrictKeysScope { prev }
    }
}

#[cfg(feature = "x-json-strict-keys")]
impl Drop for JsonStrictKeysScope {
    fn drop(&mut self) {
        STRICT_JSON_KEYS.with(|c| c.set(self.prev));
    }
}

#[cfg(feature = "x-json-strict-keys")]
pub(crate) fn strict_keys_active() -> bool {
    STRICT_JSON_KEYS.with(std::cell::Cell::get)
}

/// Decode a JSONB text node at offset `i` into its unescaped UTF-8 key bytes.
#[cfg(feature = "x-json-strict-keys")]
pub(crate) fn decode_jsonb_key(p: &JsonParse<'_>, i: u32) -> Option<Vec<u8>> {
    let (n, sz) = p.payload_size(i);
    if n == 0 {
        return None;
    }
    match p.at(i) & 0x0f {
        JSONB_TEXT | JSONB_TEXTRAW => Some(p.slice(i + n, sz).to_vec()),
        JSONB_TEXT5 | JSONB_TEXTJ => {
            let z = p.slice(i + n, sz);
            let mut z_out: Vec<u8> = Vec::with_capacity(sz as usize);
            let mut i_in = 0u32;
            while i_in < sz {
                let c = z[i_in as usize];
                if c == b'\\' {
                    let (v, sz_escape) = unescape_one_char(&z[i_in as usize..], sz - i_in);
                    let z1 = zget(z, i_in as usize + 1);
                    if v == 0 && i_in + sz_escape == sz && (z1 == b'\n' || z1 == b'\r' || z1 == 0xe2) {
                        // JSON5 trailing line continuation contributes nothing
                    } else if v <= 0x7f {
                        z_out.push(v as u8);
                    } else if v <= 0x7ff {
                        z_out.push((0xc0 | (v >> 6)) as u8);
                        z_out.push((0x80 | (v & 0x3f)) as u8);
                    } else if v < 0x10000 {
                        z_out.push((0xe0 | (v >> 12)) as u8);
                        z_out.push((0x80 | ((v >> 6) & 0x3f)) as u8);
                        z_out.push((0x80 | (v & 0x3f)) as u8);
                    } else if v != JSON_INVALID_CHAR {
                        z_out.push((0xf0 | (v >> 18)) as u8);
                        z_out.push((0x80 | ((v >> 12) & 0x3f)) as u8);
                        z_out.push((0x80 | ((v >> 6) & 0x3f)) as u8);
                        z_out.push((0x80 | (v & 0x3f)) as u8);
                    }
                    i_in += sz_escape.saturating_sub(1);
                } else {
                    z_out.push(c);
                }
                i_in += 1;
            }
            Some(z_out)
        }
        _ => None,
    }
}

/// Returns `true` if any JSON object inside the JSONB tree rooted at `i` contains duplicate keys.
#[cfg(feature = "x-json-strict-keys")]
pub(crate) fn jsonb_has_duplicate_object_keys(p: &JsonParse<'_>) -> bool {
    fn walk(p: &JsonParse<'_>, i: u32, depth: u32) -> bool {
        if depth > JSON_MAX_DEPTH {
            return false;
        }
        let (n, sz) = p.payload_size(i);
        if n == 0 {
            return false;
        }
        match p.at(i) & 0x0f {
            JSONB_ARRAY => {
                let mut j = i + n;
                let i_end = j + sz;
                while j < i_end {
                    let (cn, csz) = p.payload_size(j);
                    if cn == 0 {
                        return false;
                    }
                    if walk(p, j, depth + 1) {
                        return true;
                    }
                    j += cn + csz;
                }
                false
            }
            JSONB_OBJECT => {
                let mut seen: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
                let mut j = i + n;
                let i_end = j + sz;
                while j < i_end {
                    let (kn, ksz) = p.payload_size(j);
                    if kn == 0 {
                        return false;
                    }
                    if let Some(key) = decode_jsonb_key(p, j)
                        && !seen.insert(key)
                    {
                        return true;
                    }
                    j += kn + ksz;
                    if j >= i_end {
                        break;
                    }
                    let (vn, vsz) = p.payload_size(j);
                    if vn == 0 {
                        return false;
                    }
                    if walk(p, j, depth + 1) {
                        return true;
                    }
                    j += vn + vsz;
                }
                false
            }
            _ => false,
        }
    }
    walk(p, 0, 0)
}

/// Translate JSONB at offset `i` into canonical minified JSON text, deduplicating object keys
/// recursively using last-value-wins semantics (preserving first-seen key position).
#[cfg(feature = "x-json-strict-keys")]
pub(crate) fn translate_blob_to_text_dedup(p: &mut JsonParse<'_>, i: u32, out: &mut JsonString) -> u32 {
    let (n, sz) = p.payload_size(i);
    if n == 0 {
        out.e_err |= JSTRING_MALFORMED;
        return p.n_blob + 1;
    }
    match p.at(i) & 0x0f {
        JSONB_ARRAY => {
            out.append_char(b'[');
            let mut j = i + n;
            let i_end = j + sz;
            p.i_depth = p.i_depth.wrapping_add(1);
            if u32::from(p.i_depth) > JSON_MAX_DEPTH {
                out.too_deep();
            }
            let mut first = true;
            while j < i_end && out.e_err == 0 {
                if !first {
                    out.append_char(b',');
                }
                first = false;
                j = translate_blob_to_text_dedup(p, j, out);
            }
            p.i_depth = p.i_depth.wrapping_sub(1);
            if j > i_end {
                out.e_err |= JSTRING_MALFORMED;
            }
            out.append_char(b']');
            i + n + sz
        }
        JSONB_OBJECT => {
            out.append_char(b'{');
            let mut j = i + n;
            let i_end = j + sz;
            p.i_depth = p.i_depth.wrapping_add(1);
            if u32::from(p.i_depth) > JSON_MAX_DEPTH {
                out.too_deep();
            }
            let mut entries: Vec<(u32, u32)> = Vec::new();
            let mut index_by_key: std::collections::HashMap<Vec<u8>, usize> =
                std::collections::HashMap::new();
            while j < i_end && out.e_err == 0 {
                let k_off = j;
                let (kn, ksz) = p.payload_size(k_off);
                if kn == 0 {
                    out.e_err |= JSTRING_MALFORMED;
                    break;
                }
                let Some(key_bytes) = decode_jsonb_key(p, k_off) else {
                    out.e_err |= JSTRING_MALFORMED;
                    break;
                };
                let v_off = k_off + kn + ksz;
                if v_off >= i_end {
                    out.e_err |= JSTRING_MALFORMED;
                    break;
                }
                let (vn, vsz) = p.payload_size(v_off);
                if vn == 0 {
                    out.e_err |= JSTRING_MALFORMED;
                    break;
                }
                if let Some(&slot) = index_by_key.get(&key_bytes) {
                    entries[slot] = (k_off, v_off);
                } else {
                    let slot = entries.len();
                    index_by_key.insert(key_bytes, slot);
                    entries.push((k_off, v_off));
                }
                j = v_off + vn + vsz;
            }
            if j > i_end {
                out.e_err |= JSTRING_MALFORMED;
            }
            for (idx, (k_off, v_off)) in entries.into_iter().enumerate() {
                if out.e_err != 0 {
                    break;
                }
                if idx > 0 {
                    out.append_char(b',');
                }
                let _ = translate_blob_to_text(p, k_off, out);
                out.append_char(b':');
                let _ = translate_blob_to_text_dedup(p, v_off, out);
            }
            p.i_depth = p.i_depth.wrapping_sub(1);
            out.append_char(b'}');
            i + n + sz
        }
        _ => translate_blob_to_text(p, i, out),
    }
}

/// What the SQL functions need of `sqlite3_context`: `sqlite3_user_data()` flags and the
/// auxdata slot of the parse cache.
pub struct JsonCtx<'c> {
    pub flags: i32,
    pub cache: Option<&'c mut JsonCache>,
}

impl<'c> JsonCtx<'c> {
    pub fn new(flags: i32, cache: Option<&'c mut JsonCache>) -> Self {
        JsonCtx { flags, cache }
    }

    /// `jsonReturnString()` (`json.c:951`): make the text in `p` the result of the SQL
    /// function. If `p_parse` is given, the string is loaded into its `zJson` and the parse is
    /// added to the cache.
    pub fn return_string(&mut self, p: &mut JsonString, p_parse: Option<&mut JsonParse<'_>>) -> Result<RuntimeValue> {
        p.terminate();
        if p.e_err == 0 {
            if self.flags & JSON_BLOB != 0 {
                return json_return_string_as_blob(p);
            }
            if !p.b_static {
                if let Some(pp) = p_parse {
                    if !pp.b_json_is_rcstr && pp.n_blob_alloc() > 0 && self.cache.is_some() {
                        let arc_text = Arc::new(p.buf.clone());
                        let arc_blob = pp.share_blob();
                        let entry = JsonParse {
                            a_blob: Bytes::Shared(arc_blob),
                            n_blob: pp.n_blob,
                            z_json: Some(Bytes::Shared(arc_text)),
                            n_json: p.buf.len() as u32,
                            b_json_is_rcstr: true,
                            has_nonstd: pp.has_nonstd,
                            b_read_only: true,
                            // json.c:932 (trunk e1ad308): mark edit-produced JSONB
                            b_edited: true,
                            ..JsonParse::new()
                        };
                        if let Some(c) = self.cache.as_deref_mut() {
                            c.insert(entry);
                        }
                    }
                }
            }
            Ok(RuntimeValue::from_utf8_text(std::mem::take(&mut p.buf)))
        } else {
            Err(p.result_error())
        }
    }
}

/// `jsonReturnStringAsBlob()` (`json.c:2162`): the input string is a well-formed JSON text
/// string. Convert this into the JSONB format.
pub fn json_return_string_as_blob(p_str: &JsonString) -> Result<RuntimeValue> {
    debug_assert!(p_str.e_err == 0);
    let mut px = JsonParse::new();
    px.n_json = p_str.buf.len() as u32;
    let z = p_str.buf.clone();
    let _ = px.translate_text_to_blob(&z, 0);
    if px.oom {
        return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
    }
    Ok(RuntimeValue::plain(Value::Blob(px.blob().to_vec())))
}

#[cfg(test)]
mod scan_tests {
    use super::{JSON_IS_OK, json_ok_or_squote_run_len, json_ok_run_len};

    #[test]
    fn json_simd_scanners_match_table() {
        // Test every byte value at every position within a 48-byte buffer (covers 16-byte chunks & tails).
        for stop_pos in [0usize, 1, 7, 15, 16, 17, 31, 32, 33, 47] {
            for bad_byte in 0u8..=255u8 {
                let mut buf = vec![b'a'; 48];
                buf[stop_pos] = bad_byte;
                let expected_ok = buf.iter().take_while(|&&b| JSON_IS_OK[b as usize]).count();
                let expected_sq = buf
                    .iter()
                    .take_while(|&&b| JSON_IS_OK[b as usize] || b == b'\'')
                    .count();
                assert_eq!(json_ok_run_len(&buf), expected_ok, "pos={stop_pos} byte={bad_byte}");
                assert_eq!(
                    json_ok_or_squote_run_len(&buf),
                    expected_sq,
                    "sq pos={stop_pos} byte={bad_byte}"
                );
            }
        }
        // Lengths 0..=40 with all-ok bytes.
        for len in 0..=40 {
            let buf = vec![b'z'; len];
            assert_eq!(json_ok_run_len(&buf), len);
            assert_eq!(json_ok_or_squote_run_len(&buf), len);
        }
    }
}
