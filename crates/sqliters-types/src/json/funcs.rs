//! The SQL functions of `json.c`: scalar functions (`json.c:3611`), aggregates (`json.c:5107`),
//! and the helpers that turn function arguments into parses and parses into results.
#![forbid(unsafe_code)]

use std::borrow::Cow;
use std::sync::Arc;

use super::*;
use crate::fp::sqlite_atof;
use crate::{ErrorCode, Result, RuntimeValue, SqliteError, Value};

#[inline]
fn err(msg: impl Into<String>) -> SqliteError {
    SqliteError::new(ErrorCode::Error, msg)
}

#[inline]
fn json_subtype(mut r: RuntimeValue) -> RuntimeValue {
    // sqlite3_result_subtype(ctx, JSON_SUBTYPE)
    r.subtype = JSON_SUBTYPE as u8;
    r
}

fn text_result(bytes: Vec<u8>) -> RuntimeValue {
    RuntimeValue::from_utf8_text(bytes)
}

/// `jsonBadPathError()` (`json.c:3718`): generate a path error. `rc` selects the message.
pub fn bad_path_error(z_path: &[u8], rc: u32) -> SqliteError {
    // %Q: the C string, in single quotes with embedded quotes doubled
    let end = z_path.iter().position(|&c| c == 0).unwrap_or(z_path.len());
    let quoted = || {
        let s = String::from_utf8_lossy(&z_path[..end]);
        format!("'{}'", s.replace('\'', "''"))
    };
    let msg = if rc == JSON_LOOKUP_NOTARRAY {
        format!("not an array element: {}", quoted())
    } else if rc == JSON_LOOKUP_ERROR {
        "malformed JSON".to_owned()
    } else if rc == JSON_LOOKUP_TOODEEP {
        "JSON path too deep".to_owned()
    } else {
        format!("bad JSON path: {}", quoted())
    };
    err(msg)
}

/// `jsonWrongNumArgs()`
fn wrong_num_args(z_func_name: &str) -> SqliteError {
    err(format!("json_{z_func_name}() needs an odd number of arguments"))
}

/// `jsonParseFuncArg()` (`json.c:3922`): generate a parse, containing valid JSONB in `aBlob`,
/// from the SQL function argument. Returns `None` if the argument is an SQL NULL (no error).
pub fn parse_func_arg<'a>(cx: &mut JsonCtx<'_>, arg: &'a RuntimeValue, flgs: u32) -> Result<Option<JsonParse<'a>>> {
    if matches!(arg.value, Value::Null) {
        return Ok(None);
    }
    let mut from_cache: Option<JsonParse<'static>> = None;
    if (flgs & JSON_NOCACHE) == 0 {
        if let Some(c) = cx.cache.as_deref_mut() {
            from_cache = c.search(arg, (cx.flags & JSON_BLOB) != 0);
        }
    }
    if let Some(fc) = from_cache {
        #[cfg(feature = "x-json-strict-keys")]
        if strict_keys_active() && jsonb_has_duplicate_object_keys(&fc) {
            if (flgs & JSON_KEEPERROR) != 0 {
                let mut err_p = JsonParse::new();
                err_p.n_err = 1;
                return Ok(Some(err_p));
            }
            return Err(err("malformed JSON"));
        }
        if (flgs & JSON_EDITABLE) == 0 {
            return Ok(Some(fc));
        }
        // rebuild_from_cache:
        let mut p = JsonParse::new();
        let n_blob = fc.n_blob;
        p.a_blob = Bytes::Owned(fc.blob().to_vec());
        p.n_blob = n_blob;
        p.has_nonstd = fc.has_nonstd;
        return Ok(Some(p));
    }
    let mut p = JsonParse::new();
    if let Value::Blob(b) = &arg.value {
        if json_arg_is_jsonb(b, &mut p) {
            #[cfg(feature = "x-json-strict-keys")]
            if strict_keys_active() && jsonb_has_duplicate_object_keys(&p) {
                if (flgs & JSON_KEEPERROR) != 0 {
                    p.n_err = 1;
                    return Ok(Some(p));
                }
                return Err(err("malformed JSON"));
            }
            if (flgs & JSON_EDITABLE) != 0 && !p.blob_make_editable(0) {
                return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
            }
            return Ok(Some(p));
        }
        // If the blob is not valid JSONB, fall through into trying to cast the blob into text
        // which is then interpreted as JSON. (tag-20240123-a)
    }
    let z = value_text(arg).unwrap_or(Cow::Borrowed(&[]));
    p.n_json = z.len() as u32;
    p.z_json = Some(match z {
        Cow::Borrowed(b) => Bytes::Borrowed(b),
        Cow::Owned(v) => Bytes::Owned(v),
    });
    let malformed = |p: &mut JsonParse<'a>| -> Result<Option<JsonParse<'a>>> {
        if (flgs & JSON_KEEPERROR) != 0 {
            p.n_err = 1;
            Ok(Some(std::mem::take(p)))
        } else {
            Err(err("malformed JSON"))
        }
    };
    if p.n_json == 0 {
        // json_pfa_malformed:
        return malformed(&mut p);
    }
    if let Err(m) = p.convert_text_to_blob() {
        if m == "out of memory" {
            return Err(SqliteError::new(ErrorCode::NoMem, m));
        }
        if (flgs & JSON_KEEPERROR) != 0 {
            p.n_err = 1;
            return Ok(Some(p));
        }
        return Err(err(m));
    }
    #[cfg(feature = "x-json-strict-keys")]
    if strict_keys_active() && jsonb_has_duplicate_object_keys(&p) {
        return malformed(&mut p);
    }
    // The text is not an RCStr here: copy it for the cache.
    if cx.cache.is_some() {
        let text = Arc::new(p.zjson().to_vec());
        let n_blob = p.n_blob;
        let arc_blob = p.share_blob();
        let entry = JsonParse {
            a_blob: Bytes::Shared(arc_blob),
            n_blob,
            z_json: Some(Bytes::Shared(Arc::clone(&text))),
            n_json: p.n_json,
            b_json_is_rcstr: true,
            has_nonstd: p.has_nonstd,
            b_read_only: true,
            ..JsonParse::new()
        };
        if let Some(c) = cx.cache.as_deref_mut() {
            c.insert(entry);
        }
        p.z_json = Some(Bytes::Shared(text));
        p.b_json_is_rcstr = true;
    }
    if (flgs & JSON_EDITABLE) != 0 {
        // pFromCache = p; goto rebuild_from_cache
        let mut q = JsonParse::new();
        q.a_blob = Bytes::Owned(p.blob().to_vec());
        q.n_blob = p.n_blob;
        q.has_nonstd = p.has_nonstd;
        return Ok(Some(q));
    }
    Ok(Some(p))
}

/// `jsonFunctionArgToBlob()` (`json.c:3697`): the argument is an SQL value or a JSON value;
/// figure out what it is and encode it as a JSONB blob.
fn function_arg_to_blob<'a>(arg: &'a RuntimeValue) -> Result<JsonParse<'a>> {
    static A_NULL: [u8; 1] = [0x00];
    let mut p = JsonParse::new();
    match &arg.value {
        Value::Null => {
            p.a_blob = Bytes::Borrowed(&A_NULL);
            p.n_blob = 1;
            return Ok(p);
        }
        Value::Blob(b) => {
            if !json_arg_is_jsonb(b, &mut p) {
                return Err(err("JSON cannot hold BLOB values"));
            }
            #[cfg(feature = "x-json-strict-keys")]
            if strict_keys_active() && jsonb_has_duplicate_object_keys(&p) {
                return Err(err("malformed JSON"));
            }
        }
        Value::Text(_) | Value::RawText(_) => {
            let z = value_text(arg).unwrap_or(Cow::Borrowed(&[]));
            if u32::from(arg.subtype) == JSON_SUBTYPE {
                p.n_json = z.len() as u32;
                p.z_json = Some(match z {
                    Cow::Borrowed(b) => Bytes::Borrowed(b),
                    Cow::Owned(v) => Bytes::Owned(v),
                });
                if p.convert_text_to_blob().is_err() {
                    return Err(err("malformed JSON"));
                }
                #[cfg(feature = "x-json-strict-keys")]
                if strict_keys_active() && jsonb_has_duplicate_object_keys(&p) {
                    return Err(err("malformed JSON"));
                }
            } else {
                p.blob_append_node(JSONB_TEXTRAW, z.len() as u64, Some(&z));
            }
        }
        Value::Real(r) => {
            if r.is_nan() {
                p.blob_append_node(JSONB_NULL, 0, None);
            } else {
                let z = value_text(arg).unwrap_or(Cow::Borrowed(&[]));
                if zget(&z, 0) == b'I' {
                    p.blob_append_node(JSONB_FLOAT, 5, Some(b"9e999"));
                } else if zget(&z, 0) == b'-' && zget(&z, 1) == b'I' {
                    p.blob_append_node(JSONB_FLOAT, 6, Some(b"-9e999"));
                } else {
                    p.blob_append_node(JSONB_FLOAT, z.len() as u64, Some(&z));
                }
            }
        }
        Value::Integer(_) => {
            let z = value_text(arg).unwrap_or(Cow::Borrowed(&[]));
            p.blob_append_node(JSONB_INT, z.len() as u64, Some(&z));
        }
    }
    if p.oom {
        return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
    }
    Ok(p)
}

/// `jsonReturnParse()` (`json.c:4026`): make the return value of a JSON function either the
/// raw JSONB blob or JSON text, depending on whether the JSON_BLOB flag is set.
fn return_parse(cx: &mut JsonCtx<'_>, p: &mut JsonParse<'_>) -> Result<RuntimeValue> {
    if p.oom {
        return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
    }
    if cx.flags & JSON_BLOB != 0 {
        Ok(RuntimeValue::plain(Value::Blob(p.blob().to_vec())))
    } else {
        let mut s = JsonString::new();
        p.delta = 0;
        translate_blob_to_text(p, 0, &mut s);
        let r = cx.return_string(&mut s, Some(p))?;
        Ok(json_subtype(r))
    }
}

/// `jsonReturnTextJsonFromBlob()` (`json.c:3555`): convert a JSON BLOB element into text.
fn return_text_json_from_blob(cx: &mut JsonCtx<'_>, a_blob: &[u8]) -> Result<RuntimeValue> {
    let mut x = JsonParse::from_blob(a_blob);
    let mut s = JsonString::new();
    translate_blob_to_text(&mut x, 0, &mut s);
    cx.return_string(&mut s, None)
}

/// `jsonReturnFromBlob()` (`json.c:3576`): return the value of the BLOB node at index `i`.
///
/// If the value is a primitive, return it as an SQL value. If the value is an array or
/// object, return it as either JSON text or the BLOB encoding, depending on `e_mode`:
/// 0: JSONB if the JSON_BLOB flag is set in the user data, text otherwise; 1: text; 2: JSONB.
pub fn return_from_blob(cx: &mut JsonCtx<'_>, p: &JsonParse<'_>, i: u32, e_mode: i32) -> Result<RuntimeValue> {
    let mut e_mode = e_mode;
    let (n, sz) = p.payload_size(i);
    if n == 0 {
        return Err(err("malformed JSON"));
    }
    let malformed = || Err(err("malformed JSON"));
    match p.at(i) & 0x0f {
        JSONB_NULL => {
            if sz != 0 {
                return malformed();
            }
            Ok(RuntimeValue::null())
        }
        JSONB_TRUE => {
            if sz != 0 {
                return malformed();
            }
            Ok(RuntimeValue::plain(Value::Integer(1)))
        }
        JSONB_FALSE => {
            if sz != 0 {
                return malformed();
            }
            Ok(RuntimeValue::plain(Value::Integer(0)))
        }
        JSONB_INT5 | JSONB_INT => {
            let z_int = p.slice(i + n, sz);
            match json_convert_integer(z_int) {
                JsonInt::Int(v) => Ok(RuntimeValue::plain(Value::Integer(v))),
                JsonInt::Real(mut r) => {
                    let ix = usize::from(zget(z_int, 0) == b'-' || zget(z_int, 0) == b'+');
                    if zget(z_int, ix) != b'0' || (zget(z_int, ix + 1) != b'x' && zget(z_int, ix + 1) != b'X') {
                        // A decimal integer too big for 64 bits. Convert it the same way as
                        // CAST(x AS REAL), with a single rounding.
                        r = sqlite_atof(z_int).0;
                    }
                    Ok(RuntimeValue::plain(Value::Real(r)))
                }
                JsonInt::Syntax => malformed(),
            }
        }
        JSONB_FLOAT5 | JSONB_FLOAT => {
            if sz == 0 {
                return malformed();
            }
            let (r, rc) = sqlite_atof(p.slice(i + n, sz));
            if rc <= 0 {
                return malformed();
            }
            Ok(RuntimeValue::plain(Value::Real(r)))
        }
        JSONB_TEXTRAW | JSONB_TEXT => Ok(text_result(p.slice(i + n, sz).to_vec())),
        JSONB_TEXT5 | JSONB_TEXTJ => {
            // Translate JSON formatted string into raw text
            let z = p.slice(i + n, sz);
            let mut z_out: Vec<u8> = Vec::with_capacity(sz as usize + 1);
            let mut i_in = 0u32;
            while i_in < sz {
                let c = z[i_in as usize];
                if c == b'\\' {
                    let (v, sz_escape) = unescape_one_char(&z[i_in as usize..], sz - i_in);
                    let z1 = zget(z, i_in as usize + 1);
                    if v == 0 && i_in + sz_escape == sz && (z1 == b'\n' || z1 == b'\r' || z1 == 0xe2) {
                        // A JSON5 line continuation at the end of the string contributes no
                        // characters
                    } else if v <= 0x7f {
                        z_out.push(v as u8);
                    } else if v <= 0x7ff {
                        z_out.push((0xc0 | (v >> 6)) as u8);
                        z_out.push((0x80 | (v & 0x3f)) as u8);
                    } else if v < 0x10000 {
                        z_out.push((0xe0 | (v >> 12)) as u8);
                        z_out.push((0x80 | ((v >> 6) & 0x3f)) as u8);
                        z_out.push((0x80 | (v & 0x3f)) as u8);
                    } else if v == JSON_INVALID_CHAR {
                        // Silently ignore illegal unicode
                    } else {
                        z_out.push((0xf0 | (v >> 18)) as u8);
                        z_out.push((0x80 | ((v >> 12) & 0x3f)) as u8);
                        z_out.push((0x80 | ((v >> 6) & 0x3f)) as u8);
                        z_out.push((0x80 | (v & 0x3f)) as u8);
                    }
                    i_in += sz_escape - 1;
                } else {
                    z_out.push(c);
                }
                i_in += 1;
            }
            Ok(text_result(z_out))
        }
        JSONB_ARRAY | JSONB_OBJECT => {
            if e_mode == 0 {
                e_mode = if cx.flags & JSON_BLOB != 0 { 2 } else { 1 };
            }
            if e_mode == 2 {
                Ok(RuntimeValue::plain(Value::Blob(p.slice(i, sz + n).to_vec())))
            } else {
                return_text_json_from_blob(cx, p.slice(i, sz + n))
            }
        }
        _ => malformed(),
    }
}

/// `jsonInsertIntoBlob()` (`json.c:3787`): `args[0]` is a BLOB that seems likely to be a JSONB.
/// Subsequent arguments come in pairs where each pair contains a JSON path and content to
/// insert or set at that path.
fn insert_into_blob(cx: &mut JsonCtx<'_>, args: &[RuntimeValue], e_edit: u8) -> Result<RuntimeValue> {
    let argc = args.len();
    debug_assert!(argc & 1 == 1);
    let flgs = if argc == 1 { 0 } else { JSON_EDITABLE };
    let Some(mut p) = parse_func_arg(cx, &args[0], flgs)? else {
        return Ok(RuntimeValue::null());
    };
    let mut rc: u32 = 0;
    let mut i = 1;
    while i + 1 < argc {
        if matches!(args[i].value, Value::Null) {
            i += 2;
            continue;
        }
        let z_path = value_text(&args[i]).unwrap_or(Cow::Borrowed(&[]));
        if zget(&z_path, 0) != b'$' {
            return Err(bad_path_error(&z_path, rc));
        }
        let ax = function_arg_to_blob(&args[i + 1])?;
        if zget(&z_path, 1) == 0 {
            if e_edit == JEDIT_REPL || e_edit == JEDIT_SET {
                let n = p.n_blob;
                p.blob_edit(0, n, Some(ax.blob()), ax.n_blob);
            } else if e_edit == JEDIT_AINS {
                rc = JSON_LOOKUP_NOTARRAY;
            } else {
                rc = 0;
            }
        } else {
            p.e_edit = e_edit;
            p.n_ins = ax.n_blob;
            p.a_ins = Some(Arc::new(ax.blob().to_vec()));
            p.delta = 0;
            p.i_depth = 0;
            rc = lookup_step(&mut p, 0, PathPtr::new_at(&z_path, 1), 0);
        }
        if rc == JSON_LOOKUP_NOTFOUND {
            i += 2;
            continue;
        }
        if json_lookup_iserror(rc) {
            return Err(bad_path_error(&z_path, rc));
        }
        i += 2;
    }
    return_parse(cx, &mut p)
}

/// `jsonQuoteFunc()`: json_quote(VALUE)
fn json_quote_func(cx: &mut JsonCtx<'_>, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let mut jx = JsonString::new();
    jx.append_sql_value(&args[0]);
    let r = cx.return_string(&mut jx, None)?;
    Ok(json_subtype(r))
}

/// `jsonArrayFunc()`: json_array(VALUE,...)
fn json_array_func(cx: &mut JsonCtx<'_>, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let mut jx = JsonString::new();
    jx.append_char(b'[');
    for a in args {
        jx.append_separator();
        jx.append_sql_value(a);
    }
    jx.append_char(b']');
    let r = cx.return_string(&mut jx, None)?;
    Ok(json_subtype(r))
}

/// `jsonArrayLengthFunc()`: json_array_length(JSON) / json_array_length(JSON, PATH)
fn json_array_length_func(cx: &mut JsonCtx<'_>, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let Some(mut p) = parse_func_arg(cx, &args[0], 0)? else {
        return Ok(RuntimeValue::null());
    };
    let i;
    if args.len() == 2 {
        let Some(z_path) = value_text(&args[1]) else {
            return Ok(RuntimeValue::null());
        };
        i = lookup_step(
            &mut p,
            0,
            if zget(&z_path, 0) == b'$' { PathPtr::new_at(&z_path, 1) } else { PathPtr::new(b"@") },
            0,
        );
        if json_lookup_iserror(i) {
            if i == JSON_LOOKUP_NOTFOUND {
                // no-op
            } else {
                return Err(bad_path_error(&z_path, i));
            }
            return Ok(RuntimeValue::null());
        }
    } else {
        i = 0;
    }
    let mut cnt = 0i64;
    if (p.at(i) & 0x0f) == JSONB_ARRAY {
        cnt = i64::from(p.array_count(i));
    }
    Ok(RuntimeValue::plain(Value::Integer(cnt)))
}

/// `jsonAllAlphanum()`: true if the string is all alphanumerics and underscores.
fn json_all_alphanum(z: &[u8]) -> bool {
    z.iter().all(|&c| is_alnum(c) || c == b'_')
}

/// Result of [`eval_jsonb_extract_direct`] avoiding `Value` / `RuntimeValue` / `Vec` clones.
/// Byte ranges refer into the input `blob` slice passed to [`eval_jsonb_extract_direct`].
pub enum DirectJsonResult {
    Null,
    Int(i64),
    Real(f64),
    TextRange(usize, usize, u8),
    TextOwned(Vec<u8>, u8),
    BlobRange(usize, usize),
}

/// Zero-copy fast path for 1-argument `jsonb(TEXT)` when argument 0 is a UTF-8 text string:
/// parses `text` directly into JSONB bytes without `RuntimeValue`/`String` cloning or parse-cache
/// locking.
pub fn eval_jsonb_text_direct(text: &[u8], max_len: usize) -> Result<Vec<u8>> {
    if text.is_empty() {
        return Err(err("malformed JSON"));
    }
    let mut p = JsonParse::new();
    p.n_json = text.len() as u32;
    p.z_json = Some(Bytes::Borrowed(text));
    if let Err(m) = p.convert_text_to_blob() {
        if m == "out of memory" {
            return Err(SqliteError::new(ErrorCode::NoMem, m));
        }
        return Err(err(m));
    }
    let n = p.n_blob as usize;
    if n > max_len {
        return Err(SqliteError::new(ErrorCode::TooBig, "string or blob too big"));
    }
    match p.a_blob {
        Bytes::Owned(mut v) => {
            v.truncate(n);
            Ok(v)
        }
        other => Ok(other.as_slice()[..n].to_vec()),
    }
}

/// Zero-copy fast path for 2-argument `json_extract` / `jsonb_extract` / `->` / `->>` when
/// argument 0 is already a JSONB blob (`&[u8]`) and argument 1 is a UTF-8 path (`&[u8]`).
/// Returns `None` if `blob` is not valid JSONB so the caller falls back to text-JSON parsing.
pub fn eval_jsonb_extract_direct(
    blob: &[u8],
    path: &[u8],
    func_name: &str,
    max_len: usize,
) -> Option<Result<DirectJsonResult>> {
    let flags: i32 = if func_name == "->>" {
        JSON_SQL
    } else if func_name == "->" {
        JSON_JSON
    } else if func_name.eq_ignore_ascii_case("json_extract") {
        0
    } else if func_name.eq_ignore_ascii_case("jsonb_extract") {
        JSON_BLOB
    } else {
        return None;
    };
    let mut p = JsonParse::new();
    if !json_arg_is_jsonb(blob, &mut p) {
        return None;
    }
    let j: u32 = if zget(path, 0) == b'$' {
        lookup_step(&mut p, 0, PathPtr::new_at(path, 1), 0)
    } else if (flags & JSON_ABPATH) != 0 {
        let mut jy = JsonString::new();
        if json_all_alphanum(path) {
            jy.append_raw_nz(b".");
            jy.append_raw(path);
        } else if zget(path, 0) == b'[' && path.len() >= 3 && path[path.len() - 1] == b']' {
            jy.append_raw(path);
        } else {
            jy.append_raw_nz(b".\"");
            jy.append_raw(path);
            jy.append_raw_nz(b"\"");
        }
        jy.terminate();
        lookup_step(&mut p, 0, PathPtr::new(&jy.buf), 0)
    } else {
        return Some(Err(bad_path_error(path, 0)));
    };
    if j == JSON_LOOKUP_NOTFOUND {
        return Some(Ok(DirectJsonResult::Null));
    }
    if j >= p.n_blob {
        return Some(Err(bad_path_error(path, j)));
    }
    if flags & JSON_JSON != 0 {
        let mut jz = JsonString::new();
        translate_blob_to_text(&mut p, j, &mut jz);
        if jz.e_err & JSTRING_OOM != 0 {
            return Some(Err(SqliteError::new(ErrorCode::NoMem, "out of memory")));
        }
        if jz.e_err & JSTRING_MALFORMED != 0 {
            return Some(Err(err("malformed JSON")));
        }
        if jz.buf.len() > max_len {
            return Some(Err(SqliteError::new(ErrorCode::TooBig, "string or blob too big")));
        }
        return Some(Ok(DirectJsonResult::TextOwned(jz.buf, JSON_SUBTYPE as u8)));
    }
    let (n, sz) = p.payload_size(j);
    if n == 0 {
        return Some(Err(err("malformed JSON")));
    }
    let tag = p.at(j) & 0x0f;
    let start = (j + n) as usize;
    let end = start + sz as usize;
    match tag {
        JSONB_NULL => {
            if sz != 0 {
                return Some(Err(err("malformed JSON")));
            }
            Some(Ok(DirectJsonResult::Null))
        }
        JSONB_TRUE => {
            if sz != 0 {
                return Some(Err(err("malformed JSON")));
            }
            Some(Ok(DirectJsonResult::Int(1)))
        }
        JSONB_FALSE => {
            if sz != 0 {
                return Some(Err(err("malformed JSON")));
            }
            Some(Ok(DirectJsonResult::Int(0)))
        }
        JSONB_INT5 | JSONB_INT => {
            let z_int = &blob[start..end];
            match json_convert_integer(z_int) {
                JsonInt::Int(v) => Some(Ok(DirectJsonResult::Int(v))),
                JsonInt::Real(mut r) => {
                    let ix = usize::from(zget(z_int, 0) == b'-' || zget(z_int, 0) == b'+');
                    if zget(z_int, ix) != b'0' || (zget(z_int, ix + 1) != b'x' && zget(z_int, ix + 1) != b'X') {
                        r = sqlite_atof(z_int).0;
                    }
                    Some(Ok(DirectJsonResult::Real(r)))
                }
                JsonInt::Syntax => Some(Err(err("malformed JSON"))),
            }
        }
        JSONB_FLOAT5 | JSONB_FLOAT => {
            if sz == 0 {
                return Some(Err(err("malformed JSON")));
            }
            let (r, rc) = sqlite_atof(&blob[start..end]);
            if rc <= 0 {
                return Some(Err(err("malformed JSON")));
            }
            Some(Ok(DirectJsonResult::Real(r)))
        }
        JSONB_TEXTRAW | JSONB_TEXT => {
            if end - start > max_len {
                return Some(Err(SqliteError::new(ErrorCode::TooBig, "string or blob too big")));
            }
            Some(Ok(DirectJsonResult::TextRange(start, end, 0)))
        }
        JSONB_TEXT5 | JSONB_TEXTJ => {
            let mut cx = JsonCtx::new(flags, None);
            match return_from_blob(&mut cx, &p, j, 0) {
                Ok(rv) => match rv.value {
                    Value::Text(s) => Some(Ok(DirectJsonResult::TextOwned(s.into_bytes(), 0))),
                    Value::RawText(b) => Some(Ok(DirectJsonResult::TextOwned(b, 0))),
                    _ => Some(Ok(DirectJsonResult::Null)),
                },
                Err(e) => Some(Err(e)),
            }
        }
        JSONB_ARRAY | JSONB_OBJECT => {
            if flags & JSON_BLOB != 0 {
                let b_start = j as usize;
                let b_end = (j + n + sz) as usize;
                if b_end - b_start > max_len {
                    return Some(Err(SqliteError::new(ErrorCode::TooBig, "string or blob too big")));
                }
                Some(Ok(DirectJsonResult::BlobRange(b_start, b_end)))
            } else {
                let mut jz = JsonString::new();
                translate_blob_to_text(&mut p, j, &mut jz);
                if jz.e_err & JSTRING_OOM != 0 {
                    return Some(Err(SqliteError::new(ErrorCode::NoMem, "out of memory")));
                }
                if jz.e_err & JSTRING_MALFORMED != 0 {
                    return Some(Err(err("malformed JSON")));
                }
                if jz.buf.len() > max_len {
                    return Some(Err(SqliteError::new(ErrorCode::TooBig, "string or blob too big")));
                }
                let subtype = if (flags & (JSON_SQL | JSON_BLOB)) == 0 {
                    JSON_SUBTYPE as u8
                } else {
                    0
                };
                Some(Ok(DirectJsonResult::TextOwned(jz.buf, subtype)))
            }
        }
        _ => Some(Err(err("malformed JSON"))),
    }
}

/// `jsonExtractFunc()` (`json.c:4272`): json_extract(JSON, PATH, ...), `->` and `->>`.
fn json_extract_func(cx: &mut JsonCtx<'_>, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let argc = args.len();
    if argc < 2 {
        return Ok(RuntimeValue::null());
    }
    let Some(mut p) = parse_func_arg(cx, &args[0], 0)? else {
        return Ok(RuntimeValue::null());
    };
    let flags = cx.flags;
    let mut jx = JsonString::new();
    if argc > 2 {
        jx.append_char(b'[');
    }
    for arg in &args[1..] {
        // With a single PATH argument
        let Some(z_path) = value_text(arg) else {
            return Ok(RuntimeValue::null());
        };
        let n_path = z_path.len();
        let j: u32;
        if zget(&z_path, 0) == b'$' {
            j = lookup_step(&mut p, 0, PathPtr::new_at(&z_path, 1), 0);
        } else if (flags & JSON_ABPATH) != 0 {
            // The -> and ->> operators accept abbreviated PATH arguments. This is mostly for
            // compatibility with PostgreSQL, but also for convenience.
            //
            //     NUMBER   ==>  $[NUMBER]     // PG compatible
            //     LABEL    ==>  $.LABEL       // PG compatible
            //     [NUMBER] ==>  $[NUMBER]     // Not PG.  Purely for convenience
            //
            // If the NUMBER is negative, then PG counts from the right of the array:
            //     NUMBER   ==>  $[#NUMBER]    // PG compatible
            let mut jy = JsonString::new();
            if matches!(arg.value, Value::Integer(_)) {
                jy.append_raw_nz(b"[");
                if zget(&z_path, 0) == b'-' {
                    jy.append_raw_nz(b"#");
                }
                jy.append_raw(&z_path);
                jy.append_raw_nz(b"]");
            } else if json_all_alphanum(&z_path) {
                jy.append_raw_nz(b".");
                jy.append_raw(&z_path);
            } else if zget(&z_path, 0) == b'[' && n_path >= 3 && z_path[n_path - 1] == b']' {
                jy.append_raw(&z_path);
            } else {
                jy.append_raw_nz(b".\"");
                jy.append_raw(&z_path);
                jy.append_raw_nz(b"\"");
            }
            jy.terminate();
            j = lookup_step(&mut p, 0, PathPtr::new(&jy.buf), 0);
        } else {
            return Err(bad_path_error(&z_path, 0));
        }
        if j < p.n_blob {
            if argc == 2 {
                if flags & JSON_JSON != 0 {
                    let mut jz = JsonString::new();
                    translate_blob_to_text(&mut p, j, &mut jz);
                    let r = cx.return_string(&mut jz, None)?;
                    debug_assert!(flags & JSON_BLOB == 0);
                    return Ok(json_subtype(r));
                } else {
                    let mut r = return_from_blob(cx, &p, j, 0)?;
                    if (flags & (JSON_SQL | JSON_BLOB)) == 0 && (p.at(j) & 0x0f) >= JSONB_ARRAY {
                        r = json_subtype(r);
                    }
                    return Ok(r);
                }
            } else {
                jx.append_separator();
                translate_blob_to_text(&mut p, j, &mut jx);
            }
        } else if j == JSON_LOOKUP_NOTFOUND {
            if argc == 2 {
                return Ok(RuntimeValue::null()); // Return NULL if not found
            } else {
                jx.append_separator();
                jx.append_raw_nz(b"null");
            }
        } else {
            return Err(bad_path_error(&z_path, j));
        }
    }
    // argc>2
    jx.append_char(b']');
    let r = cx.return_string(&mut jx, None)?;
    if (flags & JSON_BLOB) == 0 {
        Ok(json_subtype(r))
    } else {
        Ok(r)
    }
}

/// `jsonPatchFunc()`: json_patch(JSON1, JSON2)
fn json_patch_func(cx: &mut JsonCtx<'_>, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let Some(mut p_target) = parse_func_arg(cx, &args[0], JSON_EDITABLE)? else {
        return Ok(RuntimeValue::null());
    };
    let Some(p_patch) = parse_func_arg(cx, &args[1], 0)? else {
        return Ok(RuntimeValue::null());
    };
    let rc = merge_patch(&mut p_target, 0, &p_patch, 0, 0);
    if rc == JSON_MERGE_OK {
        return_parse(cx, &mut p_target)
    } else if rc == JSON_MERGE_OOM {
        Err(SqliteError::new(ErrorCode::NoMem, "out of memory"))
    } else if rc == JSON_MERGE_TOODEEP {
        Err(err("JSON nested too deep"))
    } else {
        Err(err("malformed JSON"))
    }
}

/// `jsonObjectFunc()`: json_object(NAME,VALUE,...)
fn json_object_func(cx: &mut JsonCtx<'_>, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    if args.len() & 1 != 0 {
        return Err(err("json_object() requires an even number of arguments"));
    }
    let mut jx = JsonString::new();
    jx.append_char(b'{');
    #[cfg(feature = "x-json-strict-keys")]
    let check_dup = strict_keys_active();
    #[cfg(feature = "x-json-strict-keys")]
    let mut seen_keys: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
    let mut i = 0;
    while i < args.len() {
        if !matches!(args[i].value, Value::Text(_)) {
            return Err(err("json_object() labels must be TEXT"));
        }
        jx.append_separator();
        let z = value_text(&args[i]).unwrap_or(Cow::Borrowed(&[]));
        #[cfg(feature = "x-json-strict-keys")]
        if check_dup && !seen_keys.insert(z.as_ref().to_vec()) {
            return Err(err("malformed JSON"));
        }
        jx.append_string(&z);
        jx.append_char(b':');
        jx.append_sql_value(&args[i + 1]);
        i += 2;
    }
    jx.append_char(b'}');
    let r = cx.return_string(&mut jx, None)?;
    Ok(json_subtype(r))
}

/// `jsonRemoveFunc()`: json_remove(JSON, PATH, ...); also json() and jsonb().
fn json_remove_func(cx: &mut JsonCtx<'_>, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let argc = args.len();
    if argc < 1 {
        return Ok(RuntimeValue::null());
    }
    let Some(mut p) = parse_func_arg(cx, &args[0], if argc > 1 { JSON_EDITABLE } else { 0 })? else {
        return Ok(RuntimeValue::null());
    };
    for arg in &args[1..] {
        let Some(z_path) = value_text(arg) else {
            return Ok(RuntimeValue::null());
        };
        if zget(&z_path, 0) != b'$' {
            return Err(bad_path_error(&z_path, 0));
        }
        if zget(&z_path, 1) == 0 {
            // json_remove(j,'$') returns NULL
            return Ok(RuntimeValue::null());
        }
        p.e_edit = JEDIT_DEL;
        p.delta = 0;
        let rc = lookup_step(&mut p, 0, PathPtr::new_at(&z_path, 1), 0);
        if json_lookup_iserror(rc) {
            if rc == JSON_LOOKUP_NOTFOUND {
                continue; // No-op
            }
            return Err(bad_path_error(&z_path, rc));
        }
    }
    return_parse(cx, &mut p)
}

/// `jsonReplaceFunc()`
fn json_replace_func(cx: &mut JsonCtx<'_>, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    if args.is_empty() {
        return Ok(RuntimeValue::null());
    }
    if (args.len() & 1) == 0 {
        return Err(wrong_num_args("replace"));
    }
    insert_into_blob(cx, args, JEDIT_REPL)
}

/// `jsonSetFunc()`: json_set(), json_insert() and json_array_insert()
fn json_set_func(cx: &mut JsonCtx<'_>, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    const AZ_INS_TYPE: [&str; 3] = ["insert", "set", "array_insert"];
    const A_EDIT_TYPE: [u8; 3] = [JEDIT_INS, JEDIT_SET, JEDIT_AINS];
    let e_ins_type = json_insert_type(cx.flags) as usize;
    if args.is_empty() {
        return Ok(RuntimeValue::null());
    }
    debug_assert!(e_ins_type <= 2);
    let e_ins_type = e_ins_type.min(2);
    if (args.len() & 1) == 0 {
        return Err(wrong_num_args(AZ_INS_TYPE[e_ins_type]));
    }
    insert_into_blob(cx, args, A_EDIT_TYPE[e_ins_type])
}

/// `jsonTypeFunc()`: json_type(JSON) / json_type(JSON, PATH)
fn json_type_func(cx: &mut JsonCtx<'_>, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let Some(mut p) = parse_func_arg(cx, &args[0], 0)? else {
        return Ok(RuntimeValue::null());
    };
    let i;
    if args.len() == 2 {
        let Some(z_path) = value_text(&args[1]) else {
            return Ok(RuntimeValue::null());
        };
        if zget(&z_path, 0) != b'$' {
            return Err(bad_path_error(&z_path, 0));
        }
        i = lookup_step(&mut p, 0, PathPtr::new_at(&z_path, 1), 0);
        if json_lookup_iserror(i) {
            if i == JSON_LOOKUP_NOTFOUND {
                // no-op
                return Ok(RuntimeValue::null());
            }
            return Err(bad_path_error(&z_path, i));
        }
    } else {
        i = 0;
    }
    Ok(RuntimeValue::plain(Value::Text(JSONB_TYPE[(p.at(i) & 0x0f) as usize].to_owned())))
}

/// `jsonPrettyFunc()`: json_pretty(JSON) / json_pretty(JSON, INDENT)
fn json_pretty_func(cx: &mut JsonCtx<'_>, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let Some(mut p) = parse_func_arg(cx, &args[0], 0)? else {
        return Ok(RuntimeValue::null());
    };
    let mut s = JsonString::new();
    let z_indent: Vec<u8> = if args.len() == 1 {
        b"    ".to_vec()
    } else if let Some(z) = value_text(&args[1]) {
        // x.szIndent = strlen(x.zIndent)
        let end = z.iter().position(|&c| c == 0).unwrap_or(z.len());
        z[..end].to_vec()
    } else {
        b"    ".to_vec()
    };
    let mut x = JsonPretty { p_parse: &mut p, z_indent, n_indent: 0 };
    translate_blob_to_pretty_text(&mut x, 0, &mut s);
    cx.return_string(&mut s, None)
}

/// `jsonValidFunc()`: json_valid(JSON) / json_valid(JSON, FLAGS)
fn json_valid_func(cx: &mut JsonCtx<'_>, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let mut flags: u8 = 1;
    let mut res: u8 = 0;
    if args.len() == 2 {
        let f = args_int64(&args[1]);
        if !(1..=15).contains(&f) {
            return Err(err("FLAGS parameter to json_valid() must be between 1 and 15"));
        }
        flags = (f & 0x0f) as u8;
    }
    let mut fall_into_text = true;
    match &args[0].value {
        Value::Null => {
            return Ok(RuntimeValue::null());
        }
        Value::Blob(b) => {
            let mut py = JsonParse::new();
            if json_arg_is_jsonb(b, &mut py) {
                if flags & 0x04 != 0 {
                    // Superficial checking only - accomplished by the jsonArgIsJsonb() call.
                    res = 1;
                } else if flags & 0x08 != 0 {
                    // Strict checking.
                    res = u8::from(0 == py.validity_check(0, py.n_blob, 1));
                }
                #[cfg(feature = "x-json-strict-keys")]
                if res == 1 && strict_keys_active() && jsonb_has_duplicate_object_keys(&py) {
                    res = 0;
                }
                fall_into_text = false;
            }
            // Fall through into interpreting the input as text. (tag-20240123-a)
        }
        _ => {}
    }
    if fall_into_text && (flags & 0x3) != 0 {
        let p = parse_func_arg(cx, &args[0], JSON_KEEPERROR | JSON_NOCACHE)?;
        if let Some(p) = p {
            if p.oom {
                return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
            } else if p.n_err != 0 {
                // no-op
            } else if (flags & 0x02) != 0 || !p.has_nonstd {
                res = 1;
            }
        }
    }
    Ok(RuntimeValue::plain(Value::Integer(i64::from(res))))
}

/// `sqlite3_value_int64()` of a function argument.
fn args_int64(v: &RuntimeValue) -> i64 {
    match &v.value {
        Value::Null => 0,
        Value::Integer(i) => *i,
        Value::Real(r) => {
            // sqlite3VdbeIntValue -> doubleToInt64
            if *r <= -9_223_372_036_854_775_808.0 {
                i64::MIN
            } else if *r >= 9_223_372_036_854_775_807.0 {
                i64::MAX
            } else {
                *r as i64
            }
        }
        other => other.to_integer_lossy(),
    }
}

/// `jsonErrorFunc()`: json_error_position(JSON)
fn json_error_func(_cx: &mut JsonCtx<'_>, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let mut i_err_pos: i64 = 0;
    let mut s = JsonParse::new();
    let is_jsonb = match &args[0].value {
        Value::Blob(b) => json_arg_is_jsonb(b, &mut s),
        _ => false,
    };
    if is_jsonb {
        i_err_pos = i64::from(s.validity_check(0, s.n_blob, 1));
    } else {
        let Some(z) = value_text(&args[0]) else {
            return Ok(RuntimeValue::null()); // NULL input or OOM
        };
        s.n_json = z.len() as u32;
        s.z_json = Some(Bytes::Borrowed(&z));
        if s.convert_text_to_blob().is_err() {
            if s.oom {
                i_err_pos = -1;
            } else {
                // Convert byte-offset s.iErr into a character offset
                let mut k = 0u32;
                while k < s.i_err && zget(&z, k as usize) != 0 {
                    if (zget(&z, k as usize) & 0xc0) != 0x80 {
                        i_err_pos += 1;
                    }
                    k += 1;
                }
                i_err_pos += 1;
            }
        }
    }
    if i_err_pos < 0 {
        return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
    }
    Ok(RuntimeValue::plain(Value::Integer(i_err_pos)))
}

// ---------------------------------------------------------------------------------------------
// Aggregates (json.c:5107)
// ---------------------------------------------------------------------------------------------

/// `json_group_array()`, `jsonb_group_array()`, `json_group_object()` and
/// `jsonb_group_object()`: the `JsonString` aggregate context and its flags.
#[derive(Debug, Clone)]
pub struct JsonGroupAccum {
    is_object: bool,
    flags: i32,
    /// `sqlite3_aggregate_context()`: `None` until the first step
    pstr: Option<JsonString>,
}

impl JsonGroupAccum {
    pub fn new_array(as_blob: bool) -> Self {
        JsonGroupAccum { is_object: false, flags: if as_blob { JSON_BLOB } else { 0 }, pstr: None }
    }

    pub fn new_object(as_blob: bool) -> Self {
        JsonGroupAccum { is_object: true, flags: if as_blob { JSON_BLOB } else { 0 }, pstr: None }
    }

    /// `jsonStringGrow()` limit (json.c:586-598): text results only, JSONB is exempt.
    fn text_limit(&self) -> Option<u64> {
        if self.flags & JSON_BLOB != 0 {
            None
        } else {
            Some(u64::try_from(crate::limits::current_length_limit()).unwrap_or(0))
        }
    }

    /// `jsonArrayStep()` / `jsonObjectStep()`
    pub fn step(&mut self, args: &[RuntimeValue]) -> Result<()> {
        let null = RuntimeValue::null();
        if !self.is_object {
            // jsonArrayStep()
            if self.pstr.is_none() {
                let mut s = JsonString::new();
                s.mx = self.text_limit();
                s.append_char(b'[');
                self.pstr = Some(s);
            } else if let Some(s) = &mut self.pstr {
                if s.buf.len() > 1 {
                    s.append_char(b',');
                }
            }
            let p_str = self.pstr.as_mut().expect("initialized above");
            p_str.append_sql_value(args.first().unwrap_or(&null));
            if let Some(m) = p_str.ctx_err {
                return Err(p_str.result_error_for(m));
            }
            Ok(())
        } else {
            // jsonObjectStep()
            let z = value_text(args.first().unwrap_or(&null));
            let n = z.as_ref().map_or(0, |z| z.iter().position(|&c| c == 0).unwrap_or(z.len()));
            if self.pstr.is_none() {
                let mut s = JsonString::new();
                s.mx = self.text_limit();
                s.append_char(b'{');
                self.pstr = Some(s);
            } else if let Some(s) = &mut self.pstr {
                if s.buf.len() > 1 {
                    s.append_char(b',');
                }
            }
            let p_str = self.pstr.as_mut().expect("initialized above");
            if let Some(z) = z {
                p_str.append_string(&z[..n]);
                p_str.append_char(b':');
                p_str.append_sql_value(args.get(1).unwrap_or(&null));
            } else {
                if let Some(c) = p_str.buf.first_mut() {
                    *c = b'@';
                }
                p_str.append_raw_nz(b"@");
            }
            if let Some(m) = p_str.ctx_err {
                return Err(p_str.result_error_for(m));
            }
            Ok(())
        }
    }

    /// `jsonGroupInverse()`: works for both json_group_array() and json_group_object(). It
    /// removes the first element of the group by searching forward to the first comma (",")
    /// that is not within a string and deleting all text through that comma.
    pub fn inverse(&mut self) {
        let Some(p_str) = &mut self.pstr else { return };
        let z = &p_str.buf;
        let n_used = z.len();
        let mut in_str = false;
        let mut n_nest = 0i32;
        let mut i = 1usize;
        while i < n_used {
            let c = z[i];
            if c == b',' && !in_str && n_nest == 0 {
                break;
            }
            if c == b'"' {
                in_str = !in_str;
            } else if c == b'\\' {
                i += 1;
            } else if !in_str {
                if c == b'{' || c == b'[' {
                    n_nest += 1;
                }
                if c == b'}' || c == b']' {
                    n_nest -= 1;
                }
            }
            i += 1;
        }
        if i < n_used {
            p_str.buf.drain(1..=i);
        } else {
            p_str.buf.truncate(1);
        }
    }

    /// `jsonArrayCompute()` / `jsonObjectCompute()`: the result of `xValue` (not final) and of
    /// `xFinalize`.
    pub fn compute(&self) -> Result<RuntimeValue> {
        if !self.is_object { self.array_compute() } else { self.object_compute() }
    }

    fn array_compute(&self) -> Result<RuntimeValue> {
        let flags = self.flags;
        if let Some(src) = &self.pstr {
            let mut p_str = src.clone();
            // json.c:5144-5145: jsonAppendRawNZ(pStr, "]", 2) copies the zero terminator too,
            // then jsonStringTrimOneChar() drops it.
            p_str.append_raw_nz(b"]\0");
            p_str.buf.pop();
            if p_str.e_err != 0 {
                return Err(p_str.result_error());
            } else if flags & JSON_BLOB != 0 {
                return json_return_string_as_blob(&p_str);
            }
            Ok(json_subtype(RuntimeValue::from_utf8_text(p_str.buf)))
        } else if flags & JSON_BLOB != 0 {
            const EMPTY_ARRAY: u8 = 0x0b;
            Ok(RuntimeValue::with_subtype(Value::Blob(vec![EMPTY_ARRAY]), JSON_SUBTYPE))
        } else {
            Ok(json_subtype(RuntimeValue::plain(Value::Text("[]".to_owned()))))
        }
    }

    fn object_compute(&self) -> Result<RuntimeValue> {
        let flags = self.flags;
        if let Some(src) = &self.pstr {
            let mut p_str = src.clone();
            // json.c:5278-5279: jsonAppendRawNZ(pOgStr, "}", 2) + jsonStringTrimOneChar().
            p_str.append_raw_nz(b"}\0");
            p_str.buf.pop();
            if p_str.e_err != 0 {
                if p_str.e_err & (JSTRING_OOM | JSTRING_TOODEEP | JSTRING_MALFORMED) == 0 {
                    // json.c:5276-5286: the "}" is appended while `pStr->pCtx` still is the
                    // context of the last xStep call, so a refused growth (JSTRING_ERR) reports
                    // TOOBIG to that context and the final result stays NULL (jsonReturnString
                    // has nothing to report).
                    return Ok(RuntimeValue::null());
                }
                return Err(p_str.result_error());
            }
            if p_str.buf.first() != Some(&b'{') {
                // The string contains null entries that need to be removed. Fix up the
                // string by changing the initial "@" flag back to to "{" and removing all
                // subsequence "@" entries, with their associated comma delimeters.
                let n_used = p_str.buf.len();
                let mut in_str = false;
                let mut out: Vec<u8> = Vec::with_capacity(n_used);
                out.push(b'{');
                let mut i = 1usize;
                while i < n_used {
                    let c = p_str.buf[i];
                    if c == b'"' {
                        in_str = !in_str;
                        out.push(b'"');
                    } else if c == b'\\' {
                        out.push(b'\\');
                        i += 1;
                        out.push(zget(&p_str.buf, i));
                    } else if c == b'@' && !in_str {
                        debug_assert!(i + 1 < n_used);
                        if zget(&p_str.buf, i + 1) == b',' {
                            i += 1;
                        } else if out.last() == Some(&b',') {
                            out.pop();
                        }
                    } else {
                        out.push(c);
                    }
                    i += 1;
                }
                p_str.buf = out;
            }
            if flags & JSON_BLOB != 0 {
                return json_return_string_as_blob(&p_str);
            }
            Ok(json_subtype(RuntimeValue::from_utf8_text(p_str.buf)))
        } else if flags & JSON_BLOB != 0 {
            const EMPTY_OBJECT: u8 = 0x0c;
            Ok(RuntimeValue::with_subtype(Value::Blob(vec![EMPTY_OBJECT]), JSON_SUBTYPE))
        } else {
            Ok(json_subtype(RuntimeValue::plain(Value::Text("{}".to_owned()))))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Function registration (json.c:5531)
// ---------------------------------------------------------------------------------------------

type JsonFn = fn(&mut JsonCtx<'_>, &[RuntimeValue]) -> Result<RuntimeValue>;

/// `aJsonFunc[]`: the SQL function name (in upper case) -> the implementation and the flags
/// of `JFUNCTION()`'s `iArg|bJsonB*JSON_BLOB`.
fn json_function_def(upper: &str) -> Option<(JsonFn, i32)> {
    Some(match upper {
        "JSON" => (json_remove_func, 0),
        "JSONB" => (json_remove_func, JSON_BLOB),
        "JSON_ARRAY" => (json_array_func, 0),
        "JSONB_ARRAY" => (json_array_func, JSON_BLOB),
        "JSON_ARRAY_INSERT" => (json_set_func, JSON_AINS),
        "JSONB_ARRAY_INSERT" => (json_set_func, JSON_AINS | JSON_BLOB),
        "JSON_ARRAY_LENGTH" => (json_array_length_func, 0),
        "JSON_ERROR_POSITION" => (json_error_func, 0),
        "JSON_EXTRACT" => (json_extract_func, 0),
        "JSONB_EXTRACT" => (json_extract_func, JSON_BLOB),
        "->" => (json_extract_func, JSON_JSON),
        "->>" => (json_extract_func, JSON_SQL),
        "JSON_INSERT" => (json_set_func, 0),
        "JSONB_INSERT" => (json_set_func, JSON_BLOB),
        "JSON_OBJECT" => (json_object_func, 0),
        "JSONB_OBJECT" => (json_object_func, JSON_BLOB),
        "JSON_PATCH" => (json_patch_func, 0),
        "JSONB_PATCH" => (json_patch_func, JSON_BLOB),
        "JSON_PRETTY" => (json_pretty_func, 0),
        "JSON_QUOTE" => (json_quote_func, 0),
        "JSON_REMOVE" => (json_remove_func, 0),
        "JSONB_REMOVE" => (json_remove_func, JSON_BLOB),
        "JSON_REPLACE" => (json_replace_func, 0),
        "JSONB_REPLACE" => (json_replace_func, JSON_BLOB),
        "JSON_SET" => (json_set_func, JSON_ISSET),
        "JSONB_SET" => (json_set_func, JSON_ISSET | JSON_BLOB),
        "JSON_TYPE" => (json_type_func, 0),
        "JSON_VALID" => (json_valid_func, 0),
        _ => return None,
    })
}

/// The names [`json_function_def`] knows, for a lookup that does not allocate.
const JSON_FUNCTION_NAMES: [&str; 28] = [
    "JSON", "JSONB", "JSON_ARRAY", "JSONB_ARRAY", "JSON_ARRAY_INSERT", "JSONB_ARRAY_INSERT",
    "JSON_ARRAY_LENGTH", "JSON_ERROR_POSITION", "JSON_EXTRACT", "JSONB_EXTRACT", "->", "->>",
    "JSON_INSERT", "JSONB_INSERT", "JSON_OBJECT", "JSONB_OBJECT", "JSON_PATCH", "JSONB_PATCH",
    "JSON_PRETTY", "JSON_QUOTE", "JSON_REMOVE", "JSONB_REMOVE", "JSON_REPLACE", "JSONB_REPLACE",
    "JSON_SET", "JSONB_SET", "JSON_TYPE", "JSON_VALID",
];

/// True if `name` (any case) is a built-in JSON scalar function; no allocation, so the statement
/// host can test every built-in call cheaply.
pub fn is_json_function_name(name: &str) -> bool {
    match name.as_bytes().first() {
        Some(b'j' | b'J' | b'-') => JSON_FUNCTION_NAMES.iter().any(|n| n.eq_ignore_ascii_case(name)),
        _ => false,
    }
}

/// `JFUNCTION()`'s `bWS` and `bRS` of the built-in JSON scalar function `upper`: whether it calls
/// `sqlite3_result_subtype()` (`SQLITE_RESULT_SUBTYPE`) and whether it reads argument subtypes
/// (`SQLITE_SUBTYPE`).
pub fn json_subtype_flags(upper: &str) -> Option<(bool, bool)> {
    Some(match upper {
        "JSON" | "JSON_EXTRACT" | "->" | "JSON_PATCH" | "JSON_REMOVE" => (true, false),
        "JSONB" | "JSONB_EXTRACT" | "->>" | "JSONB_PATCH" | "JSONB_REMOVE" => (false, false),
        "JSON_ARRAY" | "JSONB_ARRAY" | "JSON_OBJECT" | "JSONB_OBJECT" | "JSON_QUOTE"
        | "JSON_ARRAY_INSERT" | "JSON_INSERT" | "JSON_REPLACE" | "JSON_SET" => (true, true),
        "JSONB_ARRAY_INSERT" | "JSONB_INSERT" | "JSONB_REPLACE" | "JSONB_SET" => (false, true),
        "JSON_ARRAY_LENGTH" | "JSON_ERROR_POSITION" | "JSON_PRETTY" | "JSON_TYPE" | "JSON_VALID" => {
            (false, false)
        }
        _ => return None,
    })
}

/// The user-data flags of the built-in JSON scalar function `upper`, if it is one.
pub fn json_function_flags(upper: &str) -> Option<i32> {
    json_function_def(upper).map(|(_, f)| f)
}

/// Call the built-in JSON scalar function `upper` (upper-case name) with `args`; `None` when
/// `upper` is not a JSON function. `cache` is the statement's auxdata slot for the parse cache
/// (`sqlite3_get_auxdata(ctx, JSON_CACHE_ID)`).
pub fn call_json_function(upper: &str, args: &[RuntimeValue], cache: Option<&mut JsonCache>) -> Option<Result<RuntimeValue>> {
    let (f, flags) = json_function_def(upper)?;
    let mut cx = JsonCtx::new(flags, cache);
    Some(f(&mut cx, args))
}

/// [`call_json_function`] with the parse cache of the statement running the call
/// ([`JsonCacheScope`]).
pub fn call_json_function_cached(upper: &str, args: &[RuntimeValue]) -> Option<Result<RuntimeValue>> {
    match current_cache() {
        Some(h) => {
            let mut guard = h.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            call_json_function(upper, args, Some(&mut guard))
        }
        None => call_json_function(upper, args, None),
    }
}

// ---------------------------------------------------------------------------------------------
// Adapters for the legacy engine (not part of json.c)
// ---------------------------------------------------------------------------------------------

/// `->` / `->>` over plain values, for callers outside the VDBE.
pub fn eval_json_arrow(lhs: &Value, rhs: &Value, as_sql: bool) -> Result<RuntimeValue> {
    let args = [RuntimeValue::plain(lhs.clone()), RuntimeValue::plain(rhs.clone())];
    let mut cx = JsonCtx::new(if as_sql { JSON_SQL } else { JSON_JSON }, None);
    json_extract_func(&mut cx, &args)
}

/// `->` / `->>` with a path given as text.
pub fn eval_json_arrow_path_str(lhs: &Value, rhs_path: &str, as_sql: bool) -> Result<RuntimeValue> {
    eval_json_arrow(lhs, &Value::Text(rhs_path.to_owned()), as_sql)
}

/// A constant path of `->` / `->>`.
#[derive(Debug, Clone)]
pub struct CompiledJsonArrowPath {
    path: Value,
}

impl CompiledJsonArrowPath {
    pub fn compile(rhs_path: &str) -> Self {
        CompiledJsonArrowPath { path: Value::Text(rhs_path.to_owned()) }
    }

    pub fn eval_value(&self, lhs: &Value, as_sql: bool) -> Result<RuntimeValue> {
        eval_json_arrow(lhs, &self.path, as_sql)
    }

    pub fn eval_raw_field(&self, field: crate::RawField<'_>, enc: crate::TextEncoding, as_sql: bool) -> Result<RuntimeValue> {
        let v = match field {
            crate::RawField::Null => Value::Null,
            crate::RawField::Int(i) => Value::Integer(i),
            crate::RawField::Float(f) => Value::Real(f),
            crate::RawField::Blob(b) => Value::Blob(b.to_vec()),
            crate::RawField::Text(b) => Value::Text(enc.decode_bytes(b)),
        };
        self.eval_value(&v, as_sql)
    }
}

/// `json_dedup(X)` (`x-json-strict-keys`, U-B07): accepts JSON/JSONB with duplicate object keys
/// and returns canonical minified JSON text where duplicate keys at each object level are
/// collapsed using last-value-wins semantics.
#[cfg(feature = "x-json-strict-keys")]
pub fn json_dedup_value(arg: &RuntimeValue) -> Result<RuntimeValue> {
    let _allow_dup = JsonStrictKeysScope::enter(false);
    let mut cx = JsonCtx::new(0, None);
    let Some(mut p) = parse_func_arg(&mut cx, arg, JSON_NOCACHE)? else {
        return Ok(RuntimeValue::null());
    };
    let mut out = JsonString::new();
    p.delta = 0;
    translate_blob_to_text_dedup(&mut p, 0, &mut out);
    let r = cx.return_string(&mut out, None)?;
    Ok(json_subtype(r))
}

/// `jsonb(X)` into `out`; false when the result is NULL.
pub fn eval_jsonb_value_into(val: &Value, out: &mut Vec<u8>) -> Result<bool> {
    let args = [RuntimeValue::plain(val.clone())];
    let mut cx = JsonCtx::new(JSON_BLOB, None);
    match json_remove_func(&mut cx, &args)?.value {
        Value::Blob(b) => {
            *out = b;
            Ok(true)
        }
        _ => Ok(false),
    }
}
