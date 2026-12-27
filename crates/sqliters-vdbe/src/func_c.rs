//! Byte-exact ports of scalar SQL functions from C SQLite 3.54.1 `func.c`.
//!
//! The C functions work on `sqlite3_value_text()` / `sqlite3_value_bytes()` (UTF-8 bytes; a
//! BLOB is taken as text in the database encoding) and many of them scan the text as a C
//! string (stop at the first NUL). The ports below keep those rules; a result that C would
//! return as TEXT containing invalid UTF-8 is converted lossily, because a TEXT value of this
//! engine is a Rust `String`.
#![forbid(unsafe_code)]

use std::borrow::Cow;

use sqliters_types::{Collation, ErrorCode, Result, SqliteError, TextEncoding, Value};

use crate::functions::VmRuntimeContext;
use crate::vdbemem::{MEM_NULL, MEM_STR, MEM_ZERO, Mem};

/// `sqlite3_value_text()`: UTF-8 bytes of the value, `None` for NULL.
fn value_text<'a>(v: &'a Value, enc: TextEncoding) -> Option<Cow<'a, [u8]>> {
    match v {
        Value::Null => None,
        Value::Integer(i) => Some(Cow::Owned(i.to_string().into_bytes())),
        Value::Real(r) => Some(Cow::Owned(sqliters_types::real_to_text(*r).into_bytes())),
        Value::Text(s) => Some(Cow::Borrowed(s.as_bytes())),
        Value::RawText(b) => Some(Cow::Borrowed(b.as_slice())),
        Value::Blob(b) => {
            if enc == TextEncoding::Utf8 {
                Some(Cow::Borrowed(b.as_slice()))
            } else {
                // The blob is text in the database encoding (UTF-16), translated via utf.c.
                Some(Cow::Owned(crate::utf::translate_bytes(b, enc as u8, 1)))
            }
        }
    }
}

/// A C string view: the bytes before the first NUL.
fn cstr(z: &[u8]) -> &[u8] {
    match z.iter().position(|&c| c == 0) {
        Some(p) => &z[..p],
        None => z,
    }
}

fn text_value(bytes: Vec<u8>) -> Value {
    // (sqlite3_result_text keeps the bytes it is given, valid UTF-8 or not)
    match String::from_utf8(bytes) {
        Ok(s) => Value::Text(s),
        Err(e) => Value::RawText(e.into_bytes()),
    }
}

fn too_big() -> SqliteError {
    SqliteError::new(ErrorCode::TooBig, "string or blob too big")
}

/// `sqlite3Utf8Read`: the code point at the start of `z` and the bytes consumed.
fn utf8_read(z: &[u8]) -> (u32, usize) {
    const TRANS1: [u8; 64] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d,
        0x1e, 0x1f, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c,
        0x0d, 0x0e, 0x0f, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x00, 0x01, 0x02, 0x03,
        0x00, 0x01, 0x00, 0x00,
    ];
    let Some(&b0) = z.first() else {
        return (0, 0);
    };
    let mut c = u32::from(b0);
    let mut n = 1;
    if c >= 0xc0 {
        c = u32::from(TRANS1[(c - 0xc0) as usize]);
        while n < z.len() && z[n] & 0xc0 == 0x80 {
            c = (c << 6).wrapping_add(u32::from(0x3f & z[n]));
            n += 1;
        }
        // (trunk e034ece, Unicode Corrigendum #9: U+FFFE and U+FFFF pass through unchanged)
        if c < 0x80 || (c & 0xffff_f800) == 0xd800 {
            c = 0xfffd;
        }
    }
    (c, n)
}

/// `SQLITE_SKIP_UTF8`: length of the character starting at `z[i]`.
fn skip_utf8(z: &[u8], i: usize) -> usize {
    let mut j = i + 1;
    if z[i] >= 0xc0 {
        while j < z.len() && z[j] & 0xc0 == 0x80 {
            j += 1;
        }
    }
    j - i
}

fn append_utf8(out: &mut Vec<u8>, c: u32) {
    if c < 0x80 {
        out.push(c as u8);
    } else if c < 0x800 {
        out.push(0xc0 + ((c >> 6) & 0x1f) as u8);
        out.push(0x80 + (c & 0x3f) as u8);
    } else if c < 0x10000 {
        out.push(0xe0 + ((c >> 12) & 0x0f) as u8);
        out.push(0x80 + ((c >> 6) & 0x3f) as u8);
        out.push(0x80 + (c & 0x3f) as u8);
    } else {
        out.push(0xf0 + ((c >> 18) & 0x07) as u8);
        out.push(0x80 + ((c >> 12) & 0x3f) as u8);
        out.push(0x80 + ((c >> 6) & 0x3f) as u8);
        out.push(0x80 + (c & 0x3f) as u8);
    }
}

/// unistrFunc, with the AST String boundary retaining its existing lossy conversion.
fn unistr_bytes(zin: &[u8], preserve_non_scalars: bool) -> Result<Vec<u8>> {
    let n_in = zin.len();
    let at = |i: usize| -> u8 { if i < n_in { zin[i] } else { 0 } };
    let n_hex = |i: usize, n: usize| -> Option<u32> {
        let mut v = 0u32;
        for k in 0..n {
            let d = (at(i + k) as char).to_digit(16)?;
            v = (v << 4) + d;
        }
        Some(v)
    };
    let err = || SqliteError::new(ErrorCode::Error, "invalid Unicode escape");
    let mut out = Vec::with_capacity(n_in);
    let mut i = 0usize;
    while i < n_in {
        // strchr(): the search for a backslash ends at a NUL.
        let seg_end = zin[i..]
            .iter()
            .position(|&c| c == b'\\' || c == 0)
            .map(|p| i + p);
        let bs = match seg_end {
            Some(p) if zin[p] == b'\\' => p,
            _ => {
                out.extend_from_slice(&zin[i..]);
                break;
            }
        };
        out.extend_from_slice(&zin[i..bs]);
        i = bs;
        let c1 = at(i + 1);
        let (v, adv) = if c1 == b'\\' {
            out.push(b'\\');
            i += 2;
            continue;
        } else if c1.is_ascii_hexdigit() {
            (n_hex(i + 1, 4), 5)
        } else if c1 == b'+' {
            (n_hex(i + 2, 6), 8)
        } else if c1 == b'u' {
            (n_hex(i + 2, 4), 6)
        } else if c1 == b'U' {
            (n_hex(i + 2, 8), 10)
        } else {
            (None, 0)
        };
        let Some(v) = v else {
            return Err(err());
        };
        i += adv;
        // sqlite3AppendOneUtf8Character
        if !preserve_non_scalars && ((0xd800..0xe000).contains(&v) || v > 0x10_ffff) {
            append_utf8(&mut out, 0xfffd);
        } else {
            append_utf8(&mut out, v);
        }
    }
    Ok(out)
}

pub(crate) fn hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn value_text_register(arg: &crate::vdbemem::Mem) -> Option<Cow<'_, [u8]>> {
    use crate::vdbemem::{MEM_BLOB, MEM_NULL, MEM_STR, MEM_ZERO};

    if arg.flags & MEM_NULL != 0 {
        return None;
    }
    let text_or_blob = arg.flags & (MEM_STR | MEM_BLOB) != 0;
    if text_or_blob && arg.enc == TextEncoding::Utf8 as u8 && arg.flags & MEM_ZERO == 0 {
        return Some(Cow::Borrowed(&arg.z));
    }
    let mut input = arg.clone();
    if text_or_blob {
        // (a copy the port makes: C reads `n + nZero` of a zero blob without a buffer)
        input.expand_blob_unbudgeted();
        input.flags |= MEM_STR;
        input.change_encoding(TextEncoding::Utf8 as u8);
    } else {
        input.stringify(false);
    }
    Some(Cow::Owned(input.z))
}

// lengthFunc groups continuation bytes after any non-ASCII byte.
fn text_register_length(bytes: &[u8]) -> i64 {
    let bytes = cstr(bytes);
    let mut length = 0;
    let mut pos = 0;
    while let Some(&byte) = bytes.get(pos) {
        length += 1;
        pos += 1;
        if byte >= 0x80 {
            while bytes.get(pos).is_some_and(|next| next & 0xc0 == 0x80) {
                pos += 1;
            }
        }
    }
    length
}

/// charFunc applies the SQLite integer conversion before encoding each code point.
fn char_bytes(chars: impl ExactSizeIterator<Item = i64>, preserve_non_scalars: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(chars.len() * 4);
    for value in chars {
        let scalar = if (0..=0x10_ffff).contains(&value) { value as u32 } else { 0xfffd };
        let scalar = if !preserve_non_scalars && (0xd800..0xe000).contains(&scalar) { 0xfffd } else { scalar };
        append_utf8(&mut out, scalar);
    }
    out
}

/// The start and length rules from substrFunc, before making the result value. `has_count`:
/// argc==3 (without it `count` is LARGEST_INT64).
fn substr_range(bytes: &[u8], blob: bool, mut start: i64, mut count: i64, has_count: bool) -> std::ops::Range<usize> {
    let length = if blob {
        bytes.len() as i64
    } else if start < 0 {
        let mut length = 0;
        let mut offset = 0;
        while offset < bytes.len() {
            offset += skip_utf8(bytes, offset);
            length += 1;
        }
        length
    } else {
        0
    };
    if start < 0 {
        start += length;
        if start < 0 {
            // (trunk f0b267e) "if( p2<0 ){ p2 = 0; }else if( argc==3 ){ p2 += p1; }"
            if count < 0 {
                count = 0;
            } else if has_count {
                count += start;
            }
            start = 0;
        }
    } else if start > 0 {
        start -= 1;
    } else if count > 0 {
        count -= 1;
    }
    if count < 0 {
        count = if count < -start { start } else { -count };
        start -= count;
    }
    if blob {
        start = start.min(length);
        let end = start + count.min(length - start);
        return start as usize..end as usize;
    }
    let mut first = 0;
    while start > 0 && first < bytes.len() {
        first += skip_utf8_lead(bytes, first);
        start -= 1;
    }
    let mut last = first;
    while count > 0 && last < bytes.len() {
        last += skip_utf8_lead(bytes, last);
        count -= 1;
    }
    first..last
}

// replaceFunc allocates the input length and terminator first, then grows on matches.
fn replace_bytes(input: &[u8], pattern: &[u8], replacement: &[u8], limit: usize) -> Result<Vec<u8>> {
    if input.len() >= limit {
        return Err(too_big());
    }
    let growth = replacement.len().saturating_sub(pattern.len());
    let mut expected_len = input.len();
    let mut out = Vec::with_capacity(expected_len);
    let mut offset = 0;
    if pattern.len() <= input.len() {
        let last = input.len() - pattern.len();
        while offset <= last {
            if !input[offset..].starts_with(pattern) {
                out.push(input[offset]);
                offset += 1;
                continue;
            }
            expected_len = expected_len.saturating_add(growth);
            if expected_len > limit {
                return Err(too_big());
            }
            out.extend_from_slice(replacement);
            offset += pattern.len();
        }
    }
    out.extend_from_slice(&input[offset..]);
    Ok(out)
}

/// CONCAT and CONCAT_WS insert separators only between non-NULL values.
fn concat_text_bytes<'a>(
    mut values: impl Iterator<Item = Cow<'a, [u8]>>, separator: &[u8], limit: usize,
) -> Result<Vec<u8>> {
    let Some(first) = values.next() else { return Ok(Vec::new()); };
    if first.len() > limit {
        return Err(too_big());
    }
    let mut output = first.into_owned();
    for value in values {
        if output.len().saturating_add(separator.len()).saturating_add(value.len()) > limit {
            return Err(too_big());
        }
        output.extend_from_slice(separator);
        output.extend_from_slice(&value);
    }
    Ok(output)
}

fn is_trim(name: &str) -> bool {
    ["trim", "ltrim", "rtrim"].iter().any(|kind| name.eq_ignore_ascii_case(kind))
}

/// trimFunc splits the character set at SQLite UTF-8 boundaries.
fn trim_text_bytes<'a>(
    mut input: &'a [u8], set: Option<&[u8]>, name: &str, limit: usize,
) -> Result<&'a [u8]> {
    let default: &[&[u8]] = &[b" "];
    let mut chars = Vec::new();
    if let Some(set) = set {
        let set = cstr(set);
        let max_chars = limit / (size_of::<usize>() + size_of::<u32>());
        let mut offset = 0;
        while offset < set.len() {
            if chars.len() == max_chars {
                return Err(too_big());
            }
            let next = offset + skip_utf8(set, offset);
            chars.push(&set[offset..next]);
            offset = next;
        }
    }
    let chars = if set.is_some() { chars.as_slice() } else { default };
    if !name.eq_ignore_ascii_case("rtrim") {
        while let Some(prefix) = chars.iter().find(|bytes| input.starts_with(bytes)) {
            input = &input[prefix.len()..];
        }
    }
    if !name.eq_ignore_ascii_case("ltrim") {
        while let Some(suffix) = chars.iter().find(|bytes| input.ends_with(bytes)) {
            input = &input[..input.len() - suffix.len()];
        }
    }
    Ok(input)
}

fn ascii_case_bytes(mut input: Vec<u8>, lowercase: bool, limit: usize) -> Result<Vec<u8>> {
    // C's contextMalloc includes the terminating byte in the size check.
    if input.len() >= limit {
        return Err(too_big());
    }
    if lowercase {
        input.make_ascii_lowercase();
    } else {
        input.make_ascii_uppercase();
    }
    Ok(input)
}

/// Evaluate built-ins which observe or produce the raw bytes of a TEXT register.
pub(crate) fn eval_text_register(
    name: &str,
    args: &[crate::vdbemem::Mem],
    encoding: TextEncoding,
    limit_length: i32,
) -> Option<Result<crate::vdbemem::Mem>> {
    use crate::vdbemem::{MEM_BLOB, MEM_NULL, MEM_STR, MEM_ZERO, Mem};

    let mut out = Mem::null();
    if name.eq_ignore_ascii_case("char") {
        out.z = char_bytes(args.iter().map(Mem::int_value), true);
        out.flags = MEM_STR;
        out.change_encoding(encoding as u8);
        return Some(Ok(out));
    }
    if (name.eq_ignore_ascii_case("substr") || name.eq_ignore_ascii_case("substring"))
        && let [input, start, count @ ..] = args
        && count.len() <= 1 && input.value_type() == 3
    {
        let bound = count.first();
        if start.flags & MEM_NULL != 0 || bound.is_some_and(|arg| arg.flags & MEM_NULL != 0) {
            return Some(Ok(out));
        }
        let Some(bytes) = value_text_register(input) else { return Some(Ok(out)); };
        let bytes = cstr(&bytes);
        let range = substr_range(bytes, false, start.int_value(), bound.map_or(i64::MAX, Mem::int_value), bound.is_some());
        out.set_str(&bytes[range]);
        out.change_encoding(encoding as u8);
        return Some(Ok(out));
    }
    if name.eq_ignore_ascii_case("replace") && let [input, pattern, replacement] = args {
        let Some(input) = value_text_register(input) else { return Some(Ok(out)); };
        let Some(pattern) = value_text_register(pattern) else { return Some(Ok(out)); };
        out.z = if pattern.first().is_none_or(|first| *first == 0) {
            input.into_owned()
        } else {
            let Some(replacement) = value_text_register(replacement) else { return Some(Ok(out)); };
            match replace_bytes(&input, &pattern, &replacement, limit_length.max(0) as usize) {
                Ok(bytes) => bytes,
                Err(error) => return Some(Err(error)),
            }
        };
        out.flags = MEM_STR;
        out.change_encoding(encoding as u8);
        return Some(Ok(out));
    }
    // func.c:1735-1770, 1803-1809 (trunk a08e08a, ae13b2c): convert each non-NULL
    // argument and the concat_ws separator (including BLOBs under UTF-16) to UTF-8 text
    // before reading its byte length.
    let concat_ws = name.eq_ignore_ascii_case("concat_ws");
    if (concat_ws && args.len() >= 2) || (name.eq_ignore_ascii_case("concat") && !args.is_empty()) {
        fn to_utf8<'a>(arg: &'a Mem, encoding: TextEncoding) -> Option<Cow<'a, [u8]>> {
            if arg.flags & MEM_NULL != 0 {
                return None;
            }
            let is_blob_only = arg.flags & MEM_STR == 0 && arg.flags & MEM_BLOB != 0;
            if is_blob_only && encoding != TextEncoding::Utf8 {
                let mut input = arg.clone();
                input.expand_blob_unbudgeted();
                input.enc = encoding as u8;
                input.flags |= MEM_STR;
                input.change_encoding(TextEncoding::Utf8 as u8);
                return Some(Cow::Owned(input.z));
            }
            value_text_register(arg)
        }
        let (separator, values) = if concat_ws {
            let Some(separator) = to_utf8(&args[0], encoding) else { return Some(Ok(out)); };
            (separator, &args[1..])
        } else {
            (Cow::Borrowed(&[][..]), args)
        };
        match concat_text_bytes(
            values.iter().filter_map(|arg| to_utf8(arg, encoding)),
            &separator,
            limit_length.max(0) as usize,
        ) {
            Ok(bytes) => out.z = bytes,
            Err(error) => return Some(Err(error)),
        }
        out.flags = MEM_STR;
        out.change_encoding(encoding as u8);
        return Some(Ok(out));
    }
    if is_trim(name) && let [input, set @ ..] = args && set.len() <= 1
        && input.value_type() == 3
        && !set.iter().any(|arg| arg.value_type() == 4)
    {
        let Some(input) = value_text_register(input) else { return Some(Ok(out)); };
        let set = match set.first() {
            None => None,
            Some(set) => match value_text_register(set) {
                Some(bytes) => Some(bytes),
                None => return Some(Ok(out)),
            },
        };
        let span = match trim_text_bytes(&input, set.as_deref(), name, limit_length.max(0) as usize) {
            Ok(span) => span,
            Err(error) => return Some(Err(error)),
        };
        out.set_str(span);
        out.change_encoding(encoding as u8);
        return Some(Ok(out));
    }
    let [arg] = args else { return None; };
    if name.eq_ignore_ascii_case("unistr") {
        let Some(input) = value_text_register(arg) else { return Some(Ok(out)); };
        match unistr_bytes(&input, true) {
            Ok(bytes) => {
                out.z = bytes;
                out.flags = MEM_STR;
            }
            Err(error) => return Some(Err(error)),
        }
    } else if name.eq_ignore_ascii_case("hex") {
        let mut input = arg.clone();
        let count = if input.flags & MEM_NULL != 0 {
            0
        } else if input.flags & (MEM_BLOB | MEM_STR) != 0 {
            input.z.len() + if input.flags & MEM_ZERO != 0 { input.n_zero.max(0) as usize } else { 0 }
        } else {
            input.stringify(false);
            input.z.len()
        };
        if count.saturating_mul(2).saturating_add(1) > limit_length.max(0) as usize {
            return Some(Err(too_big()));
        }
        input.expand_blob();
        out.z = hex_bytes(&input.z[..count]).into_bytes();
        out.flags = MEM_STR;
    } else if arg.value_type() == 3 {
        if name.eq_ignore_ascii_case("lower") || name.eq_ignore_ascii_case("upper") {
            let Some(bytes) = value_text_register(arg) else { return Some(Ok(out)); };
            out.z = match ascii_case_bytes(
                bytes.into_owned(), name.eq_ignore_ascii_case("lower"), limit_length.max(0) as usize,
            ) {
                Ok(bytes) => bytes,
                Err(error) => return Some(Err(error)),
            };
            out.flags = MEM_STR;
        } else if name.eq_ignore_ascii_case("quote") || name.eq_ignore_ascii_case("unistr_quote") {
            let Some(bytes) = value_text_register(arg) else { return Some(Ok(out)); };
            // func.c:1176/1321: "%Q"/"%#Q" in a StrAccum limited to SQLITE_LIMIT_LENGTH
            let fmt: &[u8] = if name.eq_ignore_ascii_case("unistr_quote") { b"%#Q" } else { b"%Q" };
            out.z = match crate::printf::sqlite_printf_limited(
                fmt, &[Value::RawText(bytes.to_vec())], limit_length.max(0) as usize,
            ) {
                Ok(z) => z,
                Err(crate::printf::PrintfError::NoMem) => {
                    return Some(Err(SqliteError::new(ErrorCode::NoMem, "out of memory")));
                }
                Err(crate::printf::PrintfError::TooBig) => return Some(Err(too_big())),
            };
            out.flags = MEM_STR;
        } else if name.eq_ignore_ascii_case("octet_length") {
            let zeroes = if arg.flags & MEM_ZERO != 0 { arg.n_zero.max(0) } else { 0 };
            out.set_int64(i64::from(arg.n()) + i64::from(zeroes));
        } else if name.eq_ignore_ascii_case("length") || name.eq_ignore_ascii_case("unicode") {
            let Some(bytes) = value_text_register(arg) else { return Some(Ok(out)); };
            if name.eq_ignore_ascii_case("length") {
                out.set_int64(text_register_length(&bytes));
            } else if bytes.first().is_some_and(|byte| *byte != 0) {
                out.set_int64(i64::from(utf8_read(&bytes).0));
            }
        } else {
            return None;
        }
    } else {
        return None;
    }
    out.change_encoding(encoding as u8);
    Some(Ok(out))
}

/// `sqlite3_value_numeric_type()` followed by `sqlite3_value_double()`: `None` unless the
/// value is (or, for text, entirely converts to) a number.
fn numeric_double(v: &Value) -> Option<f64> {
    match v {
        Value::Integer(i) => Some(*i as f64),
        Value::Real(r) => Some(*r),
        Value::Text(s) => match sqliters_types::parse_numeric_text(s)? {
            Value::Integer(i) => Some(i as f64),
            Value::Real(r) => Some(r),
            _ => None,
        },
        Value::RawText(b) => match sqliters_types::parse_numeric_text(&String::from_utf8_lossy(b))? {
            Value::Integer(i) => Some(i as f64),
            Value::Real(r) => Some(r),
            _ => None,
        },
        Value::Null | Value::Blob(_) => None,
    }
}

/// `quoteFunc` (func.c:1315-1324) with `sqlite3QuoteValue` (func.c:1146-1199): the literal is built in one `StrAccum`
/// limited to `aLimit[SQLITE_LIMIT_LENGTH]` (`limit`); `sqlite3_result_str()` turns a TOOBIG accumulator into
/// `sqlite3_result_error_toobig()`.
pub(crate) fn quote_value(v: &Value, escape: bool, enc: TextEncoding, limit: usize) -> Result<Vec<u8>> {
    use crate::printf::{StrAccum, str_vappendf};
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let _ = enc;
    let mut str = StrAccum::new(0, limit);
    match v {
        Value::Null => str.append(b"NULL"),
        Value::Integer(i) => str_vappendf(&mut str, b"%lld", &[Value::Integer(*i)]),
        // "%!0.17g": infinity is shown as 9.0e+999.
        Value::Real(r) => str_vappendf(&mut str, b"%!0.17g", &[Value::Real(*r)]),
        Value::Blob(b) => {
            // sqlite3StrAccumEnlarge(pStr, nBlob*2 + 4); if( pStr->accError==0 ){ write "X'...'" }
            str.enlarge(b.len().saturating_mul(2).saturating_add(4));
            if str.acc_error == 0 {
                str.append(b"X'");
                for &c in b {
                    str.append(&[HEX[(c >> 4) as usize], HEX[(c & 0xf) as usize]]);
                }
                str.append(b"'");
            }
        }
        Value::Text(_) | Value::RawText(_) => {
            str_vappendf(&mut str, if escape { b"%#Q" } else { b"%Q" }, std::slice::from_ref(v));
        }
    }
    str.finish().map_err(|e| {
        if e == crate::printf::ACC_NOMEM {
            SqliteError::new(ErrorCode::NoMem, "out of memory")
        } else {
            too_big()
        }
    })
}

/// `struct compareInfo` (func.c): how LIKE or GLOB compares.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CompareInfo {
    /// "*" or "%"
    pub match_all: u32,
    /// "?" or "_"
    pub match_one: u32,
    /// "[" or 0
    pub match_set: u32,
    /// case insensitive
    pub no_case: bool,
}

/// `globInfo`
pub(crate) const GLOB_INFO: CompareInfo = CompareInfo { match_all: b'*' as u32, match_one: b'?' as u32, match_set: b'[' as u32, no_case: false };
/// `likeInfoNorm`
pub(crate) const LIKE_INFO_NORM: CompareInfo = CompareInfo { match_all: b'%' as u32, match_one: b'_' as u32, match_set: 0, no_case: true };
/// `likeInfoAlt`
pub(crate) const LIKE_INFO_ALT: CompareInfo = CompareInfo { match_all: b'%' as u32, match_one: b'_' as u32, match_set: 0, no_case: false };

pub(crate) const SQLITE_MATCH: u8 = 0;
const SQLITE_NOMATCH: u8 = 1;
const SQLITE_NOWILDCARDMATCH: u8 = 2;

/// Fast ASCII case-insensitive equality (`lit` is already ASCII lowercased when `no_case`).
#[inline(always)]
fn eq_ascii_slice(txt: &[u8], lit: &[u8], no_case: bool) -> bool {
    if !no_case {
        return txt == lit;
    }
    let mut i = 0usize;
    let n = lit.len();
    while i < n {
        if txt[i].to_ascii_lowercase() != lit[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Fast ASCII literal substring search with first+last byte filtering (`%literal%`, `literal%`,
/// `%literal`, `literal`). Returns `Some(result)` when `pat` matches one of these simple ASCII
/// LIKE forms with no escape/wildcard/non-ASCII bytes inside the literal, or `None` to fall back
/// to the full UTF-8 recursive matcher.
#[inline]
fn like_ascii_fast(pat: &[u8], txt: &[u8], info: &CompareInfo, match_other: u32) -> Option<u8> {
    if info.match_set != 0 || info.match_all != u32::from(b'%') {
        return None;
    }
    let n = pat.len();
    if n == 0 {
        return Some(if txt.is_empty() { SQLITE_MATCH } else { SQLITE_NOMATCH });
    }
    let lead_pct = pat[0] == b'%';
    let trail_pct = n > 1 && pat[n - 1] == b'%';
    let mut start = if lead_pct { 1 } else { 0 };
    let mut end = if trail_pct { n - 1 } else { n };
    // Collapse repeated leading/trailing `%`.
    if lead_pct {
        while start < end && pat[start] == b'%' {
            start += 1;
        }
    }
    if trail_pct {
        while end > start && pat[end - 1] == b'%' {
            end -= 1;
        }
    }
    let lit = &pat[start..end];
    if lit.is_empty() {
        return Some(if lead_pct || trail_pct || txt.is_empty() {
            SQLITE_MATCH
        } else {
            SQLITE_NOMATCH
        });
    }
    let m = lit.len();
    if m > 64 {
        return None;
    }
    let match_one = info.match_one;
    let mut lit_buf = [0u8; 64];
    let no_case = info.no_case;
    for (dst, &b) in lit_buf[..m].iter_mut().zip(lit.iter()) {
        if b >= 0x80 || b == b'%' || u32::from(b) == match_one || u32::from(b) == match_other {
            return None;
        }
        *dst = if no_case { b.to_ascii_lowercase() } else { b };
    }
    let needle = &lit_buf[..m];
    let tlen = txt.len();
    if tlen < m {
        return Some(if lead_pct { SQLITE_NOWILDCARDMATCH } else { SQLITE_NOMATCH });
    }
    match (lead_pct, trail_pct) {
        (false, false) => {
            if tlen == m && eq_ascii_slice(txt, needle, no_case) {
                Some(SQLITE_MATCH)
            } else {
                Some(SQLITE_NOMATCH)
            }
        }
        (false, true) => {
            if eq_ascii_slice(&txt[..m], needle, no_case) {
                Some(SQLITE_MATCH)
            } else {
                Some(SQLITE_NOMATCH)
            }
        }
        (true, false) => {
            if eq_ascii_slice(&txt[tlen - m..], needle, no_case) {
                Some(SQLITE_MATCH)
            } else {
                Some(SQLITE_NOWILDCARDMATCH)
            }
        }
        (true, true) => {
            let f_lo = needle[0];
            let f_hi = if no_case { f_lo.to_ascii_uppercase() } else { f_lo };
            let last_idx = m - 1;
            let l_lo = needle[last_idx];
            let l_hi = if no_case { l_lo.to_ascii_uppercase() } else { l_lo };
            let limit = tlen - m;
            let mut i = 0usize;
            if m == 1 {
                if f_lo == f_hi {
                    while i <= limit {
                        if txt[i] == f_lo {
                            return Some(SQLITE_MATCH);
                        }
                        i += 1;
                    }
                } else {
                    while i <= limit {
                        let b = txt[i];
                        if b == f_lo || b == f_hi {
                            return Some(SQLITE_MATCH);
                        }
                        i += 1;
                    }
                }
            } else if !no_case {
                while i <= limit {
                    if txt[i] == f_lo && txt[i + last_idx] == l_lo && txt[i + 1..i + last_idx] == needle[1..last_idx] {
                        return Some(SQLITE_MATCH);
                    }
                    i += 1;
                }
            } else {
                while i <= limit {
                    let b0 = txt[i];
                    if b0 == f_lo || b0 == f_hi {
                        let blast = txt[i + last_idx];
                        if (blast == l_lo || blast == l_hi)
                            && eq_ascii_slice(&txt[i + 1..i + last_idx], &needle[1..last_idx], true)
                        {
                            return Some(SQLITE_MATCH);
                        }
                    }
                    i += 1;
                }
            }
            Some(SQLITE_NOWILDCARDMATCH)
        }
    }
}

/// `patternCompare(zPattern, zString, pInfo, matchOther)` (func.c): compare the NUL-free
/// strings `pat` and `txt`; SQLITE_MATCH, SQLITE_NOMATCH, or SQLITE_NOWILDCARDMATCH (the match
/// of a "*" failed: no other "*" further back can make it succeed).
pub(crate) fn pattern_compare(pat: &[u8], txt: &[u8], info: &CompareInfo, match_other: u32) -> u8 {
    if let Some(fast) = like_ascii_fast(pat, txt, info, match_other) {
        return fast;
    }
    fn rd(z: &[u8], i: &mut usize) -> u32 {
        let (c, n) = utf8_read(&z[*i..]);
        *i += n;
        c
    }
    fn lower(c: u32) -> u32 {
        if c < 0x80 { u32::from((c as u8).to_ascii_lowercase()) } else { c }
    }
    let match_one = info.match_one;
    let match_all = info.match_all;
    let no_case = info.no_case;
    let (mut p, mut s) = (0usize, 0usize);
    let mut escaped: Option<usize> = None;
    loop {
        let mut c = rd(pat, &mut p);
        if c == 0 {
            break;
        }
        if c == match_all {
            // Skip over multiple "*" characters in the pattern, and "?" ones, each consuming a
            // single character of the input string
            loop {
                c = rd(pat, &mut p);
                if !(c == match_all || (c == match_one && match_one != 0)) {
                    break;
                }
                if c == match_one && rd(txt, &mut s) == 0 {
                    return SQLITE_NOWILDCARDMATCH;
                }
            }
            if c == 0 {
                return SQLITE_MATCH;
            } else if c == match_other {
                if info.match_set == 0 {
                    c = rd(pat, &mut p);
                    if c == 0 {
                        return SQLITE_NOWILDCARDMATCH;
                    }
                } else {
                    // "[...]" immediately follows the "*": a slow recursive search
                    while s < txt.len() {
                        let m = pattern_compare(&pat[p - 1..], &txt[s..], info, match_other);
                        if m != SQLITE_NOMATCH {
                            return m;
                        }
                        s += skip_utf8(txt, s);
                    }
                    return SQLITE_NOWILDCARDMATCH;
                }
            }
            // Search the input string for the first character past the "*" (either case of it
            // for a case-insensitive search) and continue the match from there
            if c < 0x80 {
                let (stop0, stop1) = if no_case {
                    (u32::from((c as u8).to_ascii_uppercase()), lower(c))
                } else {
                    (c, c)
                };
                loop {
                    // zString += strcspn(zString, zStop)
                    while s < txt.len() && u32::from(txt[s]) != stop0 && u32::from(txt[s]) != stop1 {
                        s += 1;
                    }
                    if s >= txt.len() {
                        break;
                    }
                    s += 1;
                    let m = pattern_compare(&pat[p..], &txt[s..], info, match_other);
                    if m != SQLITE_NOMATCH {
                        return m;
                    }
                }
            } else {
                loop {
                    let c2 = rd(txt, &mut s);
                    if c2 == 0 {
                        break;
                    }
                    if c2 != c {
                        continue;
                    }
                    let m = pattern_compare(&pat[p..], &txt[s..], info, match_other);
                    if m != SQLITE_NOMATCH {
                        return m;
                    }
                }
            }
            return SQLITE_NOWILDCARDMATCH;
        }
        if c == match_other {
            if info.match_set == 0 {
                c = rd(pat, &mut p);
                if c == 0 {
                    return SQLITE_NOMATCH;
                }
                escaped = Some(p);
            } else {
                let mut prior_c = 0u32;
                let mut seen = false;
                let mut invert = false;
                let c = rd(txt, &mut s);
                if c == 0 {
                    return SQLITE_NOMATCH;
                }
                let mut c2 = rd(pat, &mut p);
                if c2 == u32::from(b'^') {
                    invert = true;
                    c2 = rd(pat, &mut p);
                }
                if c2 == u32::from(b']') {
                    if c == u32::from(b']') {
                        seen = true;
                    }
                    c2 = rd(pat, &mut p);
                }
                while c2 != 0 && c2 != u32::from(b']') {
                    if c2 == u32::from(b'-') && p < pat.len() && pat[p] != b']' && prior_c > 0 {
                        c2 = rd(pat, &mut p);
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
                    c2 = rd(pat, &mut p);
                }
                if c2 == 0 || seen == invert {
                    return SQLITE_NOMATCH;
                }
                continue;
            }
        }
        let c2 = rd(txt, &mut s);
        if c == c2 {
            continue;
        }
        if no_case && c < 0x80 && c2 < 0x80 && lower(c) == lower(c2) {
            continue;
        }
        if c == match_one && Some(p) != escaped && c2 != 0 {
            continue;
        }
        return SQLITE_NOMATCH;
    }
    if s >= txt.len() { SQLITE_MATCH } else { SQLITE_NOMATCH }
}

/// `likeFunc()`'s choice of compareInfo and matchOther for an ESCAPE character `escape` (0:
/// none): an escape that is "%" or "_" turns that wildcard off.
fn like_pattern_compare(pat: &[u8], txt: &[u8], escape: u32, no_case: bool) -> bool {
    let mut info = if no_case { LIKE_INFO_NORM } else { LIKE_INFO_ALT };
    let match_other = if escape != 0 {
        if escape == info.match_all {
            info.match_all = 0;
        }
        if escape == info.match_one {
            info.match_one = 0;
        }
        escape
    } else {
        info.match_set
    };
    pattern_compare(pat, txt, &info, match_other) == SQLITE_MATCH
}

/// `sqlite3_strglob(zGlobPattern, zString)` / the GLOB operator: 1 for a match.
pub(crate) fn glob_compare(pat: &[u8], txt: &[u8]) -> bool {
    pattern_compare(cstr(pat), cstr(txt), &GLOB_INFO, u32::from(b'[')) == SQLITE_MATCH
}

/// `sqlite3_strlike(zPattern, zStr, esc)` / the default LIKE operator (case-insensitive for
/// ASCII): `escape` 0 for none.
pub(crate) fn like_compare(pat: &[u8], txt: &[u8], escape: u32) -> bool {
    like_pattern_compare(cstr(pat), cstr(txt), escape, true)
}

/// Zero-allocation direct register evaluator for built-in default `like(pat, txt[, esc])`
/// called from `OP_Function` when arguments are UTF-8 strings or NULL. Returns `None` to fall
/// back to the general `Value` path for non-string / non-UTF-8 arguments.
pub(crate) fn eval_like_registers(
    argv: &[Mem],
    limit: usize,
    enc: TextEncoding,
    #[cfg(feature = "x-unicode")] unicode_like: bool,
) -> Option<Result<Option<i64>>> {
    if enc != TextEncoding::Utf8 || (argv.len() != 2 && argv.len() != 3) {
        return None;
    }
    let p_arg = &argv[0];
    let t_arg = &argv[1];
    let pat_is_str = (p_arg.flags & MEM_STR) != 0 && (p_arg.flags & MEM_ZERO) == 0 && p_arg.enc == 1;
    let pat_is_null = (p_arg.flags & MEM_NULL) != 0;
    if !pat_is_str && !pat_is_null {
        return None;
    }
    let txt_is_str = (t_arg.flags & MEM_STR) != 0 && (t_arg.flags & MEM_ZERO) == 0 && t_arg.enc == 1;
    let txt_is_null = (t_arg.flags & MEM_NULL) != 0;
    if !txt_is_str && !txt_is_null {
        return None;
    }
    let mut escape = 0u32;
    if argv.len() == 3 {
        let e_arg = &argv[2];
        if (e_arg.flags & MEM_NULL) != 0 {
            if pat_is_str && p_arg.z.len() > limit {
                return Some(Err(SqliteError::new(ErrorCode::Error, "LIKE or GLOB pattern too complex")));
            }
            return Some(Ok(None));
        }
        if (e_arg.flags & MEM_STR) == 0 || (e_arg.flags & MEM_ZERO) != 0 || e_arg.enc != 1 {
            return None;
        }
        if pat_is_str && p_arg.z.len() > limit {
            return Some(Err(SqliteError::new(ErrorCode::Error, "LIKE or GLOB pattern too complex")));
        }
        let e = cstr(&e_arg.z);
        if e.is_empty() || skip_utf8(e, 0) != e.len() {
            return Some(Err(SqliteError::new(ErrorCode::Error, "ESCAPE expression must be a single character")));
        }
        escape = utf8_read(e).0;
    } else if pat_is_str && p_arg.z.len() > limit {
        return Some(Err(SqliteError::new(ErrorCode::Error, "LIKE or GLOB pattern too complex")));
    }
    if pat_is_null || txt_is_null {
        return Some(Ok(None));
    }
    crate::functions::note_like_compare();
    #[cfg(feature = "x-unicode")]
    let matched = if unicode_like {
        crate::unicode::like_compare_unicode(cstr(&p_arg.z), cstr(&t_arg.z), escape)
    } else {
        like_pattern_compare(cstr(&p_arg.z), cstr(&t_arg.z), escape, true)
    };
    #[cfg(not(feature = "x-unicode"))]
    let matched = like_pattern_compare(cstr(&p_arg.z), cstr(&t_arg.z), escape, true);
    Some(Ok(Some(i64::from(matched))))
}

/// `likeFunc` for the connection-local functions installed by the PRAGMA.
/// The reference profile uses the default 50000-byte pattern limit.
pub fn eval_registered_like(args: &[Value], ctx: &VmRuntimeContext, case_sensitive: bool) -> Result<Value> {
    if args.len() != 2 && args.len() != 3 {
        return Err(SqliteError::new(ErrorCode::Error, "wrong number of arguments to function like()"));
    }
    let pat_text = if matches!(&args[0], Value::Real(r) if r.is_nan()) {
        None
    } else { value_text(&args[0], ctx.text_encoding) };
    let n_pat = match &args[0] {
        Value::Blob(b) => b.len(),
        _ => pat_text.as_ref().map_or(0, |s| s.len()),
    };
    let limit = ctx.like_pattern_limit.unwrap_or(sqliters_types::SQLITE_MAX_LIKE_PATTERN_LENGTH as i32);
    if n_pat > usize::try_from(limit).unwrap_or(0) {
        return Err(SqliteError::new(ErrorCode::Error, "LIKE or GLOB pattern too complex"));
    }
    let mut escape = 0;
    if args.len() == 3 {
        if matches!(&args[2], Value::Real(r) if r.is_nan()) { return Ok(Value::Null); }
        let Some(e) = value_text(&args[2], ctx.text_encoding) else { return Ok(Value::Null); };
        let e = cstr(&e);
        if e.is_empty() || skip_utf8(e, 0) != e.len() {
            return Err(SqliteError::new(ErrorCode::Error, "ESCAPE expression must be a single character"));
        }
        escape = utf8_read(e).0;
    }
    let Some(pat) = pat_text else { return Ok(Value::Null); };
    if matches!(&args[1], Value::Real(r) if r.is_nan()) { return Ok(Value::Null); }
    let Some(txt) = value_text(&args[1], ctx.text_encoding) else { return Ok(Value::Null); };
    crate::functions::note_like_compare();
    #[cfg(feature = "x-unicode")]
    let matched = if !case_sensitive && ctx.unicode_like {
        crate::unicode::like_compare_unicode(cstr(&pat), cstr(&txt), escape)
    } else {
        like_pattern_compare(cstr(&pat), cstr(&txt), escape, !case_sensitive)
    };
    #[cfg(not(feature = "x-unicode"))]
    let matched = like_pattern_compare(cstr(&pat), cstr(&txt), escape, !case_sensitive);
    Ok(Value::Integer(i64::from(matched)))
}

/// Evaluates the functions ported here; `None` when `upper` is not one of them.
#[allow(clippy::too_many_lines)]
pub(crate) fn eval(upper: &str, args: &[Value], ctx: &VmRuntimeContext) -> Option<Result<Value>> {
    let enc = ctx.text_encoding;
    if args.len() == 1 && upper == "SQLITE_COMPILEOPTION_GET" {
        // sqlite3_value_int: signed i64 conversion, then C's 32-bit truncation.
        let integer = match &args[0] {
            Value::Blob(b) if enc != TextEncoding::Utf8 =>
                sqliters_types::sqlite_atoi64(enc.decode_bytes(b).as_bytes()).0,
            v => crate::vdbemem::Mem::from_value(v).int_value(),
        };
        return Some(Ok(sqliters_types::sqlite_compileoption_get(integer as i32)
            .map_or(Value::Null, |s| Value::Text(s.to_owned()))));
    }
    if args.len() == 1 && upper == "SQLITE_COMPILEOPTION_USED" {
        if matches!(&args[0], Value::Real(r) if r.is_nan()) { return Some(Ok(Value::Null)); }
        return Some(Ok(value_text(&args[0], enc).map_or(Value::Null,
            |z| Value::Integer(i64::from(sqliters_types::sqlite_compileoption_used(&z))))));
    }

    Some(match upper {
        "OCTET_LENGTH" if args.len() == 1 => Ok(match &args[0] {
            Value::Null => Value::Null,
            Value::Blob(b) => Value::Integer(b.len() as i64),
            Value::RawText(b) if enc == TextEncoding::Utf8 => Value::Integer(b.len() as i64),
            Value::RawText(b) => {
                Value::Integer(crate::utf::translate_bytes(b, 1, enc as u8).len() as i64)
            }
            Value::Text(s) => {
                if enc == TextEncoding::Utf8 {
                    Value::Integer(s.len() as i64)
                } else {
                    Value::Integer(2 * s.encode_utf16().count() as i64)
                }
            }
            other => {
                let m = if enc == TextEncoding::Utf8 { 1 } else { 2 };
                Value::Integer(other.to_text_lossy().len() as i64 * m)
            }
        }),
        "HEX" if args.len() == 1 => {
            // sqlite3_value_blob(): the bytes as stored, i.e. text in the database encoding.
            let bytes: Cow<'_, [u8]> = match &args[0] {
                Value::Null => Cow::Borrowed(&[][..]),
                Value::Blob(b) => Cow::Borrowed(b.as_slice()),
                Value::Text(s) if enc == TextEncoding::Utf8 => Cow::Borrowed(s.as_bytes()),
                Value::RawText(b) if enc == TextEncoding::Utf8 => Cow::Borrowed(b.as_slice()),
                Value::RawText(b) => Cow::Owned(crate::utf::translate_bytes(b, 1, enc as u8)),
                // A number has no stored text: sqlite3_value_blob() renders it as UTF-8.
                Value::Integer(_) | Value::Real(_) => {
                    Cow::Owned(args[0].to_text_lossy().into_bytes())
                }
                other => {
                    let s = other.to_text_lossy();
                    if enc == TextEncoding::Utf8 {
                        Cow::Owned(s.into_bytes())
                    } else {
                        Cow::Owned(crate::utf::translate_bytes(s.as_bytes(), 1, enc as u8))
                    }
                }
            };
            Ok(Value::Text(hex_bytes(&bytes)))
        }
        "UNHEX" if args.len() == 1 || args.len() == 2 => {
            let Some(hex_full) = value_text(&args[0], enc) else {
                return Some(Ok(Value::Null));
            };
            let pass_full = if args.len() == 2 {
                match value_text(&args[1], enc) {
                    Some(p) => p,
                    None => return Some(Ok(Value::Null)),
                }
            } else {
                Cow::Borrowed(&[][..])
            };
            let z = cstr(&hex_full);
            let pass: &[u8] = &pass_full;
            let contains = |ch: u32| -> bool {
                let mut i = 0;
                while i < pass.len() {
                    let (c, n) = if pass[i] < 0x80 {
                        (u32::from(pass[i]), 1)
                    } else {
                        utf8_read(&pass[i..])
                    };
                    if c == ch {
                        return true;
                    }
                    i += n;
                }
                false
            };
            let hexval = |c: u8| -> u8 { (c as char).to_digit(16).unwrap_or(0) as u8 };
            let mut out = Vec::with_capacity(z.len() / 2 + 1);
            let mut i = 0usize;
            'outer: while i < z.len() {
                while !z[i].is_ascii_hexdigit() {
                    let (ch, n) = if z[i] < 0x80 {
                        (u32::from(z[i]), 1)
                    } else {
                        utf8_read(&z[i..])
                    };
                    i += n;
                    if !contains(ch) {
                        return Some(Ok(Value::Null));
                    }
                    if i >= z.len() {
                        break 'outer;
                    }
                }
                let c = z[i];
                i += 1;
                let d = if i < z.len() { z[i] } else { 0 };
                i += 1;
                if !d.is_ascii_hexdigit() {
                    return Some(Ok(Value::Null));
                }
                out.push((hexval(c) << 4) | hexval(d));
            }
            Ok(Value::Blob(out))
        }
        "UNICODE" if args.len() == 1 => {
            let Some(z) = value_text(&args[0], enc) else {
                return Some(Ok(Value::Null));
            };
            if z.is_empty() || z[0] == 0 {
                Ok(Value::Null)
            } else {
                Ok(Value::Integer(i64::from(utf8_read(&z).0)))
            }
        }
        "CHAR" => Ok(text_value(char_bytes(args.iter().map(Value::to_integer_lossy), false))),
        "SUBSTR" | "SUBSTRING" if args.len() == 2 || args.len() == 3 => {
            if args[1].is_null() || args.get(2).is_some_and(Value::is_null) {
                return Some(Ok(Value::Null));
            }
            let start = args[1].to_integer_lossy();
            let count = args.get(2).map_or(i64::MAX, Value::to_integer_lossy);
            if let Value::Blob(bytes) = &args[0] {
                // (func.c:369-377, trunk 449144b: a zero-length blob is not an SQL NULL; `z` is made to
                // point to some non-NULL location when len==0)
                let range = substr_range(bytes, true, start, count, args.len() == 3);
                Ok(Value::Blob(bytes[range].to_vec()))
            } else {
                let Some(bytes) = value_text(&args[0], enc) else { return Some(Ok(Value::Null)); };
                let bytes = cstr(&bytes);
                let range = substr_range(bytes, false, start, count, args.len() == 3);
                Ok(text_value(bytes[range].to_vec()))
            }
        }
        "REPLACE" if args.len() == 3 => {
            let Some(s) = value_text(&args[0], enc) else {
                return Some(Ok(Value::Null));
            };
            let Some(pat) = value_text(&args[1], enc) else {
                return Some(Ok(Value::Null));
            };
            if pat.is_empty() || pat[0] == 0 {
                return Some(Ok(text_value(s.into_owned())));
            }
            let Some(rep) = value_text(&args[2], enc) else {
                return Some(Ok(Value::Null));
            };
            replace_bytes(&s, &pat, &rep, 1_000_000_000).map(text_value)
        }
        // unknownFunc (func.c:1823, SQLITE_ENABLE_UNKNOWN_SQL_FUNCTION): no-op returning NULL.
        "UNKNOWN" if sqliters_types::unknown_sql_function_enabled() => Ok(Value::Null),
        // fpdecodeFunc (func.c:3348, SQLITE_DEBUG): "%c%.*s/%d" of sqlite3FpDecode(), or "NaN".
        "FPDECODE" if args.len() == 3 && sqliters_types::debug_enabled() => {
            use crate::vdbemem::Mem;
            let x = Mem::from_value(&args[0]).real_value();
            let mut y = Mem::from_value(&args[1]).int_value() as i32;
            let mut z = Mem::from_value(&args[2]).int_value() as i32;
            if z <= 0 {
                z = 1;
            }
            if y < -100_000_000 {
                y = -100_000_000; // same limit as printf()
            }
            let s = sqliters_types::fp_decode(x, y, z);
            Ok(Value::Text(if s.special == 2 {
                "NaN".to_owned()
            } else {
                format!(
                    "{}{}/{}",
                    if s.negative { '-' } else { '+' },
                    String::from_utf8_lossy(s.digits()),
                    s.dp
                )
            }))
        }
        "INSTR" if args.len() == 2 => {
            if args[0].is_null() || args[1].is_null() {
                return Some(Ok(Value::Null));
            }
            let both_blob = matches!(args[0], Value::Blob(_)) && matches!(args[1], Value::Blob(_));
            let (h, n): (Cow<'_, [u8]>, Cow<'_, [u8]>) = if both_blob {
                (
                    Cow::Borrowed(args[0].as_bytes().unwrap_or(&[])),
                    Cow::Borrowed(args[1].as_bytes().unwrap_or(&[])),
                )
            } else {
                (
                    value_text(&args[0], enc).unwrap_or(Cow::Borrowed(&[])),
                    value_text(&args[1], enc).unwrap_or(Cow::Borrowed(&[])),
                )
            };
            let (hay, needle): (&[u8], &[u8]) = (&h, &n);
            let mut pos = 1i64;
            if !needle.is_empty() {
                let mut i = 0usize;
                loop {
                    if needle.len() > hay.len() - i {
                        pos = 0;
                        break;
                    }
                    if &hay[i..i + needle.len()] == needle {
                        break;
                    }
                    pos += 1;
                    i += 1;
                    while !both_blob && i < hay.len() && hay[i] & 0xc0 == 0x80 {
                        i += 1;
                    }
                }
            }
            Ok(Value::Integer(pos))
        }
        "TRIM" | "LTRIM" | "RTRIM" if args.len() == 1 || args.len() == 2 => {
            let Some(input) = value_text(&args[0], enc) else { return Some(Ok(Value::Null)); };
            let set = match args.get(1) {
                None => None,
                Some(set) => match value_text(set, enc) {
                    Some(bytes) => Some(bytes),
                    None => return Some(Ok(Value::Null)),
                },
            };
            let limit = ctx.effective_length_limit() as usize;
            trim_text_bytes(&input, set.as_deref(), upper, limit).and_then(|bytes| {
                if bytes.len() > limit {
                    return Err(too_big());
                }
                Ok(text_value(bytes.to_vec()))
            })
        }
        "LOWER" | "UPPER" if args.len() == 1 => {
            let Some(bytes) = value_text(&args[0], enc) else { return Some(Ok(Value::Null)); };
            ascii_case_bytes(bytes.into_owned(), upper == "LOWER", ctx.effective_length_limit() as usize)
                .map(text_value)
        }
        "LIKE" | "GLOB" if args.len() == 2 || (upper == "LIKE" && args.len() == 3) => {
            // likeFunc: the length of the pattern is checked first, then the ESCAPE argument;
            // all three are C strings.
            if let Err(e) = ctx.check_like_pattern(&args[0]) {
                return Some(Err(e));
            }
            let mut escape = None;
            if args.len() == 3 {
                let Some(e) = value_text(&args[2], enc) else {
                    return Some(Ok(Value::Null));
                };
                let e = cstr(&e);
                let one_char = !e.is_empty() && skip_utf8(e, 0) == e.len();
                if !one_char {
                    return Some(Err(SqliteError::new(
                        ErrorCode::Error,
                        "ESCAPE expression must be a single character",
                    )));
                }
                escape = Some(utf8_read(e).0);
            }
            let (Some(pat), Some(txt)) = (value_text(&args[0], enc), value_text(&args[1], enc))
            else {
                return Some(Ok(Value::Null));
            };
            crate::functions::note_like_compare();
            let matched = if upper == "GLOB" {
                glob_compare(&pat, &txt)
            } else {
                like_pattern_compare(cstr(&pat), cstr(&txt), escape.unwrap_or(0), true)
            };
            Ok(Value::Integer(i64::from(matched)))
        }
        "ROUND" if args.len() == 1 || args.len() == 2 => {
            let mut n = 0i64;
            if args.len() == 2 {
                if args[1].is_null() {
                    return Some(Ok(Value::Null));
                }
                n = args[1].to_integer_lossy().clamp(0, 30);
            }
            if args[0].is_null() {
                return Some(Ok(Value::Null));
            }
            let mut r = args[0].to_real_lossy();
            if !(-4_503_599_627_370_496.0..=4_503_599_627_370_496.0).contains(&r) {
                // No fractional part: nothing to round (also NaN / infinities).
            } else if n == 0 {
                // func.c:512-520 (trunk 60a897a): truncate, then step away from zero when the
                // fraction is at least one half; r+0.5 would round 0.49999999999999994 up.
                let mut i = r as i64;
                let f = r - i as f64;
                if f >= 0.5 {
                    i += 1;
                } else if f <= -0.5 {
                    i -= 1;
                }
                r = i as f64;
            } else {
                let text = match crate::printf::sqlite_printf(
                    b"%!.*f",
                    &[Value::Integer(n), Value::Real(r)],
                ) {
                    Ok(t) => t,
                    Err(crate::printf::PrintfError::NoMem) => {
                        return Some(Err(SqliteError::new(ErrorCode::NoMem, "out of memory")));
                    }
                    Err(crate::printf::PrintfError::TooBig) => return Some(Err(too_big())),
                };
                r = sqliters_types::sqlite_atof(&text).0;
            }
            Ok(Value::real(r))
        }
        "MIN" | "MAX" if args.len() >= 2 => {
            // minmaxFunc: min() moves to a later argument on a tie, max() keeps the earlier.
            let is_max = upper == "MAX";
            if args[0].is_null() {
                return Some(Ok(Value::Null));
            }
            let mut best = 0usize;
            for i in 1..args.len() {
                if args[i].is_null() {
                    return Some(Ok(Value::Null));
                }
                let c = args[best].cmp_sqlite(&args[i], Collation::Binary);
                if (is_max && c.is_lt()) || (!is_max && c.is_ge()) {
                    best = i;
                }
            }
            Ok(args[best].clone())
        }
        "LN" | "LOG" | "LOG10" | "LOG2"
            if args.len() == 1 || (upper == "LOG" && args.len() == 2) =>
        {
            let Some(mut x) = numeric_double(&args[0]) else {
                return Some(Ok(Value::Null));
            };
            if x <= 0.0 {
                return Some(Ok(Value::Null));
            }
            let ans = if args.len() == 2 {
                // logFunc (func.c:2631-2643): the second argument is checked with
                // sqlite3_value_numeric_type(argv[1]) (check-in 18347d8) and only `b==0.0` stops
                // the computation; a base below 1 gives a negative `b`.
                let b = x.ln();
                if b == 0.0 {
                    return Some(Ok(Value::Null));
                }
                let Some(x2) = numeric_double(&args[1]) else {
                    return Some(Ok(Value::Null));
                };
                x = x2;
                if x <= 0.0 {
                    return Some(Ok(Value::Null));
                }
                x.ln() / b
            } else {
                match upper {
                    "LN" => x.ln(),
                    "LOG2" => x.log2(),
                    _ => x.log10(),
                }
            };
            Ok(Value::real(ans))
        }
        "CONCAT" | "CONCAT_WS" => {
            let (sep, rest): (Cow<'_, [u8]>, &[Value]) = if upper == "CONCAT_WS" {
                if args.len() < 2 {
                    return None;
                }
                match value_text(&args[0], enc) {
                    Some(s) => (s, &args[1..]),
                    None => return Some(Ok(Value::Null)),
                }
            } else {
                if args.is_empty() {
                    return None;
                }
                (Cow::Borrowed(&[][..]), args)
            };
            concat_text_bytes(
                rest.iter().filter_map(|arg| value_text(arg, enc)),
                &sep,
                usize::try_from(ctx.effective_length_limit()).unwrap_or(0),
            )
            .map(text_value)
        }
        "UNISTR" if args.len() == 1 => {
            let Some(full) = value_text(&args[0], enc) else {
                return Some(Ok(Value::Null));
            };
            unistr_bytes(&full, false).map(text_value)
        }
        "QUOTE" | "UNISTR_QUOTE" if args.len() == 1 => {
            quote_value(&args[0], upper == "UNISTR_QUOTE", enc, usize::try_from(ctx.effective_length_limit()).unwrap_or(0)).map(text_value)
        }
        _ => return None,
    })
}

/// One character forward as `substrFunc` steps: an ASCII byte, or a lead byte with its
/// continuation bytes.
fn skip_utf8_lead(z: &[u8], i: usize) -> usize {
    if z[i] < 0x80 {
        return 1;
    }
    let mut j = i + 1;
    while j < z.len() && z[j] & 0xc0 == 0x80 {
        j += 1;
    }
    j - i
}

#[cfg(test)]
mod tests {
    use super::eval;
    use crate::functions::VmRuntimeContext;
    use sqliters_types::{TextEncoding, Value};

    fn call(name: &str, args: &[Value]) -> Value {
        eval(name, args, &VmRuntimeContext::default())
            .unwrap()
            .unwrap()
    }
    fn t(s: &str) -> Value {
        Value::Text(s.to_owned())
    }
    fn i(v: i64) -> Value {
        Value::Integer(v)
    }

    // Expected values are C SQLite 3.54.1 results.
    #[test]
    fn substr_matches_c() {
        assert_eq!(call("SUBSTR", &[t("NEW"), i(-6)]), t("NEW"));
        assert_eq!(call("SUBSTR", &[t("hello"), i(0), i(3)]), t("he"));
        assert_eq!(call("SUBSTR", &[t("hello"), i(-3), i(2)]), t("ll"));
        assert_eq!(call("SUBSTR", &[t("hello"), i(4), i(-2)]), t("el"));
        assert_eq!(call("SUBSTR", &[t("héllo"), i(2), i(2)]), t("él"));
        assert_eq!(
            call("SUBSTR", &[Value::Blob(vec![1, 2, 3, 4]), i(2), i(2)]),
            Value::Blob(vec![2, 3])
        );
        assert_eq!(
            call("SUBSTR", &[Value::Blob(vec![0]), i(0)]),
            Value::Blob(vec![0])
        );
        assert_eq!(call("SUBSTR", &[t("abc"), Value::Null]), Value::Null);
    }

    #[test]
    fn hex_and_octet_length_follow_the_database_encoding() {
        let mut ctx = VmRuntimeContext::default();
        assert_eq!(eval("HEX", &[t("a")], &ctx).unwrap().unwrap(), t("61"));
        assert_eq!(eval("HEX", &[Value::Null], &ctx).unwrap().unwrap(), t(""));
        ctx.text_encoding = TextEncoding::Utf16Le;
        assert_eq!(
            eval("HEX", &[t("abc")], &ctx).unwrap().unwrap(),
            t("610062006300")
        );
        assert_eq!(eval("OCTET_LENGTH", &[i(-1)], &ctx).unwrap().unwrap(), i(4));
        assert_eq!(
            eval("OCTET_LENGTH", &[t("ab")], &ctx).unwrap().unwrap(),
            i(4)
        );
        ctx.text_encoding = TextEncoding::Utf16Be;
        assert_eq!(eval("HEX", &[t("a")], &ctx).unwrap().unwrap(), t("0061"));
    }

    #[test]
    fn misc_functions_match_c() {
        assert_eq!(
            call("MIN", &[Value::Real(0.0), i(0), Value::Blob(vec![1])]),
            i(0)
        );
        assert_eq!(call("MAX", &[i(0), Value::Real(0.0)]), i(0));
        assert_eq!(call("LN", &[i(0)]), Value::Null);
        // (18347d8: the type of the second argument is checked; log(0.5,9) is log(9)/log(0.5))
        assert_eq!(call("LOG", &[i(255), t("+1 day")]), Value::Null);
        assert_eq!(call("LOG", &[Value::Real(0.5), i(9)]), Value::Real(-3.1699250014423126));
        assert_eq!(
            call("ROUND", &[t(" 12 "), Value::Real(1e16)]),
            Value::Real(12.0)
        );
        assert_eq!(call("ROUND", &[Value::Real(2.5)]), Value::Real(3.0));
        assert_eq!(call("ROUND", &[Value::Real(1.005), i(2)]), Value::Real(1.0));
        assert_eq!(call("UNHEX", &[Value::Blob(vec![0])]), Value::Blob(vec![]));
        assert_eq!(call("UNHEX", &[i(10), t("1.0")]), Value::Blob(vec![0x10]));
        assert_eq!(call("UNHEX", &[i(255), t("x")]), Value::Null);
        assert_eq!(call("UNICODE", &[Value::Blob(vec![0])]), Value::Null);
        assert_eq!(call("CONCAT", &[t("a"), Value::Null, i(1)]), t("a1"));
        assert_eq!(
            call("CONCAT_WS", &[t("-"), t("a"), Value::Null, i(1)]),
            t("a-1")
        );
        assert_eq!(call("UNISTR", &[t("a\\0041\\u00e9\\\\")]), t("aAé\\"));
        assert_eq!(call("UNISTR_QUOTE", &[t("a\nb")]), t("unistr('a\\u000ab')"));
        assert_eq!(call("QUOTE", &[Value::Real(f64::INFINITY)]), t("9.0e+999"));
        assert_eq!(call("CHAR", &[i(65), Value::Null, i(-1)]), t("A\0\u{fffd}"));
        assert_eq!(
            call("INSTR", &[Value::Blob(vec![1, 2, 3]), Value::Blob(vec![3])]),
            i(3)
        );
        assert_eq!(call("TRIM", &[t("xxaxx"), t("x")]), t("a"));
        assert_eq!(
            call("REPLACE", &[t("aXbXc"), t("X"), t("--")]),
            t("a--b--c")
        );
    }
}
