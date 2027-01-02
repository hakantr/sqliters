//! The `json_each` / `json_tree` / `jsonb_each` / `jsonb_tree` cursor (`json.c:5393`): the port
//! of `JsonEachCursor` and the `jsonEach*` methods of the virtual table module.
#![forbid(unsafe_code)]

use std::borrow::Cow;

use super::funcs::{bad_path_error, return_from_blob};
use super::*;
use crate::{ErrorCode, Result, SqliteError, Value};

/// Column numbers of the json_each table (`json.c:5463`).
pub const JEACH_KEY: i32 = 0;
pub const JEACH_VALUE: i32 = 1;
pub const JEACH_TYPE: i32 = 2;
pub const JEACH_ATOM: i32 = 3;
pub const JEACH_ID: i32 = 4;
pub const JEACH_PARENT: i32 = 5;
pub const JEACH_FULLKEY: i32 = 6;
pub const JEACH_PATH: i32 = 7;
/// The xBestIndex method assumes that the JSON and ROOT columns are the last two columns in the
/// table.
pub const JEACH_JSON: i32 = 8;
pub const JEACH_ROOT: i32 = 9;

/// `JsonParent` (`json.c:5393`)
#[derive(Debug, Clone, Copy, Default)]
struct JsonParent {
    /// Start of object or array
    i_head: u32,
    /// Start of the value
    i_value: u32,
    /// First byte past the end
    i_end: u32,
    /// Length of path
    n_path: u32,
    /// Key for JSONB_ARRAY
    i_key: i64,
}

/// `JsonEachCursor` (`json.c:5401`)
#[derive(Debug)]
pub struct JsonEachCursor {
    /// The rowid
    i_rowid: u32,
    /// Index in sParse.aBlob[] of current row
    i: u32,
    /// EOF when i equals or exceeds this value
    i_end: u32,
    /// Size of the root path in bytes
    n_root: u32,
    /// Array index of the root, if it is an element
    i_root_key: u32,
    /// Type of the container for element i
    e_type: u8,
    /// True for json_tree(). False for json_each()
    b_recursive: bool,
    /// 1 for json_each(). 2 for jsonb_each()
    e_mode: u8,
    /// Parent elements of i; `nParent` is its length
    a_parent: Vec<JsonParent>,
    /// Current path
    path: JsonString,
    /// Parse of the input JSON
    s_parse: JsonParse<'static>,
}

/// `jsonAppendPathName()` (`json.c:5599`): append the path name for the current element to
/// `path`.
fn append_path_name(
    e_type: u8,
    s_parse: &JsonParse<'_>,
    i: u32,
    i_key: i64,
    path: &mut JsonString,
) {
    debug_assert!(e_type == JSONB_ARRAY || e_type == JSONB_OBJECT);
    if e_type == JSONB_ARRAY {
        path.append_raw(format!("[{i_key}]").as_bytes());
    } else {
        let (n, sz) = s_parse.payload_size(i);
        let k = i + n;
        let z = s_parse.slice(k, sz);
        let need_quote = sz == 0 || !is_alpha(z[0]) || z.iter().any(|&c| !is_alnum(c));
        if need_quote {
            let e_label = s_parse.at(i) & 0x0f;
            path.append_raw(b".\"");
            let mut ii = 0usize;
            while ii < sz as usize {
                let mut c = z[ii];
                if c == b'\\' && e_label != JSONB_TEXTRAW && ii + 1 < sz as usize {
                    path.append_char(c);
                    ii += 1;
                    c = z[ii];
                } else if c == b'"' || c == b'\\' {
                    path.append_char(b'\\');
                }
                path.append_char(c);
                ii += 1;
            }
            path.append_char(b'"');
            path.terminate();
        } else {
            // jsonPrintf(sz+2, &p->path, ".%.*s", sz, z): "%.*s" stops at a NUL
            let end = z.iter().position(|&c| c == 0).unwrap_or(z.len());
            path.append_raw(b".");
            path.append_raw(&z[..end]);
        }
    }
}

impl JsonEachCursor {
    /// `jsonEachOpen()`: `e_mode` is 1 for json_each()/json_tree(), 2 for the jsonb_ variants.
    pub fn new(e_mode: u8, b_recursive: bool) -> Self {
        JsonEachCursor {
            i_rowid: 0,
            i: 0,
            i_end: 0,
            n_root: 0,
            i_root_key: 0,
            e_type: 0,
            b_recursive,
            e_mode,
            a_parent: Vec::new(),
            path: JsonString::new(),
            s_parse: JsonParse::new(),
        }
    }

    /// `jsonEachCursorReset()`: reset a JsonEachCursor back to its original state.
    fn cursor_reset(&mut self) {
        self.s_parse.reset();
        self.path.reset();
        // json.c:5584 (trunk 7d7f091): clear error state on cursor reset
        self.path.clear_error();
        self.a_parent = Vec::new();
        self.i_rowid = 0;
        self.i = 0;
        self.i_end = 0;
        self.e_type = 0;
    }

    /// `jsonEachEof()`: true if the cursor has been advanced off the end of the JSON object.
    pub fn eof(&self) -> bool {
        self.i >= self.i_end
    }

    /// `jsonSkipLabel()`: if the cursor is currently pointing at the label of a object entry,
    /// return the index of the value. For all other cases, return the current pointer
    /// position, which is the value.
    fn skip_label(&self) -> u32 {
        if self.e_type == JSONB_OBJECT {
            let (n, mut sz) = self.s_parse.payload_size(self.i);
            sz = sz.wrapping_add(self.i).wrapping_add(n);
            if sz >= self.s_parse.n_blob {
                sz = self.i;
            }
            sz
        } else {
            self.i
        }
    }

    /// `jsonEachMalformedInput()`: report a "malformed JSON" error against the cursor.
    fn malformed_input(&mut self) -> SqliteError {
        self.cursor_reset();
        SqliteError::new(ErrorCode::Error, "malformed JSON")
    }

    /// `jsonEachNext()`: advance the cursor to the next element.
    pub fn next(&mut self) -> Result<()> {
        if self.b_recursive {
            let mut level_change = false;
            let i = self.skip_label();
            let x = self.s_parse.at(i) & 0x0f;
            let (n, sz) = self.s_parse.payload_size(i);
            if n == 0 {
                return Err(self.malformed_input());
            }
            if x == JSONB_OBJECT || x == JSONB_ARRAY {
                level_change = true;
                let p_parent = JsonParent {
                    i_head: self.i,
                    i_value: i,
                    i_end: i + n + sz,
                    i_key: -1,
                    n_path: self.path.buf.len() as u32,
                };
                if self.e_type != 0 && !self.a_parent.is_empty() {
                    let key = self.a_parent[self.a_parent.len() - 1].i_key;
                    append_path_name(self.e_type, &self.s_parse, self.i, key, &mut self.path);
                }
                self.a_parent.push(p_parent);
                self.i = i + n;
            } else {
                self.i = i + n + sz;
            }
            while let Some(last) = self.a_parent.last() {
                if self.i < last.i_end {
                    break;
                }
                let popped = self.a_parent.pop().unwrap_or_default();
                self.path.buf.truncate(popped.n_path as usize);
                level_change = true;
            }
            if level_change {
                if let Some(p_parent) = self.a_parent.last() {
                    let i_val = p_parent.i_value;
                    self.e_type = self.s_parse.at(i_val) & 0x0f;
                } else {
                    self.e_type = 0;
                }
            }
        } else {
            let i = self.skip_label();
            let (n, sz) = self.s_parse.payload_size(i);
            if n == 0 {
                return Err(self.malformed_input());
            }
            self.i = i + n + sz;
        }
        if self.e_type == JSONB_ARRAY {
            if let Some(last) = self.a_parent.last_mut() {
                last.i_key += 1;
            }
        }
        self.i_rowid += 1;
        Ok(())
    }

    /// `jsonEachPathLength()`: length of the path for rowid==0 in bRecursive mode.
    fn path_length(&self) -> usize {
        let mut n = self.path.buf.len();
        let z = &self.path.buf;
        if self.i_rowid == 0 && self.b_recursive && n >= 2 {
            while n > 1 {
                n -= 1;
                if z[n] == b'[' || z[n] == b'.' {
                    debug_assert!(self.s_parse.e_edit == 0);
                    let mut view = JsonParse::from_blob(self.s_parse.blob());
                    let x = lookup_step(&mut view, 0, PathPtr::new_at(&z[..n], 1), 0);
                    if !json_lookup_iserror(x) {
                        break;
                    }
                }
            }
        }
        n
    }

    /// `jsonEachColumn()`: the value of a column, with its subtype.
    pub fn column_rt(&self, i_column: i32) -> Result<RuntimeValue> {
        let mut cx = JsonCtx::new(0, None);
        let n_parent = self.a_parent.len();
        let plain = |v: Value| Ok(RuntimeValue::plain(v));
        match i_column {
            JEACH_KEY => {
                if n_parent == 0 {
                    // The root row of json_tree() with a ROOT path argument. Use the key found
                    // by the path lookup rather than reparsing the path.
                    if self.n_root == 1 || !self.b_recursive {
                        return plain(Value::Null);
                    }
                    if self.e_type == JSONB_OBJECT {
                        let r = return_from_blob(&mut cx, &self.s_parse, self.i, 1)?;
                        return Ok(r);
                    }
                    debug_assert!(self.e_type == JSONB_ARRAY);
                    return plain(Value::Integer(i64::from(self.i_root_key)));
                }
                if self.e_type == JSONB_OBJECT {
                    let r = return_from_blob(&mut cx, &self.s_parse, self.i, 1)?;
                    Ok(r)
                } else if self.e_type == JSONB_ARRAY {
                    plain(Value::Integer(self.a_parent[n_parent - 1].i_key))
                } else {
                    Err(SqliteError::new(ErrorCode::Error, "malformed JSON"))
                }
            }
            JEACH_VALUE => {
                let i = self.skip_label();
                let mut r = return_from_blob(&mut cx, &self.s_parse, i, i32::from(self.e_mode))?;
                if (self.s_parse.at(i) & 0x0f) >= JSONB_ARRAY {
                    r.subtype = JSON_SUBTYPE as u8;
                }
                Ok(r)
            }
            JEACH_TYPE => {
                let i = self.skip_label();
                let e_type = self.s_parse.at(i) & 0x0f;
                plain(Value::Text(JSONB_TYPE[e_type as usize].to_owned()))
            }
            JEACH_ATOM => {
                let i = self.skip_label();
                if (self.s_parse.at(i) & 0x0f) < JSONB_ARRAY {
                    let r = return_from_blob(&mut cx, &self.s_parse, i, 1)?;
                    return Ok(r);
                }
                plain(Value::Null)
            }
            JEACH_ID => plain(Value::Integer(i64::from(self.i))),
            JEACH_PARENT => {
                if n_parent > 0 && self.b_recursive {
                    return plain(Value::Integer(i64::from(self.a_parent[n_parent - 1].i_head)));
                }
                plain(Value::Null)
            }
            JEACH_FULLKEY => {
                // The path is extended with the current element's name in a scratch copy
                // (C appends and then restores nUsed).
                let mut full = self.path.clone();
                if n_parent != 0 {
                    let key = self.a_parent[n_parent - 1].i_key;
                    append_path_name(self.e_type, &self.s_parse, self.i, key, &mut full);
                }
                plain(Value::from_utf8_or_raw(full.buf))
            }
            JEACH_PATH => {
                let n = self.path_length();
                plain(Value::from_utf8_or_raw(self.path.buf[..n].to_vec()))
            }
            JEACH_JSON => {
                if self.s_parse.z_json.is_none() {
                    plain(Value::Blob(self.s_parse.blob().to_vec()))
                } else {
                    // sqlite3_result_text(ctx, zJson, -1): up to the first NUL
                    let z = self.s_parse.zjson();
                    let end = z.iter().position(|&c| c == 0).unwrap_or(z.len());
                    plain(Value::from_utf8_or_raw(z[..end].to_vec()))
                }
            }
            _ => {
                // JEACH_ROOT
                let n = (self.n_root as usize).min(self.path.buf.len());
                plain(Value::from_utf8_or_raw(self.path.buf[..n].to_vec()))
            }
        }
    }

    /// The value of a column and its subtype.
    pub fn column(&self, i_column: i32) -> Result<(Value, u8)> {
        let r = self.column_rt(i_column)?;
        Ok((r.value, r.subtype))
    }

    /// The bytes of a TEXT column value that are not valid UTF-8 (a JSON string can hold a
    /// lone surrogate, which `jsonReturnFromBlob()` writes as 3 bytes).
    pub fn column_raw_text(&self, i_column: i32) -> Option<Vec<u8>> {
        if !matches!(i_column, JEACH_KEY | JEACH_VALUE | JEACH_ATOM) {
            return None;
        }
        let r = self.column_rt(i_column).ok()?;
        r.raw_utf8_text().map(<[u8]>::to_vec)
    }

    /// The subtype `jsonEachColumn()` sets on `i_column`.
    pub fn column_subtype(&self, i_column: i32) -> u8 {
        if i_column == JEACH_VALUE {
            let i = self.skip_label();
            if (self.s_parse.at(i) & 0x0f) >= JSONB_ARRAY {
                return JSON_SUBTYPE as u8;
            }
        }
        0
    }

    /// `jsonEachRowid()`
    pub fn rowid(&self) -> i64 {
        i64::from(self.i_rowid)
    }

    /// `jsonEachFilter()`: start a search on a new JSON string. `idx_num` is 0 (no JSON), 1
    /// (JSON only) or 3 (JSON and ROOT).
    pub fn filter(&mut self, idx_num: i32, args: &[Value]) -> Result<()> {
        self.cursor_reset();
        if idx_num == 0 {
            return Ok(());
        }
        self.s_parse = JsonParse::new();
        let arg0 = args.first().cloned().unwrap_or(Value::Null);
        let mut is_jsonb = false;
        if let Value::Blob(b) = &arg0 {
            let mut tmp = JsonParse::new();
            if json_arg_is_jsonb(b, &mut tmp) {
                // We have JSONB
                self.s_parse.a_blob = Bytes::Owned(b.clone());
                self.s_parse.n_blob = b.len() as u32;
                is_jsonb = true;
            }
        }
        if !is_jsonb {
            let rv = crate::RuntimeValue::plain(arg0);
            let Some(z) = value_text(&rv) else {
                self.i = 0;
                self.i_end = 0;
                return Ok(());
            };
            self.s_parse.n_json = z.len() as u32;
            self.s_parse.z_json = Some(Bytes::Owned(match z {
                Cow::Borrowed(b) => b.to_vec(),
                Cow::Owned(v) => v,
            }));
            if let Err(m) = self.s_parse.convert_text_to_blob() {
                if m == "out of memory" {
                    return Err(SqliteError::new(ErrorCode::NoMem, m));
                }
                return Err(self.malformed_input());
            }
        }
        let i: u32;
        if idx_num == 3 {
            let root_rv = crate::RuntimeValue::plain(args.get(1).cloned().unwrap_or(Value::Null));
            let Some(z_root_full) = value_text(&root_rv) else {
                return Ok(());
            };
            let end = z_root_full.iter().position(|&c| c == 0).unwrap_or(z_root_full.len());
            let z_root = &z_root_full[..end];
            if zget(z_root, 0) != b'$' {
                let e = bad_path_error(z_root, 0);
                self.cursor_reset();
                return Err(e);
            }
            self.n_root = z_root.len() as u32;
            if zget(z_root, 1) == 0 {
                i = 0;
                self.i = 0;
                self.e_type = 0;
            } else {
                i = lookup_step(&mut self.s_parse, 0, PathPtr::new_at(z_root, 1), 0);
                if json_lookup_iserror(i) {
                    if i == JSON_LOOKUP_NOTFOUND {
                        self.i = 0;
                        self.e_type = 0;
                        self.i_end = 0;
                        return Ok(());
                    }
                    let e = bad_path_error(z_root, 0);
                    self.cursor_reset();
                    return Err(e);
                }
                if self.s_parse.i_label != 0 {
                    self.i = self.s_parse.i_label;
                    self.e_type = JSONB_OBJECT;
                } else {
                    self.i = i;
                    self.e_type = JSONB_ARRAY;
                    self.i_root_key = self.s_parse.i_array_idx;
                }
            }
            self.path.append_raw(z_root);
        } else {
            i = 0;
            self.i = 0;
            self.e_type = 0;
            self.n_root = 1;
            self.path.append_raw(b"$");
        }
        // json.c:6026 (trunk 7d7f091): early OOM detection when root path append fails
        if self.path.e_err != 0 {
            return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
        }
        let (n, sz) = self.s_parse.payload_size(i);
        self.i_end = i + n + sz;
        if (self.s_parse.at(i) & 0x0f) >= JSONB_ARRAY && !self.b_recursive {
            self.i = i + n;
            self.e_type = self.s_parse.at(i) & 0x0f;
            self.a_parent = vec![JsonParent { i_key: 0, i_end: self.i_end, i_head: self.i, i_value: i, n_path: 0 }];
        }
        Ok(())
    }
}
