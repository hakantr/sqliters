//! The session extension (`SQLITE_ENABLE_SESSION`), ported from `ext/session/sqlite3session.c`.
//!
//! This module holds the byte-level changeset machinery: the record format helpers, the
//! changeset iterator (`sqlite3changeset_start/next/op/pk/old/new/finalize`) and
//! `sqlite3changeset_invert`. The function and field names follow the C source so that each
//! block can be compared with it; C line numbers in the comments are those of
//! `ext/session/sqlite3session.c`.
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicUsize, Ordering};

use sqliters_types::Value;

pub mod apply;
pub mod changegroup;
pub mod rebaser;
pub mod record;
pub use record::Session;

// sqlite3.h result codes the module returns (the C functions return `int`).
pub const SQLITE_OK: i32 = 0;
pub const SQLITE_NOMEM: i32 = 7;
pub const SQLITE_CORRUPT: i32 = 11;
pub const SQLITE_MISUSE: i32 = 21;
pub const SQLITE_RANGE: i32 = 25;
pub const SQLITE_ROW: i32 = 100;
pub const SQLITE_DONE: i32 = 101;

pub const SQLITE_DELETE: u8 = 9;
pub const SQLITE_INSERT: u8 = 18;
pub const SQLITE_UPDATE: u8 = 23;

// sqlite3.h fundamental datatypes
const SQLITE_INTEGER: u8 = 1;
const SQLITE_FLOAT: u8 = 2;
const SQLITE_TEXT: u8 = 3;
const SQLITE_BLOB: u8 = 4;
const SQLITE_NULL: u8 = 5;

/// `SQLITE_CHANGESETSTART_INVERT`
pub const SQLITE_CHANGESETSTART_INVERT: i32 = 0x0002;

/// `SESSIONS_STRM_CHUNK_SIZE` (line 20): 64 in a `SQLITE_TEST` build (the test binaries set
/// it), else 1024. `sqlite3session_config(SQLITE_SESSION_CONFIG_STRMSIZE)` changes it.
static SESSIONS_STRM_CHUNK_SIZE: AtomicUsize = AtomicUsize::new(1024);

/// `sessions_strm_chunk_size` (line 30)
pub fn strm_chunk_size() -> usize {
    SESSIONS_STRM_CHUNK_SIZE.load(Ordering::Relaxed)
}

/// Sets `sessions_strm_chunk_size`.
pub fn set_strm_chunk_size(n: usize) {
    SESSIONS_STRM_CHUNK_SIZE.store(n, Ordering::Relaxed);
}

/// `xInput(pIn, pData, &nData)`: fills `buf` (`nData` is its length on entry) and returns
/// the result code and the number of bytes written (0 at the end of the input).
pub type XInput = Box<dyn FnMut(&mut [u8]) -> (i32, usize)>;
/// `xOutput(pOut, pData, nData)`: returns a result code.
pub type XOutput<'a> = &'a mut dyn FnMut(&[u8]) -> i32;

// ---------------------------------------------------------------------------------------------
// Varints and integers (lines 333-421)
// ---------------------------------------------------------------------------------------------

/// `sessionVarintPut()`: appends the SQLite varint of `v` (`putVarint32`).
pub fn session_varint_put(out: &mut Vec<u8>, v: i32) {
    sqliters_types::varint::push_varint(out, v as u32 as u64);
}

/// `sessionVarintGet()`: reads a varint from the start of `a` (at least 9 readable bytes are
/// assumed, zero padded as `sessionVarintGetSafe()` does); returns `(value & 0x7FFFFFFF,
/// bytes read)`.
pub fn session_varint_get(a: &[u8]) -> (i32, usize) {
    let mut pad = [0u8; 9];
    let n = a.len().min(9);
    pad[..n].copy_from_slice(&a[..n]);
    match sqliters_types::varint::get_varint(&pad) {
        Ok((v, len)) => {
            // getVarint32(): "(u32)" of a value that does not fit is 0xffffffff
            let v32 = if v > 0xffff_ffff { 0xffff_ffff } else { v as u32 };
            ((v32 & 0x7fff_ffff) as i32, len)
        }
        Err(_) => (0, 1),
    }
}

/// `sessionGetI64()`: 64-bit big-endian integer
pub fn session_get_i64(a: &[u8]) -> i64 {
    i64::from_be_bytes(a[..8].try_into().expect("8 bytes"))
}

/// `sessionSerializeValue()` (line 423) for the `SessionBuffer` appenders: `None` is the
/// "undefined" value (a single 0 byte).
pub fn session_append_value(buf: &mut Vec<u8>, v: Option<&Value>) {
    match v {
        None => buf.push(0),
        Some(Value::Null) => buf.push(SQLITE_NULL),
        Some(Value::Integer(i)) => {
            buf.push(SQLITE_INTEGER);
            buf.extend_from_slice(&i.to_be_bytes());
        }
        Some(Value::Real(r)) => {
            buf.push(SQLITE_FLOAT);
            buf.extend_from_slice(&r.to_bits().to_be_bytes());
        }
        Some(Value::Text(s)) => {
            buf.push(SQLITE_TEXT);
            session_varint_put(buf, s.len() as i32);
            buf.extend_from_slice(s.as_bytes());
        }
        Some(Value::RawText(b)) => {
            buf.push(SQLITE_TEXT);
            session_varint_put(buf, b.len() as i32);
            buf.extend_from_slice(b);
        }
        Some(Value::Blob(b)) => {
            buf.push(SQLITE_BLOB);
            session_varint_put(buf, b.len() as i32);
            buf.extend_from_slice(b);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// SessionBuffer appenders (lines 1433-1700, 2549-2700)
// ---------------------------------------------------------------------------------------------

/// `sqlite3_malloc64()` for a buffer the session module keeps: the budget share (a
/// `SQLITE_NOMEM` when the allocation is refused, as `sqlite3_malloc64()` returns 0).
pub(crate) fn malloc64(n: usize) -> Result<sqliters_types::membudget::MemGuard, i32> {
    sqliters_types::membudget::charge(n.max(1), sqliters_types::membudget::Kind::Heap).map_err(|_| SQLITE_NOMEM)
}

static MAX_BUFFER_SZ: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(record::SESSION_MAX_BUFFER_SZ);

/// `SESSION_MAX_BUFFER_SZ` (line 1434), the limit `sessionBufferGrow()` enforces.
pub fn max_buffer_sz() -> i64 {
    MAX_BUFFER_SZ.load(std::sync::atomic::Ordering::Relaxed)
}

/// Replaces the limit and returns the previous one. `SESSION_MAX_BUFFER_SZ` is a constant in C
/// (the `sqlite3_realloc64()` limit, 2 GB); tests that cover the limit with small buffers
/// (`tests` below) set it here.
pub fn set_max_buffer_sz(n: i64) -> i64 {
    MAX_BUFFER_SZ.swap(n, std::sync::atomic::Ordering::Relaxed)
}

/// `struct SessionBuffer` (line 66). `aBuf`/`nBuf` are the `Vec`; `nAlloc` is kept apart because
/// `sessionBufferGrow()` decides from it when `sqlite3_realloc64()` is called, and so when a
/// fault injected there hits. `guard` is the budget share of the `nAlloc` bytes the C buffer
/// holds; it is given back when the buffer is dropped (`sqlite3_free(aBuf)`).
pub struct SessionBuffer {
    buf: Vec<u8>,
    pub n_alloc: i64,
    guard: sqliters_types::membudget::MemGuard,
}

impl Default for SessionBuffer {
    fn default() -> Self {
        SessionBuffer { buf: Vec::new(), n_alloc: 0, guard: sqliters_types::membudget::MemGuard::none() }
    }
}

impl std::ops::Deref for SessionBuffer {
    type Target = Vec<u8>;
    fn deref(&self) -> &Vec<u8> {
        &self.buf
    }
}

impl std::ops::DerefMut for SessionBuffer {
    fn deref_mut(&mut self) -> &mut Vec<u8> {
        &mut self.buf
    }
}

impl SessionBuffer {
    /// `SessionBuffer buf = {0,0,0}`
    pub fn new() -> Self {
        Self::default()
    }

    /// A buffer that already holds `data` and no allocation of its own (a changeset in memory).
    pub fn from_slice(data: &[u8]) -> Self {
        SessionBuffer { buf: data.to_vec(), n_alloc: 0, guard: sqliters_types::membudget::MemGuard::none() }
    }

    /// `SessionBuffer a = b` where both then point at the same `aBuf` (5663): the copy has the
    /// bytes and `nAlloc` but no allocation of its own, so it holds no budget share.
    pub fn share(&self) -> SessionBuffer {
        SessionBuffer { buf: self.buf.clone(), n_alloc: self.n_alloc, guard: sqliters_types::membudget::MemGuard::none() }
    }

    /// The bytes, taking them out of the buffer (the caller of C takes `aBuf` over).
    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }

    /// `sqlite3_free(p->aBuf); memset(p, 0, sizeof(SessionBuffer))`
    pub fn free(&mut self) {
        *self = SessionBuffer::default();
    }

    /// `sessionBufferGrow()` (lines 1433-1465): ensure that there is room for `n_byte` more
    /// bytes. No-op if `*rc` is already an error (1437). The new size doubles from `nAlloc`
    /// (or from 128, 1438-1444), is clamped to `SESSION_MAX_BUFFER_SZ` (1449-1454; a request
    /// above it is `SQLITE_NOMEM`), and `sqlite3_realloc64()` (1456) is the budgeted, fallible
    /// reservation; if it fails the old buffer is kept and `*rc` is `SQLITE_NOMEM` (1457-1458).
    /// Returns true if `*rc` is an error.
    pub fn grow(&mut self, n_byte: i64, rc: &mut i32) -> bool {
        let n_req = self.buf.len() as i64 + n_byte;
        if *rc == SQLITE_OK && n_req > self.n_alloc {
            let mut n_new = if self.n_alloc != 0 { self.n_alloc } else { 128 };
            loop {
                n_new *= 2;
                if n_new >= n_req {
                    break;
                }
            }
            let max = max_buffer_sz();
            if n_new > max {
                n_new = max;
                if n_new < n_req {
                    *rc = SQLITE_NOMEM;
                    return true;
                }
            }
            match malloc64(n_new as usize) {
                Err(e) => *rc = e,
                Ok(g) => {
                    let extra = n_new as usize - self.buf.len();
                    if self.buf.try_reserve_exact(extra).is_err() {
                        *rc = SQLITE_NOMEM;
                    } else {
                        self.guard = g;
                        self.n_alloc = n_new;
                    }
                }
            }
        }
        *rc != SQLITE_OK
    }

    /// `sessionBufferGrowOrFree()` (line 1476): as `grow()`, and on failure the buffer is
    /// freed and zeroed.
    pub fn grow_or_free(&mut self, n_byte: i64, rc: &mut i32) -> bool {
        if self.grow(n_byte, rc) {
            self.free();
            return true;
        }
        false
    }
}

/// `sessionAppendByte()` (line 2566)
pub fn append_byte(buf: &mut SessionBuffer, v: u8, rc: &mut i32) {
    if !buf.grow(1, rc) {
        buf.push(v);
    }
}

/// `sessionAppendVarint()` (line 2579): the buffer is grown by 9 bytes.
pub fn append_varint(buf: &mut SessionBuffer, v: i32, rc: &mut i32) {
    if !buf.grow(9, rc) {
        session_varint_put(buf, v);
    }
}

/// `sessionAppendBlob()` (line 2592)
pub fn append_blob(buf: &mut SessionBuffer, data: &[u8], rc: &mut i32) {
    if !data.is_empty() && !buf.grow(data.len() as i64, rc) {
        buf.extend_from_slice(data);
    }
}

/// `sessionAppendTableHdr()` (line 3123): 'P' or 'T', the number of columns, the PK flags and the
/// nul-terminated table name.
pub fn append_table_hdr(buf: &mut SessionBuffer, b_patchset: bool, n_col: usize, ab_pk: &[u8], name: &str, rc: &mut i32) {
    append_byte(buf, if b_patchset { b'P' } else { b'T' }, rc);
    append_varint(buf, n_col as i32, rc);
    append_blob(buf, &ab_pk[..n_col], rc);
    let mut z = name.as_bytes().to_vec();
    z.push(0);
    append_blob(buf, &z, rc);
}

/// `sessionAppendStr()` (line 1493): the string and one byte for the NUL C writes after it
/// (the buffer is grown by `strlen+1`; the NUL is not kept in the `Vec`).
pub fn append_str(buf: &mut SessionBuffer, z: &str, rc: &mut i32) {
    if !buf.grow(z.len() as i64 + 1, rc) {
        buf.extend_from_slice(z.as_bytes());
    }
}

/// `sessionAppendInteger()` (line 2607)
pub fn append_integer(buf: &mut SessionBuffer, v: i32, rc: &mut i32) {
    append_str(buf, &v.to_string(), rc);
}

/// `sessionAppendIdent()` (line 2626): `"` + the string with `"` doubled + `"`; grown by
/// `2*strlen + 4` first.
pub fn append_ident(buf: &mut SessionBuffer, z: &str, rc: &mut i32) {
    if !buf.grow(z.len() as i64 * 2 + 2 + 2, rc) {
        buf.push(b'"');
        for &c in z.as_bytes() {
            if c == b'"' {
                buf.push(b'"');
            }
            buf.push(c);
        }
        buf.push(b'"');
    }
}

/// `sessionAppendPrintf()` (line 1507): `zApp = sqlite3_vmprintf()` is the formatted string
/// `z_app` (a real, budgeted buffer of `len+1` bytes while it is appended, `SQLITE_NOMEM` if
/// it cannot be allocated), then `sessionAppendStr()`.
pub fn append_printf(buf: &mut SessionBuffer, rc: &mut i32, z_app: &str) {
    if *rc == SQLITE_OK {
        match malloc64(z_app.len() + 1) {
            Err(e) => *rc = e,
            Ok(_g) => append_str(buf, z_app, rc),
        }
    }
}

/// `sqlite3_mprintf()` of session code: the formatted string, or `SQLITE_NOMEM`.
pub fn mprintf(z: String) -> Result<(String, sqliters_types::membudget::MemGuard), i32> {
    let g = malloc64(z.len() + 1)?;
    Ok((z, g))
}

/// `sessionAppendCol()` (line 2659) / `sessionSerializeValue()` (line 423) for a value:
/// the type byte, then the 8 bytes or the length varint and the data, each through its own
/// `sessionBufferGrow()`.
pub fn append_value(buf: &mut SessionBuffer, v: Option<&Value>, rc: &mut i32) {
    match v {
        None => append_byte(buf, 0, rc),
        Some(Value::Null) => append_byte(buf, SQLITE_NULL, rc),
        Some(Value::Integer(i)) => {
            append_byte(buf, SQLITE_INTEGER, rc);
            append_blob(buf, &i.to_be_bytes(), rc);
        }
        Some(Value::Real(r)) => {
            append_byte(buf, SQLITE_FLOAT, rc);
            append_blob(buf, &r.to_bits().to_be_bytes(), rc);
        }
        Some(Value::Text(s)) => {
            append_byte(buf, SQLITE_TEXT, rc);
            append_varint(buf, s.len() as i32, rc);
            append_blob(buf, s.as_bytes(), rc);
        }
        Some(Value::RawText(b)) => {
            append_byte(buf, SQLITE_TEXT, rc);
            append_varint(buf, b.len() as i32, rc);
            append_blob(buf, b, rc);
        }
        Some(Value::Blob(b)) => {
            append_byte(buf, SQLITE_BLOB, rc);
            append_varint(buf, b.len() as i32, rc);
            append_blob(buf, b, rc);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// SessionInput (struct at line 270) and its buffering functions (lines 3476-3525)
// ---------------------------------------------------------------------------------------------

/// `struct SessionInput`: a changeset being read, from memory or from an `xInput` callback.
/// `a_data`/`n_data` of C are `buf`/`buf.len()` here (for an in-memory changeset `buf` holds
/// the whole changeset and `b_eof` is set).
pub struct SessionInput {
    pub b_no_discard: bool,
    pub i_current: usize,
    pub i_next: usize,
    pub buf: SessionBuffer,
    pub x_input: Option<XInput>,
    pub b_eof: bool,
}

impl SessionInput {
    /// An input over a changeset in memory.
    pub fn from_bytes(data: &[u8]) -> SessionInput {
        SessionInput { b_no_discard: false, i_current: 0, i_next: 0, buf: SessionBuffer::from_slice(data), x_input: None, b_eof: true }
    }

    /// A streaming input.
    pub fn from_stream(x_input: XInput) -> SessionInput {
        SessionInput { b_no_discard: false, i_current: 0, i_next: 0, buf: SessionBuffer::new(), x_input: Some(x_input), b_eof: false }
    }

    /// `pIn->nData`
    #[inline]
    pub fn n_data(&self) -> usize {
        self.buf.len()
    }

    /// `sessionDiscardData()` (line 3476): if this is a streaming input and the buffer is
    /// full, discard some data to free up space.
    pub fn discard_data(&mut self) {
        if self.x_input.is_some() && self.i_current >= strm_chunk_size() {
            self.buf.drain(..self.i_current);
            self.i_next -= self.i_current;
            self.i_current = 0;
        }
    }

    /// `sessionInputBuffer()` (line 3497): ensure that there are at least `n_byte` bytes
    /// available in the buffer, or all remaining data if there are fewer.
    pub fn input_buffer(&mut self, n_byte: i64) -> i32 {
        let mut rc = SQLITE_OK;
        if self.x_input.is_some() {
            while !self.b_eof && (self.i_next as i64 + n_byte) >= self.n_data() as i64 && rc == SQLITE_OK {
                let n_new = strm_chunk_size();
                if !self.b_no_discard {
                    self.discard_data();
                }
                // sessionBufferGrow() (line 3535)
                if self.buf.grow(n_new as i64, &mut rc) {
                    break;
                }
                let at = self.buf.len();
                self.buf.resize(at + n_new, 0);
                let (r, n) = (self.x_input.as_mut().expect("streaming input"))(&mut self.buf[at..]);
                rc = r;
                self.buf.truncate(at + n.min(n_new));
                if n == 0 {
                    self.b_eof = true;
                }
            }
        }
        rc
    }
}

/// The budget shares of one `sqlite3_value` read by `sessionReadRecord()`: the object
/// (`sqlite3ValueNew()`, 3647) and, for text and blobs, the copy of the payload
/// (`sessionValueSetStr()`, 3592). Both are given back where C frees the value
/// (`sqlite3ValueFree()`), i.e. when the guard is reset or dropped.
#[derive(Default)]
pub struct ValueGuard {
    _obj: Option<sqliters_types::membudget::MemGuard>,
    _data: Option<sqliters_types::membudget::MemGuard>,
}

/// `sessionSkipRecord()` (line 3525) is not needed by the code ported so far.

/// `sessionReadRecord()` (line 3592): deserialize a single record from the input into
/// `ap_out` (`nCol` values; a value absent from the record stays `None`). With `ab_pk`,
/// only the PK fields are present (a patchset DELETE record). `pb_empty` is set to 1 when
/// every value in the record is undefined.
pub fn session_read_record(
    p_in: &mut SessionInput,
    n_col: usize,
    ab_pk: Option<&[u8]>,
    ap_out: &mut [Option<Value>],
    ap_guard: &mut [ValueGuard],
    mut pb_empty: Option<&mut bool>,
) -> i32 {
    let mut rc = SQLITE_OK;
    if let Some(e) = pb_empty.as_deref_mut() {
        *e = true;
    }
    let mut i = 0;
    while i < n_col && rc == SQLITE_OK {
        if let Some(pk) = ab_pk
            && pk[i] == 0
        {
            i += 1;
            continue;
        }
        let mut e_type = 0u8;
        rc = p_in.input_buffer(9);
        if rc == SQLITE_OK {
            if p_in.i_next >= p_in.n_data() {
                rc = SQLITE_CORRUPT;
            } else {
                e_type = p_in.buf[p_in.i_next];
                p_in.i_next += 1;
                if e_type != 0 {
                    if let Some(e) = pb_empty.as_deref_mut() {
                        *e = false;
                    }
                    // apOut[i] = sqlite3ValueNew(0) (3647)
                    match malloc64(std::mem::size_of::<Value>()) {
                        Ok(g) => {
                            ap_guard[i]._obj = Some(g);
                            ap_out[i] = Some(Value::Null);
                        }
                        Err(e) => rc = e,
                    }
                }
            }
        }
        if rc == SQLITE_OK {
            if e_type == SQLITE_TEXT || e_type == SQLITE_BLOB {
                let n_rem = p_in.n_data().saturating_sub(p_in.i_next);
                let (n_byte, used) = session_varint_get(&p_in.buf[p_in.i_next.min(p_in.n_data())..p_in.i_next.min(p_in.n_data()) + n_rem.min(9)]);
                p_in.i_next += used;
                rc = p_in.input_buffer(i64::from(n_byte));
                if rc == SQLITE_OK {
                    if n_byte < 0 || i64::from(n_byte) > p_in.n_data() as i64 - p_in.i_next as i64 {
                        rc = SQLITE_CORRUPT;
                    } else {
                        // sessionValueSetStr(): sqlite3_malloc64(nData+1) (3592)
                        match malloc64(n_byte as usize) {
                            Ok(g) => ap_guard[i]._data = Some(g),
                            Err(e) => rc = e,
                        }
                    }
                    if rc == SQLITE_OK {
                        let data = p_in.buf[p_in.i_next..p_in.i_next + n_byte as usize].to_vec();
                        ap_out[i] = Some(if e_type == SQLITE_TEXT {
                            match String::from_utf8(data) {
                                Ok(s) => Value::Text(s),
                                Err(e) => Value::RawText(e.into_bytes()),
                            }
                        } else {
                            Value::Blob(data)
                        });
                        p_in.i_next += n_byte as usize;
                    }
                }
            }
            if e_type == SQLITE_INTEGER || e_type == SQLITE_FLOAT {
                if p_in.n_data() - p_in.i_next < 8 {
                    rc = SQLITE_CORRUPT;
                } else {
                    let v = session_get_i64(&p_in.buf[p_in.i_next..]);
                    ap_out[i] = Some(if e_type == SQLITE_INTEGER { Value::Integer(v) } else { Value::real(f64::from_bits(v as u64)) });
                    p_in.i_next += 8;
                }
            }
        }
        i += 1;
    }
    rc
}

/// `sessionChangesetBufferTblhdr()` (line 3673): the input pointer is at the second byte of a
/// table header; make sure the whole header (`nCol` varint, PK flags, NUL-terminated name) is
/// buffered and return its size.
pub fn session_changeset_buffer_tblhdr(p_in: &mut SessionInput, pn_byte: &mut usize) -> i32 {
    let n_col;
    let mut n_read = 0usize;
    let mut rc = p_in.input_buffer(9);
    if rc == SQLITE_OK {
        let from = p_in.i_next.min(p_in.n_data());
        let (v, used) = session_varint_get(&p_in.buf[from..]);
        n_col = v;
        n_read += used;
        // (the hard limit is 65536 columns: line 3693)
        if !(0..=65536).contains(&n_col) {
            rc = SQLITE_CORRUPT;
        } else {
            rc = p_in.input_buffer((n_read + n_col as usize + 100) as i64);
            n_read += n_col as usize;
        }
    }
    while rc == SQLITE_OK {
        while p_in.i_next + n_read < p_in.n_data() && p_in.buf[p_in.i_next + n_read] != 0 {
            n_read += 1;
        }
        // Break out of the loop if the nul-terminator byte has been found. Otherwise, read
        // some more input data and keep seeking.
        if p_in.i_next + n_read < p_in.n_data() {
            break;
        }
        rc = p_in.input_buffer((n_read + 100) as i64);
        if rc == SQLITE_OK && p_in.i_next + n_read >= p_in.n_data() {
            rc = SQLITE_CORRUPT;
        }
    }
    *pn_byte = n_read + 1;
    rc
}

/// `sessionChangesetBufferRecord()` (line 3724): the input pointer is at the first byte of a
/// record of `n_col` columns; make sure the whole record is buffered and return its size.
pub fn session_changeset_buffer_record(p_in: &mut SessionInput, n_col: usize, pn_byte: &mut usize) -> i32 {
    let mut rc = SQLITE_OK;
    let mut n_byte: i64 = 0;
    let mut i = 0;
    while rc == SQLITE_OK && i < n_col {
        rc = p_in.input_buffer(n_byte + 10);
        if rc == SQLITE_OK {
            if p_in.i_next as i64 + n_byte >= p_in.n_data() as i64 {
                rc = SQLITE_CORRUPT;
            } else {
                let e_type = p_in.buf[p_in.i_next + n_byte as usize];
                n_byte += 1;
                if e_type == SQLITE_TEXT || e_type == SQLITE_BLOB {
                    let at = p_in.i_next + n_byte as usize;
                    let n_rem = p_in.n_data() - at;
                    let (n, used) = session_varint_get(&p_in.buf[at..at + n_rem.min(9)]);
                    n_byte += used as i64 + i64::from(n);
                    rc = p_in.input_buffer(n_byte);
                } else if e_type == SQLITE_INTEGER || e_type == SQLITE_FLOAT {
                    n_byte += 8;
                } else if e_type != 0 && e_type != SQLITE_NULL {
                    rc = SQLITE_CORRUPT;
                }
            }
        }
        if rc == SQLITE_OK && p_in.i_next as i64 + n_byte > p_in.n_data() as i64 {
            rc = SQLITE_CORRUPT;
        }
        i += 1;
    }
    *pn_byte = n_byte.max(0) as usize;
    rc
}

// ---------------------------------------------------------------------------------------------
// The changeset iterator (sqlite3_changeset_iter, line 3397 onward)
// ---------------------------------------------------------------------------------------------

/// `sqlite3_changeset_iter`
pub struct ChangesetIter {
    pub in_: SessionInput,
    /// `rc`: the iterator's error state
    pub rc: i32,
    /// `nCol`
    pub n_col: usize,
    /// `op`: `SQLITE_INSERT`, `SQLITE_UPDATE` or `SQLITE_DELETE`
    pub op: u8,
    /// `bIndirect`
    pub b_indirect: bool,
    /// `zTab`
    pub z_tab: Option<String>,
    /// `abPK`
    pub ab_pk: Vec<u8>,
    /// `apValue[]`: `2*nCol` values, old.* then new.*; `None` is an undefined value
    pub ap_value: Vec<Option<Value>>,
    /// The budget shares of the values in `ap_value` (same length)
    ap_guard: Vec<ValueGuard>,
    /// `tblhdr` (line 100): the buffer C keeps `apValue[]`, `abPK` and `zTab` in. The pointer
    /// part is zeroed; the PK flags and the name are copied into it as in C (3837-3843).
    tblhdr: SessionBuffer,
    /// `bPatchset`
    pub b_patchset: bool,
    /// `bInvert`
    pub b_invert: bool,
    /// `bSkipEmpty`
    pub b_skip_empty: bool,
    /// `pConflict`: the row the apply conflict handler is told about (one value per column of
    /// the conflict statement, a snapshot of `sqlite3_column_value()`)
    pub conflict: Option<Vec<Value>>,
    /// The `sqlite3_malloc(sizeof(sqlite3_changeset_iter))` of `sessionChangesetStart()`
    /// (3447), freed with the iterator.
    _guard: sqliters_types::membudget::MemGuard,
}

/// What `sessionChangesetNextOne()` found besides the return code.
#[derive(Default)]
pub struct NextOne {
    /// `*pbNew`: the change is the first of a new table
    pub b_new: bool,
    /// `*pbEmpty`: a no-op UPDATE
    pub b_empty: bool,
    /// `*paRec`, `*pnRec`: the offset and size of the change record in `in_.buf`
    pub rec: Option<(usize, usize)>,
}

impl ChangesetIter {
    /// `sessionChangesetStart()` (line 3425): `SQLITE_NOMEM` if the iterator cannot be
    /// allocated (3447).
    pub fn start(input: SessionInput, b_invert: bool, b_skip_empty: bool) -> Result<ChangesetIter, i32> {
        let guard = malloc64(std::mem::size_of::<ChangesetIter>())?;
        Ok(ChangesetIter {
            _guard: guard,
            in_: input,
            rc: SQLITE_OK,
            n_col: 0,
            op: 0,
            b_indirect: false,
            z_tab: None,
            ab_pk: Vec::new(),
            ap_value: Vec::new(),
            ap_guard: Vec::new(),
            tblhdr: SessionBuffer::new(),
            b_patchset: false,
            b_invert,
            b_skip_empty,
            conflict: None,
        })
    }

    /// An iterator that C does not allocate (the stack `sqlite3_changeset_iter` of a caller
    /// that only needs the fields), so it holds no budget share.
    pub fn local(input: SessionInput) -> ChangesetIter {
        let mut it = Self::start(input, false, false).unwrap_or_else(|_| unreachable!());
        it._guard = sqliters_types::membudget::MemGuard::none();
        it
    }

    /// `sessionRetryIterInit()` (5302): `sessionBufferGrow(&pRet->tblhdr, 2*nCol*sizeof(sqlite3_value*))`
    pub fn grow_tblhdr_for_retry(&mut self, n_col: usize) -> i32 {
        self.ap_guard = (0..2 * n_col).map(|_| ValueGuard::default()).collect();
        let mut rc = SQLITE_OK;
        let n_byte = 2 * n_col * std::mem::size_of::<usize>();
        if !self.tblhdr.grow(n_byte as i64, &mut rc) {
            self.tblhdr.resize(n_byte, 0);
        }
        rc
    }

    /// `sqlite3changeset_start()`
    pub fn start_bytes(changeset: &[u8]) -> Result<ChangesetIter, i32> {
        Self::start(SessionInput::from_bytes(changeset), false, false)
    }

    /// `sqlite3changeset_start_v2()`
    pub fn start_v2(changeset: &[u8], flags: i32) -> Result<ChangesetIter, i32> {
        Self::start(SessionInput::from_bytes(changeset), flags & SQLITE_CHANGESETSTART_INVERT != 0, false)
    }

    /// `sqlite3changeset_start_strm()`
    pub fn start_strm(x_input: XInput) -> Result<ChangesetIter, i32> {
        Self::start(SessionInput::from_stream(x_input), false, false)
    }

    /// `sqlite3changeset_start_v2_strm()`
    pub fn start_v2_strm(x_input: XInput, flags: i32) -> Result<ChangesetIter, i32> {
        Self::start(SessionInput::from_stream(x_input), flags & SQLITE_CHANGESETSTART_INVERT != 0, false)
    }

    /// `sessionChangesetReadTblhdr()` (line 3778): decode the table header the input points
    /// to (the byte after the 'T' or 'P').
    fn read_tblhdr(&mut self) -> i32 {
        let mut n_copy = 0usize;
        let mut rc = session_changeset_buffer_tblhdr(&mut self.in_, &mut n_copy);
        if rc == SQLITE_OK {
            let (n_col, n_varint) = session_varint_get(&self.in_.buf[self.in_.i_next..]);
            if n_col > 0 {
                self.n_col = n_col as usize;
                n_copy -= n_varint;
                self.in_.i_next += n_varint;
                // nByte = nCol*sizeof(sqlite3_value*)*2 + nCopy (3822); sessionBufferGrowOrFree()
                let n_byte = self.n_col * std::mem::size_of::<usize>() * 2 + n_copy;
                self.tblhdr.clear();
                self.tblhdr.grow_or_free(n_byte as i64, &mut rc);
            } else {
                self.n_col = n_col.max(0) as usize;
                rc = SQLITE_CORRUPT;
            }
        }
        if rc == SQLITE_OK {
            let at = self.in_.i_next;
            // memset(aBuf, 0, iPK); memcpy(&aBuf[iPK], &aData[iNext], nCopy) (3831-3833)
            let i_pk = std::mem::size_of::<usize>() * self.n_col * 2;
            self.tblhdr.resize(i_pk, 0);
            self.tblhdr.extend_from_slice(&self.in_.buf[at..at + n_copy]);
            self.ab_pk = self.in_.buf[at..at + self.n_col].to_vec();
            let name = &self.in_.buf[at + self.n_col..at + n_copy - 1];
            self.z_tab = Some(String::from_utf8_lossy(name).into_owned());
            self.in_.i_next += n_copy;
            self.ap_value = vec![None; self.n_col * 2];
            self.ap_guard = (0..self.n_col * 2).map(|_| ValueGuard::default()).collect();
        }
        self.rc = rc;
        rc
    }

    /// `sessionChangesetNextOne()` (line 3827). With `want_rec`, the change record is not
    /// decoded: its position is returned in `out.rec`.
    pub fn next_one(&mut self, want_rec: bool, out: &mut NextOne, mut track_empty: bool) -> i32 {
        // If the iterator is in the error-state, return immediately.
        if self.rc != SQLITE_OK {
            return self.rc;
        }
        // Free the current contents of p->apValue[], if any.
        for v in self.ap_value.iter_mut() {
            *v = None;
        }
        for g in self.ap_guard.iter_mut() {
            *g = ValueGuard::default();
        }
        // Make sure the buffer contains at least 2 bytes of input data, or all remaining data
        // if there are less than 2 bytes available.
        self.rc = self.in_.input_buffer(2);
        if self.rc != SQLITE_OK {
            return self.rc;
        }
        self.in_.i_current = self.in_.i_next;
        self.in_.discard_data();

        // If the iterator is already at the end of the changeset, return DONE.
        if self.in_.i_next >= self.in_.n_data() {
            return SQLITE_DONE;
        }
        let mut op = self.in_.buf[self.in_.i_next];
        self.in_.i_next += 1;
        while op == b'T' || op == b'P' {
            // A single changeset may not contain both changeset ('T') and patchset ('P')
            // table headers. If it does, it is corrupt.
            if self.z_tab.is_some() && self.b_patchset != (op == b'P') {
                self.rc = SQLITE_CORRUPT;
                return self.rc;
            }
            out.b_new = true;
            self.b_patchset = op == b'P';
            if self.read_tblhdr() != SQLITE_OK {
                return self.rc;
            }
            self.rc = self.in_.input_buffer(2);
            if self.rc != SQLITE_OK {
                return self.rc;
            }
            self.in_.i_current = self.in_.i_next;
            if self.in_.i_next >= self.in_.n_data() {
                return SQLITE_DONE;
            }
            op = self.in_.buf[self.in_.i_next];
            self.in_.i_next += 1;
        }

        if self.z_tab.is_none() || (self.b_patchset && self.b_invert) {
            // The first record in the changeset is not a table header. Must be a corrupt
            // changeset.
            self.rc = SQLITE_CORRUPT;
            return self.rc;
        }
        if (op != SQLITE_UPDATE && op != SQLITE_DELETE && op != SQLITE_INSERT) || self.in_.i_next >= self.in_.n_data() {
            self.rc = SQLITE_CORRUPT;
            return self.rc;
        }
        self.op = op;
        self.b_indirect = self.in_.buf[self.in_.i_next] != 0;
        self.in_.i_next += 1;

        let n_col = self.n_col;
        if want_rec {
            let n_val = if !self.b_patchset && op == SQLITE_UPDATE {
                n_col * 2
            } else if self.b_patchset && op == SQLITE_DELETE {
                self.ab_pk.iter().filter(|&&b| b != 0).count()
            } else {
                n_col
            };
            let mut n_rec = 0;
            self.rc = session_changeset_buffer_record(&mut self.in_, n_val, &mut n_rec);
            if self.rc != SQLITE_OK {
                return self.rc;
            }
            out.rec = Some((self.in_.i_next, n_rec));
            self.in_.i_next += n_rec;
        } else {
            // apOld = (bInvert ? &apValue[nCol] : apValue), apNew = the other half
            let (old_off, new_off) = if self.b_invert { (n_col, 0) } else { (0, n_col) };

            // If this is an UPDATE or DELETE, read the old.* record.
            if self.op != SQLITE_INSERT && (!self.b_patchset || self.op == SQLITE_DELETE) {
                let ab_pk = if self.b_patchset { Some(self.ab_pk.clone()) } else { None };
                self.rc = session_read_record(
                    &mut self.in_,
                    n_col,
                    ab_pk.as_deref(),
                    &mut self.ap_value[old_off..old_off + n_col],
                    &mut self.ap_guard[old_off..old_off + n_col],
                    None,
                );
                if self.rc != SQLITE_OK {
                    return self.rc;
                }
            }
            // If this is an INSERT or UPDATE, read the new.* record.
            if self.op != SQLITE_DELETE {
                let mut empty = false;
                let pe = if track_empty { Some(&mut empty) } else { None };
                self.rc = session_read_record(
                    &mut self.in_,
                    n_col,
                    None,
                    &mut self.ap_value[new_off..new_off + n_col],
                    &mut self.ap_guard[new_off..new_off + n_col],
                    pe,
                );
                if self.rc != SQLITE_OK {
                    return self.rc;
                }
                if track_empty {
                    out.b_empty = empty;
                }
                track_empty = false;
                // All fields of an INSERT record must be defined (sqlite3session.c:3956).
                if self.op == SQLITE_INSERT && self.ap_value[new_off..new_off + n_col].iter().any(Option::is_none) {
                    self.rc = SQLITE_CORRUPT;
                    return self.rc;
                }
            }
            let _ = track_empty;

            if (self.b_patchset || self.b_invert) && self.op == SQLITE_UPDATE {
                // If this is an UPDATE that is part of a patchset, then all PK and modified
                // fields are present in the new.* record. The old.* record is currently
                // completely empty. This block shifts the PK fields from new.* to old.*.
                for i in 0..n_col {
                    if self.ab_pk[i] != 0 {
                        self.ap_value[i] = self.ap_value[i + n_col].take();
                        if self.ap_value[i].is_none() {
                            self.rc = SQLITE_CORRUPT;
                            return self.rc;
                        }
                    }
                }
            } else if self.b_invert {
                if self.op == SQLITE_INSERT {
                    self.op = SQLITE_DELETE;
                } else if self.op == SQLITE_DELETE {
                    self.op = SQLITE_INSERT;
                }
            }

            // If this is an UPDATE that is part of a changeset, check that there are no
            // fields in the old.* record that are not (a) PK fields, or (b) also present in
            // the new.* record; and that all PK fields are present in the old.* record.
            if !self.b_patchset && self.op == SQLITE_UPDATE {
                for i in 0..n_col {
                    if self.ab_pk[i] != 0 && self.ap_value[i].is_none() {
                        self.rc = SQLITE_CORRUPT;
                        return self.rc;
                    }
                    if self.ab_pk[i] == 0 && self.ap_value[i + n_col].is_none() {
                        self.ap_value[i] = None;
                    }
                }
            }
        }
        SQLITE_ROW
    }

    /// `sessionChangesetNext()` (line 3989)
    pub fn next_internal(&mut self, want_rec: bool, out: &mut NextOne) -> i32 {
        loop {
            let mut one = NextOne::default();
            let rc = self.next_one(want_rec, &mut one, true);
            out.b_new |= one.b_new;
            out.rec = one.rec;
            if !(rc == SQLITE_ROW && self.b_skip_empty && one.b_empty) {
                return rc;
            }
        }
    }

    /// `sqlite3changeset_next()` (line 4012): `SQLITE_ROW`, `SQLITE_DONE` or an error code.
    pub fn next(&mut self) -> i32 {
        self.next_internal(false, &mut NextOne::default())
    }

    /// `sqlite3changeset_op()`: `(zTab, nCol, op, bIndirect)`
    pub fn op(&self) -> (&str, usize, u8, bool) {
        (self.z_tab.as_deref().unwrap_or(""), self.n_col, self.op, self.b_indirect)
    }

    /// `sqlite3changeset_pk()`: the PK flags of the table of the current change
    pub fn pk(&self) -> &[u8] {
        &self.ab_pk
    }

    /// `sqlite3changeset_old()`: `Err(SQLITE_MISUSE/SQLITE_RANGE)`, else the value (`None`
    /// when the change does not carry it).
    pub fn old(&self, i_val: i32) -> Result<Option<&Value>, i32> {
        if self.op != SQLITE_UPDATE && self.op != SQLITE_DELETE {
            return Err(SQLITE_MISUSE);
        }
        if i_val < 0 || i_val as usize >= self.n_col {
            return Err(SQLITE_RANGE);
        }
        Ok(self.ap_value[i_val as usize].as_ref())
    }

    /// `sqlite3changeset_new()`
    pub fn new_value(&self, i_val: i32) -> Result<Option<&Value>, i32> {
        if self.op != SQLITE_UPDATE && self.op != SQLITE_INSERT {
            return Err(SQLITE_MISUSE);
        }
        if i_val < 0 || i_val as usize >= self.n_col {
            return Err(SQLITE_RANGE);
        }
        Ok(self.ap_value[self.n_col + i_val as usize].as_ref())
    }

    /// `sqlite3changeset_conflict()` (line 4165): `Err(SQLITE_MISUSE/SQLITE_RANGE)`, else the
    /// value of the conflicting row.
    pub fn conflict_value(&self, i_val: i32) -> Result<Option<&Value>, i32> {
        let Some(row) = self.conflict.as_ref() else {
            return Err(SQLITE_MISUSE);
        };
        if i_val < 0 || i_val as usize >= self.n_col {
            return Err(SQLITE_RANGE);
        }
        Ok(row.get(i_val as usize))
    }

    /// `sqlite3changeset_fk_conflicts()` (line 4188): the number of foreign key violations
    /// (`nCol` of the iterator passed to the conflict handler for `CHANGESET_FOREIGN_KEY`).
    pub fn fk_conflicts(&self) -> Result<i32, i32> {
        if self.conflict.is_some() || !self.ap_value.is_empty() {
            return Err(SQLITE_MISUSE);
        }
        Ok(self.n_col as i32)
    }

    /// `sqlite3changeset_finalize()` (line 4167): the iterator's final result code.
    pub fn finalize(self) -> i32 {
        self.rc
    }
}

// ---------------------------------------------------------------------------------------------
// sqlite3changeset_invert (line 4182)
// ---------------------------------------------------------------------------------------------

/// `sessionChangesetInvert()` (line 4182). With `x_output` the inverted changeset is passed
/// to it in chunks; otherwise it is returned in the second field of the result.
pub fn session_changeset_invert(p_input: &mut SessionInput, mut x_output: Option<XOutput<'_>>) -> (i32, Vec<u8>) {
    let mut s_out = SessionBuffer::new();
    let mut n_col = 0usize;
    let mut s_pk = SessionBuffer::new();
    // `apVal` (line 4228): allocated by the first UPDATE of a table, freed at the next header.
    let mut ap_val: Option<(Vec<Option<Value>>, sqliters_types::membudget::MemGuard, Vec<ValueGuard>)> = None;
    let mut rc;
    'outer: loop {
        // Test for EOF.
        rc = p_input.input_buffer(2);
        if rc != SQLITE_OK {
            break;
        }
        if p_input.i_next + 1 >= p_input.n_data() {
            if p_input.i_next != p_input.n_data() {
                rc = SQLITE_CORRUPT;
            }
            break;
        }
        let e_type = p_input.buf[p_input.i_next];
        match e_type {
            b'T' => {
                // A 'table' record: 'T', the number of columns (varint), nCol PK bytes, a
                // nul-terminated table name.
                p_input.i_next += 1;
                let mut n_byte = 0;
                rc = session_changeset_buffer_tblhdr(p_input, &mut n_byte);
                if rc != SQLITE_OK {
                    break 'outer;
                }
                let (nc, n_var) = session_varint_get(&p_input.buf[p_input.i_next..]);
                n_col = nc.max(0) as usize;
                s_pk.clear();
                append_blob(&mut s_pk, &p_input.buf[p_input.i_next + n_var..p_input.i_next + n_var + n_col], &mut rc);
                append_byte(&mut s_out, e_type, &mut rc);
                append_blob(&mut s_out, &p_input.buf[p_input.i_next..p_input.i_next + n_byte], &mut rc);
                if rc != SQLITE_OK {
                    break 'outer;
                }
                p_input.i_next += n_byte;
                ap_val = None;
            }
            SQLITE_INSERT | SQLITE_DELETE => {
                let b_indirect = p_input.buf[p_input.i_next + 1];
                let e_type2 = if e_type == SQLITE_DELETE { SQLITE_INSERT } else { SQLITE_DELETE };
                p_input.i_next += 2;
                let mut n_byte = 0;
                rc = session_changeset_buffer_record(p_input, n_col, &mut n_byte);
                append_byte(&mut s_out, e_type2, &mut rc);
                append_byte(&mut s_out, b_indirect, &mut rc);
                if rc == SQLITE_OK {
                    append_blob(&mut s_out, &p_input.buf[p_input.i_next..p_input.i_next + n_byte], &mut rc);
                    p_input.i_next += n_byte;
                }
                if rc != SQLITE_OK {
                    break 'outer;
                }
            }
            SQLITE_UPDATE => {
                // sqlite3_malloc64(sizeof(apVal[0])*nCol*2) (line 4307)
                if ap_val.is_none() {
                    match malloc64(std::mem::size_of::<usize>() * n_col * 2) {
                        Ok(g) => ap_val = Some((vec![None; n_col * 2], g, (0..n_col * 2).map(|_| ValueGuard::default()).collect())),
                        Err(e) => {
                            rc = e;
                            break 'outer;
                        }
                    }
                }
                let ab_pk: &[u8] = &s_pk;
                let (ap_val, _, ap_guard) = ap_val.as_mut().expect("apVal");
                // Write the header for the new UPDATE change. Same as the original.
                append_byte(&mut s_out, e_type, &mut rc);
                append_byte(&mut s_out, p_input.buf[p_input.i_next + 1], &mut rc);
                // Read the old.* and new.* records for the update change.
                p_input.i_next += 2;
                rc = session_read_record(p_input, n_col, None, &mut ap_val[..n_col], &mut ap_guard[..n_col], None);
                if rc == SQLITE_OK {
                    rc = session_read_record(p_input, n_col, None, &mut ap_val[n_col..], &mut ap_guard[n_col..], None);
                }
                // Write the new old.* record: the PK columns from the original old.* record,
                // and the other values from the original new.* record.
                if rc == SQLITE_OK {
                    for i_col in 0..n_col {
                        let v = &ap_val[i_col + if ab_pk[i_col] != 0 { 0 } else { n_col }];
                        append_value(&mut s_out, v.as_ref(), &mut rc);
                    }
                    // Write the new new.* record: a copy of all values from the original
                    // old.* record, except for the PK columns, which are "undefined".
                    for i_col in 0..n_col {
                        let v = if ab_pk[i_col] != 0 { None } else { ap_val[i_col].as_ref() };
                        append_value(&mut s_out, v, &mut rc);
                    }
                }
                // for(iCol=0; iCol<nCol*2; iCol++) sqlite3ValueFree(apVal[iCol]); memset(...)
                for v in ap_val.iter_mut() {
                    *v = None;
                }
                for g in ap_guard.iter_mut() {
                    *g = ValueGuard::default();
                }
                if rc != SQLITE_OK {
                    break 'outer;
                }
            }
            _ => {
                rc = SQLITE_CORRUPT;
                break 'outer;
            }
        }
        if let Some(xo) = x_output.as_mut()
            && s_out.len() >= strm_chunk_size()
        {
            rc = xo(&s_out);
            s_out.clear();
            if rc != SQLITE_OK {
                break;
            }
        }
    }
    if rc != SQLITE_OK {
        return (rc, Vec::new());
    }
    if x_output.is_none() {
        return (SQLITE_OK, s_out.into_vec());
    }
    if !s_out.is_empty()
        && let Some(xo) = x_output.as_mut()
    {
        rc = xo(&s_out);
    }
    (rc, Vec::new())
}

/// `sqlite3changeset_invert()` (line 4347)
pub fn changeset_invert(changeset: &[u8]) -> Result<Vec<u8>, i32> {
    let mut input = SessionInput::from_bytes(changeset);
    match session_changeset_invert(&mut input, None) {
        (SQLITE_OK, out) => Ok(out),
        (rc, _) => Err(rc),
    }
}

/// `sqlite3changeset_invert_strm()` (line 4366)
pub fn changeset_invert_strm(x_input: XInput, x_output: XOutput<'_>) -> i32 {
    let mut input = SessionInput::from_stream(x_input);
    session_changeset_invert(&mut input, Some(x_output)).0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `SESSION_MAX_BUFFER_SZ` is process-wide: every test that fills a session buffer holds this.
    fn limit_guard() -> std::sync::MutexGuard<'static, ()> {
        static L: std::sync::Mutex<()> = std::sync::Mutex::new(());
        L.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Sets `SESSION_MAX_BUFFER_SZ` for the life of the value.
    struct Limit(i64);
    impl Limit {
        fn set(n: i64) -> Limit {
            Limit(set_max_buffer_sz(n))
        }
    }
    impl Drop for Limit {
        fn drop(&mut self) {
            set_max_buffer_sz(self.0);
        }
    }

    /// `T t1(a PK, b)` with one INSERT (1, zeroblob(n)).
    fn big_insert(n: usize) -> Vec<u8> {
        let mut c = vec![b'T', 2, 1, 0];
        c.extend_from_slice(b"t1\0");
        c.extend_from_slice(&[SQLITE_INSERT, 0]);
        session_append_value(&mut c, Some(&Value::Integer(1)));
        session_append_value(&mut c, Some(&Value::Blob(vec![0; n])));
        c
    }

    /// A one-table changeset: INSERT (1,'a'); UPDATE (1,'a')->(1,'b'); DELETE (2,'c').
    fn sample() -> Vec<u8> {
        let mut c = vec![b'T', 2, 1, 0];
        c.extend_from_slice(b"t1\0");
        c.extend_from_slice(&[SQLITE_INSERT, 0]);
        session_append_value(&mut c, Some(&Value::Integer(1)));
        session_append_value(&mut c, Some(&Value::Text("a".into())));
        c.extend_from_slice(&[SQLITE_UPDATE, 0]);
        session_append_value(&mut c, Some(&Value::Integer(1)));
        session_append_value(&mut c, Some(&Value::Text("a".into())));
        session_append_value(&mut c, None);
        session_append_value(&mut c, Some(&Value::Text("b".into())));
        c.extend_from_slice(&[SQLITE_DELETE, 1]);
        session_append_value(&mut c, Some(&Value::Integer(2)));
        session_append_value(&mut c, Some(&Value::Text("c".into())));
        c
    }

    #[test]
    fn iterates_a_changeset() {
        let _g = limit_guard();
        let c = sample();
        let mut it = ChangesetIter::start_bytes(&c).expect("iterator");
        assert_eq!(it.next(), SQLITE_ROW);
        assert_eq!(it.op(), ("t1", 2, SQLITE_INSERT, false));
        assert_eq!(it.new_value(1).unwrap(), Some(&Value::Text("a".into())));
        assert_eq!(it.old(0), Err(SQLITE_MISUSE));
        assert_eq!(it.next(), SQLITE_ROW);
        assert_eq!(it.op().2, SQLITE_UPDATE);
        assert_eq!(it.old(1).unwrap(), Some(&Value::Text("a".into())));
        assert_eq!(it.new_value(0).unwrap(), None);
        assert_eq!(it.new_value(1).unwrap(), Some(&Value::Text("b".into())));
        assert_eq!(it.next(), SQLITE_ROW);
        assert_eq!(it.op(), ("t1", 2, SQLITE_DELETE, true));
        assert_eq!(it.next(), SQLITE_DONE);
        assert_eq!(it.finalize(), SQLITE_OK);
    }

    #[test]
    fn inverts_and_streams() {
        let _g = limit_guard();
        let c = sample();
        let inv = changeset_invert(&c).unwrap();
        // inverting twice gives the original back (the UPDATE's undefined PK is preserved)
        assert_eq!(changeset_invert(&inv).unwrap(), c);
        // streaming input in 5-byte pieces and chunked output give the same bytes
        let data = c.clone();
        let mut at = 0;
        let x_in: XInput = Box::new(move |buf: &mut [u8]| {
            let n = buf.len().min(5).min(data.len() - at);
            buf[..n].copy_from_slice(&data[at..at + n]);
            at += n;
            (SQLITE_OK, n)
        });
        let mut out = Vec::new();
        let mut x_out = |d: &[u8]| {
            out.extend_from_slice(d);
            SQLITE_OK
        };
        assert_eq!(changeset_invert_strm(x_in, &mut x_out), SQLITE_OK);
        assert_eq!(out, inv);
        // a truncated changeset is corrupt
        assert_eq!(changeset_invert(&c[..c.len() - 3]), Err(SQLITE_CORRUPT));
    }

    /// A session called from its own `xOutput` callback gets a defined answer, not a deadlock
    /// (C has no session lock; see `Session::s`).
    #[test]
    fn xoutput_may_call_the_session() {
        let _g = limit_guard();
        // (process-wide compile options: see c_reference_tests::COMPILE_OPTIONS)
        let _options = crate::c_reference_tests::SessionOptionsOn::new();
        let conn = crate::Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE t1(a PRIMARY KEY, b)").unwrap();
        let s = Session::create(&conn, "main").unwrap();
        assert_eq!(s.attach(None), SQLITE_OK);
        conn.execute("INSERT INTO t1 VALUES(1, 2)").unwrap();
        let mut seen = Vec::new();
        let rc = s.changeset_strm(&conn, &mut |_d: &[u8]| {
            seen.push((s.enable(0), s.isempty(), s.attach(Some("t2")), s.changeset(&conn).err()));
            SQLITE_OK
        });
        assert_eq!(rc, SQLITE_OK);
        assert_eq!(seen, vec![(0, false, SQLITE_MISUSE, Some(SQLITE_MISUSE))]);
        // outside the callback it works again
        assert_eq!(s.enable(0), 0);
        s.delete(&conn);
    }

    /// Every `SessionBuffer` of C stops at `SESSION_MAX_BUFFER_SZ` (sqlite3session.c:1433-1455)
    /// with `SQLITE_NOMEM`: the inverted changeset (4276-4297), the changegroup output (6776),
    /// the rebased changeset (7196-7263) and a change under construction (7490).
    #[test]
    fn buffers_stop_at_the_limit() {
        let _g = limit_guard();
        let c = big_insert(150);
        let inv_ok = changeset_invert(&c).unwrap();
        let mut grp = changegroup::Changegroup::new().expect("changegroup");
        assert_eq!(grp.add(&c), SQLITE_OK);
        let reb = rebaser::Rebaser::default();
        {
            // the changeset is 170 bytes; each output buffer needs the header, the type, the
            // indirect flag and the record, 4 bytes more than the record alone
            let _l = Limit::set(165);
            assert_eq!(changeset_invert(&c), Err(SQLITE_NOMEM));
            assert_eq!(grp.output(None).0, SQLITE_NOMEM);
            assert_eq!(reb.rebase_bytes(&c).0, SQLITE_NOMEM);
        }
        {
            let _l = Limit::set(100);
            assert_eq!(grp.change_begin(SQLITE_INSERT, "t1", false, false).0, SQLITE_OK);
            assert_eq!(grp.change_blob(true, 1, &[0; 99]), SQLITE_NOMEM);
            assert_eq!(grp.change_blob(true, 1, &[0; 90]), SQLITE_OK);
            assert_eq!(grp.change_finish(true).0, SQLITE_OK);
        }
        // the same calls pass under the default limit
        assert_eq!(changeset_invert(&c).unwrap().len(), inv_ok.len());
        assert_eq!(grp.output(None).0, SQLITE_OK);
        assert_eq!(reb.rebase_bytes(&c).0, SQLITE_OK);
    }
}
