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
// SessionInput (struct at line 270) and its buffering functions (lines 3476-3525)
// ---------------------------------------------------------------------------------------------

/// `struct SessionInput`: a changeset being read, from memory or from an `xInput` callback.
/// `a_data`/`n_data` of C are `buf`/`buf.len()` here (for an in-memory changeset `buf` holds
/// the whole changeset and `b_eof` is set).
pub struct SessionInput {
    pub b_no_discard: bool,
    pub i_current: usize,
    pub i_next: usize,
    pub buf: Vec<u8>,
    pub x_input: Option<XInput>,
    pub b_eof: bool,
}

impl SessionInput {
    /// An input over a changeset in memory.
    pub fn from_bytes(data: &[u8]) -> SessionInput {
        SessionInput { b_no_discard: false, i_current: 0, i_next: 0, buf: data.to_vec(), x_input: None, b_eof: true }
    }

    /// A streaming input.
    pub fn from_stream(x_input: XInput) -> SessionInput {
        SessionInput { b_no_discard: false, i_current: 0, i_next: 0, buf: Vec::new(), x_input: Some(x_input), b_eof: false }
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
                    ap_out[i] = Some(Value::Null);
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
    /// `bPatchset`
    pub b_patchset: bool,
    /// `bInvert`
    pub b_invert: bool,
    /// `bSkipEmpty`
    pub b_skip_empty: bool,
    /// `pConflict`: the row the apply conflict handler is told about (one value per column of
    /// the conflict statement, a snapshot of `sqlite3_column_value()`)
    pub conflict: Option<Vec<Value>>,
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
    /// `sessionChangesetStart()` (line 3397)
    pub fn start(input: SessionInput, b_invert: bool, b_skip_empty: bool) -> ChangesetIter {
        ChangesetIter {
            in_: input,
            rc: SQLITE_OK,
            n_col: 0,
            op: 0,
            b_indirect: false,
            z_tab: None,
            ab_pk: Vec::new(),
            ap_value: Vec::new(),
            b_patchset: false,
            b_invert,
            b_skip_empty,
            conflict: None,
        }
    }

    /// `sqlite3changeset_start()`
    pub fn start_bytes(changeset: &[u8]) -> ChangesetIter {
        Self::start(SessionInput::from_bytes(changeset), false, false)
    }

    /// `sqlite3changeset_start_v2()`
    pub fn start_v2(changeset: &[u8], flags: i32) -> ChangesetIter {
        Self::start(SessionInput::from_bytes(changeset), flags & SQLITE_CHANGESETSTART_INVERT != 0, false)
    }

    /// `sqlite3changeset_start_strm()`
    pub fn start_strm(x_input: XInput) -> ChangesetIter {
        Self::start(SessionInput::from_stream(x_input), false, false)
    }

    /// `sqlite3changeset_start_v2_strm()`
    pub fn start_v2_strm(x_input: XInput, flags: i32) -> ChangesetIter {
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
            } else {
                self.n_col = n_col.max(0) as usize;
                rc = SQLITE_CORRUPT;
            }
        }
        if rc == SQLITE_OK {
            let at = self.in_.i_next;
            self.ab_pk = self.in_.buf[at..at + self.n_col].to_vec();
            let name = &self.in_.buf[at + self.n_col..at + n_copy - 1];
            self.z_tab = Some(String::from_utf8_lossy(name).into_owned());
            self.in_.i_next += n_copy;
            self.ap_value = vec![None; self.n_col * 2];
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
                self.rc = session_read_record(&mut self.in_, n_col, None, &mut self.ap_value[new_off..new_off + n_col], pe);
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
    let mut s_out: Vec<u8> = Vec::new();
    let mut n_col = 0usize;
    let mut ab_pk: Vec<u8> = Vec::new();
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
                ab_pk = p_input.buf[p_input.i_next + n_var..p_input.i_next + n_var + n_col].to_vec();
                s_out.push(e_type);
                s_out.extend_from_slice(&p_input.buf[p_input.i_next..p_input.i_next + n_byte]);
                p_input.i_next += n_byte;
            }
            SQLITE_INSERT | SQLITE_DELETE => {
                let b_indirect = p_input.buf[p_input.i_next + 1];
                let e_type2 = if e_type == SQLITE_DELETE { SQLITE_INSERT } else { SQLITE_DELETE };
                p_input.i_next += 2;
                let mut n_byte = 0;
                rc = session_changeset_buffer_record(p_input, n_col, &mut n_byte);
                s_out.push(e_type2);
                s_out.push(b_indirect);
                if rc == SQLITE_OK {
                    s_out.extend_from_slice(&p_input.buf[p_input.i_next..p_input.i_next + n_byte]);
                    p_input.i_next += n_byte;
                } else {
                    break 'outer;
                }
            }
            SQLITE_UPDATE => {
                let mut ap_val: Vec<Option<Value>> = vec![None; n_col * 2];
                // Write the header for the new UPDATE change. Same as the original.
                s_out.push(e_type);
                s_out.push(p_input.buf[p_input.i_next + 1]);
                // Read the old.* and new.* records for the update change.
                p_input.i_next += 2;
                rc = session_read_record(p_input, n_col, None, &mut ap_val[..n_col], None);
                if rc == SQLITE_OK {
                    rc = session_read_record(p_input, n_col, None, &mut ap_val[n_col..], None);
                }
                // Write the new old.* record: the PK columns from the original old.* record,
                // and the other values from the original new.* record.
                if rc == SQLITE_OK {
                    for i_col in 0..n_col {
                        let v = &ap_val[i_col + if ab_pk[i_col] != 0 { 0 } else { n_col }];
                        session_append_value(&mut s_out, v.as_ref());
                    }
                    // Write the new new.* record: a copy of all values from the original
                    // old.* record, except for the PK columns, which are "undefined".
                    for i_col in 0..n_col {
                        let v = if ab_pk[i_col] != 0 { None } else { ap_val[i_col].as_ref() };
                        session_append_value(&mut s_out, v);
                    }
                } else {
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
        return (SQLITE_OK, s_out);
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
        let c = sample();
        let mut it = ChangesetIter::start_bytes(&c);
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
}
