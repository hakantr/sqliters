//! Port of `sqlite/ext/misc/fossildelta.c:1-1176`:
//! Fossil delta SQL scalar functions (`delta_create`, `delta_apply`, `delta_output_size`)
//! and eponymous table-valued function `delta_parse(D)` (including trunk `9bff0f4` /
//! bug `6697a7a0eb` ERROR-row emission on malformed deltas).
#![forbid(unsafe_code)]

use std::sync::Arc;

use sqliters_types::membudget;
use sqliters_types::{
    ErrorCode, FunctionFlags, Result, RuntimeValue, SqliteError, Value, VTabConfigOption,
    VTabConstraintOp, VTabHostContext, VTabIndexInfo, VirtualCursor, VirtualTable,
    VirtualTableModule,
};

use crate::{Connection, ConnectionInner};

const NHASH: usize = 16;

/// Rolling hash (`fossildelta.c:80-137`).
///
/// Mirrors C's `char z[NHASH]` (signed `i8` on x86-64) so generated deltas match C byte-for-byte.
struct RollingHash {
    a: u16,
    b: u16,
    i: usize,
    z: [u8; NHASH],
}

impl RollingHash {
    fn init(z_in: &[u8]) -> Self {
        let mut a = (z_in[0] as i8) as u16;
        let mut b = a;
        for &byte in &z_in[1..NHASH] {
            a = a.wrapping_add((byte as i8) as u16);
            b = b.wrapping_add(a);
        }
        let mut z = [0u8; NHASH];
        z.copy_from_slice(&z_in[..NHASH]);
        Self { a, b, i: 0, z }
    }

    fn next(&mut self, c: u8) {
        let old = (self.z[self.i] as i8) as u16;
        self.z[self.i] = c;
        self.i = (self.i + 1) & (NHASH - 1);
        let c16 = (c as i8) as u16;
        self.a = self.a.wrapping_sub(old).wrapping_add(c16);
        self.b = self
            .b
            .wrapping_sub((NHASH as u16).wrapping_mul(old))
            .wrapping_add(self.a);
    }

    fn hash_32bit(&self) -> u32 {
        u32::from(self.a) | (u32::from(self.b) << 16)
    }
}

fn hash_once(z: &[u8]) -> u32 {
    let mut a = (z[0] as i8) as u16;
    let mut b = a;
    for &byte in &z[1..NHASH] {
        a = a.wrapping_add((byte as i8) as u16);
        b = b.wrapping_add(a);
    }
    u32::from(a) | (u32::from(b) << 16)
}

/// Write a base-64 integer (`putInt`, `fossildelta.c:142-158`).
fn put_int(mut v: u32, out: &mut Vec<u8>) {
    const DIGITS: &[u8; 64] =
        b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ_abcdefghijklmnopqrstuvwxyz~";
    if v == 0 {
        out.push(b'0');
        return;
    }
    let mut buf = [0u8; 20];
    let mut i = 0usize;
    while v > 0 {
        buf[i] = DIGITS[(v & 0x3f) as usize];
        v >>= 6;
        i += 1;
    }
    for j in (0..i).rev() {
        out.push(buf[j]);
    }
}

/// Decode a base-64 integer from `data[*pos..]` (`deltaGetInt`, `fossildelta.c:166-197`).
fn delta_get_int(data: &[u8], pos: &mut usize) -> u32 {
    const Z_VALUE: [i8; 256] = [
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
         0,  1,  2,  3,  4,  5,  6,  7,  8,  9, -1, -1, -1, -1, -1, -1,
        -1, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
        25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, -1, -1, -1, -1, 36,
        -1, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51,
        52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, -1, -1, -1, 63, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
    ];
    let mut v = 0u32;
    let mut p = *pos;
    while p < data.len() {
        let c = Z_VALUE[usize::from(data[p])];
        if c < 0 {
            break;
        }
        v = (v << 6).wrapping_add(c as u32);
        p += 1;
    }
    *pos = p;
    v
}

/// Number of base-64 digits (`digit_count`, `fossildelta.c:202-209`).
fn digit_count(v: i32) -> usize {
    if v <= 0 {
        return 1;
    }
    let mut i = 1usize;
    let mut u = v as u32;
    loop {
        u >>= 6;
        if u == 0 {
            break;
        }
        i += 1;
    }
    i
}

/// 32-bit big-endian checksum (`checksum`, `fossildelta.c:224-273`).
fn checksum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    let (chunks, rem) = data.as_chunks::<4>();
    for chunk in chunks {
        sum = sum.wrapping_add(u32::from_be_bytes(*chunk));
    }
    match rem.len() {
        3 => {
            sum = sum.wrapping_add(u32::from(rem[2]) << 8);
            sum = sum.wrapping_add(u32::from(rem[1]) << 16);
            sum = sum.wrapping_add(u32::from(rem[0]) << 24);
        }
        2 => {
            sum = sum.wrapping_add(u32::from(rem[1]) << 16);
            sum = sum.wrapping_add(u32::from(rem[0]) << 24);
        }
        1 => {
            sum = sum.wrapping_add(u32::from(rem[0]) << 24);
        }
        _ => {}
    }
    sum
}

fn nomem() -> SqliteError {
    SqliteError::new(ErrorCode::NoMem, "out of memory")
}

/// `delta_create()` (`fossildelta.c:331-525`).
fn delta_create_bytes(src: &[u8], out: &[u8]) -> Result<Vec<u8>> {
    let cap = out.len().saturating_add(70);
    let _out_guard = membudget::charge(cap, membudget::Kind::Heap).map_err(|_| nomem())?;
    let mut delta = Vec::new();
    delta.try_reserve_exact(cap).map_err(|_| nomem())?;

    put_int(out.len() as u32, &mut delta);
    delta.push(b'\n');

    if src.len() <= NHASH {
        put_int(out.len() as u32, &mut delta);
        delta.push(b':');
        delta.extend_from_slice(out);
        put_int(checksum(out), &mut delta);
        delta.push(b';');
        return Ok(delta);
    }

    let n_hash = src.len() / NHASH;
    let table_bytes = n_hash
        .checked_mul(2)
        .and_then(|n| n.checked_mul(std::mem::size_of::<i32>()))
        .ok_or_else(nomem)?;
    let _tbl_guard = membudget::charge(table_bytes, membudget::Kind::Heap).map_err(|_| nomem())?;
    let mut collide = Vec::new();
    collide.try_reserve_exact(n_hash).map_err(|_| nomem())?;
    collide.resize(n_hash, -1i32);
    let mut landmark = Vec::new();
    landmark.try_reserve_exact(n_hash).map_err(|_| nomem())?;
    landmark.resize(n_hash, -1i32);

    let mut i = 0usize;
    while i < src.len() - NHASH {
        let hv = (hash_once(&src[i..]) as usize) % n_hash;
        collide[i / NHASH] = landmark[hv];
        landmark[hv] = (i / NHASH) as i32;
        i += NHASH;
    }

    let mut base = 0usize;
    while base + NHASH < out.len() {
        let mut h = RollingHash::init(&out[base..]);
        let mut i = 0usize;
        let mut best_cnt = 0usize;
        let mut best_ofst = 0usize;
        let mut best_litsz = 0usize;

        loop {
            let hv = (h.hash_32bit() as usize) % n_hash;
            let mut i_block = landmark[hv];
            let mut limit = 250i32;

            while i_block >= 0 && limit > 0 {
                limit -= 1;
                let i_src = (i_block as usize) * NHASH;
                let mut y = base + i;
                let limit_x = if src.len() - i_src <= out.len() - y {
                    src.len()
                } else {
                    i_src + out.len() - y
                };
                let mut x = i_src;
                while x < limit_x {
                    if src[x] != out[y] {
                        break;
                    }
                    x += 1;
                    y += 1;
                }
                let j = (x as isize) - (i_src as isize) - 1;

                let mut k = 1usize;
                while k < i_src && k <= i {
                    if src[i_src - k] != out[base + i - k] {
                        break;
                    }
                    k += 1;
                }
                k -= 1;

                let ofst = i_src - k;
                let cnt = (j + (k as isize) + 1).max(0) as usize;
                let litsz = i - k;
                let sz = digit_count(litsz as i32)
                    + digit_count(cnt as i32)
                    + digit_count(ofst as i32)
                    + 3;
                if cnt >= sz && cnt > best_cnt {
                    best_cnt = cnt;
                    best_ofst = ofst;
                    best_litsz = litsz;
                }
                i_block = collide[i_block as usize];
            }

            if best_cnt > 0 {
                if best_litsz > 0 {
                    put_int(best_litsz as u32, &mut delta);
                    delta.push(b':');
                    delta.extend_from_slice(&out[base..base + best_litsz]);
                    base += best_litsz;
                }
                base += best_cnt;
                put_int(best_cnt as u32, &mut delta);
                delta.push(b'@');
                put_int(best_ofst as u32, &mut delta);
                delta.push(b',');
                break;
            }

            if base + i + NHASH >= out.len() {
                put_int((out.len() - base) as u32, &mut delta);
                delta.push(b':');
                delta.extend_from_slice(&out[base..]);
                base = out.len();
                break;
            }

            h.next(out[base + i + NHASH]);
            i += 1;
        }
    }

    if base < out.len() {
        put_int((out.len() - base) as u32, &mut delta);
        delta.push(b':');
        delta.extend_from_slice(&out[base..]);
    }
    put_int(checksum(out), &mut delta);
    delta.push(b';');
    Ok(delta)
}

/// `delta_output_size()` (`fossildelta.c:537-545`).
fn delta_output_size_bytes(delta: &[u8]) -> i64 {
    let mut pos = 0usize;
    let size = i64::from(delta_get_int(delta, &mut pos));
    if pos >= delta.len() || delta[pos] != b'\n' {
        return -1;
    }
    size
}

/// `delta_apply()` (`fossildelta.c:568-647`).
fn delta_apply_bytes(src: &[u8], delta: &[u8], out: &mut Vec<u8>) -> i64 {
    let mut pos = 0usize;
    let limit = u64::from(delta_get_int(delta, &mut pos));
    if pos >= delta.len() || delta[pos] != b'\n' {
        return -1;
    }
    pos += 1;
    let mut total = 0u64;
    while pos < delta.len() && delta[pos] != 0 {
        let cnt = delta_get_int(delta, &mut pos);
        if pos >= delta.len() {
            return -1;
        }
        match delta[pos] {
            b'@' => {
                pos += 1;
                let ofst = delta_get_int(delta, &mut pos);
                if pos >= delta.len() || delta[pos] != b',' {
                    return -1;
                }
                pos += 1;
                total = total.wrapping_add(u64::from(cnt));
                if total > limit {
                    return -1;
                }
                if u64::from(ofst) + u64::from(cnt) > src.len() as u64 {
                    return -1;
                }
                let start = ofst as usize;
                let end = start + (cnt as usize);
                out.extend_from_slice(&src[start..end]);
            }
            b':' => {
                pos += 1;
                total = total.wrapping_add(u64::from(cnt));
                if total > limit {
                    return -1;
                }
                if (cnt as usize) > delta.len() - pos {
                    return -1;
                }
                let end = pos + (cnt as usize);
                out.extend_from_slice(&delta[pos..end]);
                pos = end;
            }
            b';' => {
                if total != limit {
                    return -1;
                }
                return total as i64;
            }
            _ => return -1,
        }
    }
    -1
}

/// Convert a non-NULL SQL argument to raw bytes (`sqlite3_value_blob`).
fn value_blob_bytes(v: &Value) -> Vec<u8> {
    match v {
        Value::Null => Vec::new(),
        Value::Blob(b) => b.clone(),
        Value::Text(s) => s.as_bytes().to_vec(),
        Value::RawText(b) => b.clone(),
        Value::Integer(_) | Value::Real(_) => v.to_text_lossy().into_bytes(),
    }
}

/// `delta_create(X, Y)` (`fossildelta.c:654-685`).
fn delta_create_func(args: &[RuntimeValue]) -> Result<RuntimeValue> {
    if args[0].value.is_null() || args[1].value.is_null() {
        return Ok(RuntimeValue::plain(Value::Null));
    }
    let orig = value_blob_bytes(&args[0].value);
    let _g0 = if !orig.is_empty() {
        membudget::charge(orig.len(), membudget::Kind::Heap).map_err(|_| nomem())?
    } else {
        membudget::MemGuard::none()
    };
    let new_v = value_blob_bytes(&args[1].value);
    let _g1 = if !new_v.is_empty() {
        membudget::charge(new_v.len(), membudget::Kind::Heap).map_err(|_| nomem())?
    } else {
        membudget::MemGuard::none()
    };
    let delta = delta_create_bytes(&orig, &new_v)?;
    Ok(RuntimeValue::plain(Value::Blob(delta)))
}

/// `delta_apply(X, D)` (`fossildelta.c:692-736`).
fn delta_apply_func(args: &[RuntimeValue]) -> Result<RuntimeValue> {
    if args[0].value.is_null() || args[1].value.is_null() {
        return Ok(RuntimeValue::plain(Value::Null));
    }
    let orig = value_blob_bytes(&args[0].value);
    let _g0 = if !orig.is_empty() {
        membudget::charge(orig.len(), membudget::Kind::Heap).map_err(|_| nomem())?
    } else {
        membudget::MemGuard::none()
    };
    let delta = value_blob_bytes(&args[1].value);
    let _g1 = if !delta.is_empty() {
        membudget::charge(delta.len(), membudget::Kind::Heap).map_err(|_| nomem())?
    } else {
        membudget::MemGuard::none()
    };
    let n_out = delta_output_size_bytes(&delta);
    if n_out < 0 {
        return Err(SqliteError::new(ErrorCode::Error, "corrupt fossil delta"));
    }
    if n_out > 0x7fff_ffff {
        return Err(SqliteError::new(
            ErrorCode::TooBig,
            "string or blob too big",
        ));
    }
    let cap = (n_out as usize).saturating_add(1);
    let _guard = membudget::charge(cap, membudget::Kind::Heap).map_err(|_| nomem())?;
    let mut out = Vec::new();
    out.try_reserve_exact(cap).map_err(|_| nomem())?;
    let n_out2 = delta_apply_bytes(&orig, &delta, &mut out);
    if n_out2 != n_out {
        return Err(SqliteError::new(ErrorCode::Error, "corrupt fossil delta"));
    }
    Ok(RuntimeValue::plain(Value::Blob(out)))
}

/// `delta_output_size(D)` (`fossildelta.c:744-769`).
fn delta_output_size_func(args: &[RuntimeValue]) -> Result<RuntimeValue> {
    if args[0].value.is_null() {
        return Ok(RuntimeValue::plain(Value::Null));
    }
    let delta = value_blob_bytes(&args[0].value);
    let _g0 = if !delta.is_empty() {
        membudget::charge(delta.len(), membudget::Kind::Heap).map_err(|_| nomem())?
    } else {
        membudget::MemGuard::none()
    };
    let n_out = delta_output_size_bytes(&delta);
    if n_out < 0 {
        return Err(SqliteError::new(ErrorCode::Error, "corrupt fossil delta"));
    }
    Ok(RuntimeValue::plain(Value::Integer(n_out)))
}

// ============================================================================
// `delta_parse(D)` Eponymous Table-Valued Function (`fossildelta.c:795-1145`)
// ============================================================================

const DELTAPARSEVTAB_OP: usize = 0;
const DELTAPARSEVTAB_A1: usize = 1;
const DELTAPARSEVTAB_A2: usize = 2;
const DELTAPARSEVTAB_DELTA: usize = 3;

const DELTAPARSE_OP_SIZE: usize = 0;
const DELTAPARSE_OP_COPY: usize = 1;
const DELTAPARSE_OP_INSERT: usize = 2;
const DELTAPARSE_OP_CHECKSUM: usize = 3;
const DELTAPARSE_OP_ERROR: usize = 4;
const DELTAPARSE_OP_EOF: usize = 5;

const AZ_OP: [&str; 6] = ["SIZE", "COPY", "INSERT", "CHECKSUM", "ERROR", "EOF"];

#[derive(Debug, Default, Clone, Copy)]
struct DeltaParseModule;

impl VirtualTableModule for DeltaParseModule {
    fn name(&self) -> &str {
        "delta_parse"
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    fn is_eponymous_only(&self) -> bool {
        true
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn create(
        &self,
        _ctx: &mut dyn VTabHostContext,
        _args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        Err(SqliteError::new(
            ErrorCode::Error,
            "cannot create a delta_parse virtual table",
        ))
    }

    /// `deltaparsevtabConnect()` (`fossildelta.c:838-862`).
    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        _args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        ctx.declare_vtab("CREATE TABLE x(op,a1,a2,delta HIDDEN)")?;
        let _ = ctx.set_vtab_config(VTabConfigOption::Innocuous);
        Ok(Box::new(DeltaParseVtab))
    }
}

struct DeltaParseVtab;

impl VirtualTable for DeltaParseVtab {
    /// `deltaparsevtabBestIndex()` (`fossildelta.c:1089-1109`).
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        for (i, c) in info.constraints.iter().enumerate() {
            if c.i_column != DELTAPARSEVTAB_DELTA as i32 {
                continue;
            }
            if !c.usable {
                continue;
            }
            if c.op != VTabConstraintOp::Eq {
                continue;
            }
            info.constraint_usage[i].argv_index = 1;
            info.constraint_usage[i].omit = true;
            info.estimated_cost = 1.0;
            info.estimated_rows = 10;
            info.idx_num = 1;
            return Ok(());
        }
        info.idx_num = 0;
        info.estimated_cost = f64::from(0x7fff_ffff);
        info.estimated_rows = 0x7fff_ffff;
        Err(SqliteError::new(
            ErrorCode::Constraint,
            "constraint failed",
        ))
    }

    /// `deltaparsevtabOpen()` (`fossildelta.c:878-885`).
    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(DeltaParseCursor {
            delta: Vec::new(),
            _guard: membudget::MemGuard::none(),
            i_cursor: 0,
            i_next: 0,
            e_op: DELTAPARSE_OP_EOF,
            a1: 0,
            a2: 0,
        }))
    }
}

struct DeltaParseCursor {
    delta: Vec<u8>,
    _guard: membudget::MemGuard,
    i_cursor: usize,
    i_next: usize,
    e_op: usize,
    a1: u32,
    a2: u32,
}

impl VirtualCursor for DeltaParseCursor {
    /// `deltaparsevtabFilter()` (`fossildelta.c:1037-1079`).
    fn filter(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        self.e_op = DELTAPARSE_OP_EOF;
        self.i_cursor = 0;
        if idx_num != 1 {
            return Ok(());
        }
        let Some(arg0) = args.first() else {
            return Ok(());
        };
        if arg0.is_null() {
            return Ok(());
        }
        let bytes = value_blob_bytes(arg0);
        if bytes.is_empty() {
            return Ok(());
        }
        let guard = membudget::charge(bytes.len().saturating_add(1), membudget::Kind::Heap)
            .map_err(|_| nomem())?;
        self.delta = bytes;
        self._guard = guard;

        let mut pos = 0usize;
        self.e_op = DELTAPARSE_OP_SIZE;
        self.a1 = delta_get_int(&self.delta, &mut pos);
        if pos >= self.delta.len() || self.delta[pos] != b'\n' {
            self.e_op = DELTAPARSE_OP_ERROR;
            self.a1 = pos as u32;
            self.a2 = 0;
            self.i_next = self.delta.len();
            return Ok(());
        }
        self.i_next = pos + 1;
        Ok(())
    }

    /// `deltaparsevtabNext()` (`fossildelta.c:906-967`).
    fn next(&mut self) -> Result<()> {
        if self.e_op == DELTAPARSE_OP_CHECKSUM || self.e_op == DELTAPARSE_OP_ERROR {
            self.e_op = DELTAPARSE_OP_EOF;
            return Ok(());
        }
        self.i_cursor = self.i_next;
        let mut pos = self.i_cursor;
        self.a1 = delta_get_int(&self.delta, &mut pos);
        let ch = if pos < self.delta.len() {
            self.delta[pos]
        } else {
            0
        };
        match ch {
            b'@' => {
                pos += 1;
                self.a2 = delta_get_int(&self.delta, &mut pos);
                if pos >= self.delta.len() || self.delta[pos] != b',' {
                    self.e_op = DELTAPARSE_OP_ERROR;
                } else {
                    self.e_op = DELTAPARSE_OP_COPY;
                    self.i_next = pos + 1;
                }
            }
            b':' => {
                pos += 1;
                let rem = self.delta.len() - pos;
                if (self.a1 as usize) > rem {
                    self.e_op = DELTAPARSE_OP_ERROR;
                } else {
                    self.a2 = pos as u32;
                    self.e_op = DELTAPARSE_OP_INSERT;
                    self.i_next = pos + (self.a1 as usize);
                }
            }
            b';' => {
                self.e_op = DELTAPARSE_OP_CHECKSUM;
                self.i_next = self.delta.len();
            }
            _ => {
                self.e_op = DELTAPARSE_OP_ERROR;
            }
        }
        if self.e_op == DELTAPARSE_OP_ERROR {
            self.a1 = pos as u32;
            self.i_next = self.delta.len();
        }
        Ok(())
    }

    /// `deltaparsevtabEof()` (`fossildelta.c:1025-1028`).
    fn eof(&self) -> bool {
        self.e_op == DELTAPARSE_OP_EOF
    }

    /// `deltaparsevtabColumn()` (`fossildelta.c:974-1007`).
    fn column(&self, col_idx: usize) -> Result<Value> {
        Ok(match col_idx {
            DELTAPARSEVTAB_OP => Value::Text(AZ_OP[self.e_op].to_owned()),
            DELTAPARSEVTAB_A1 => Value::Integer(i64::from(self.a1)),
            DELTAPARSEVTAB_A2 => {
                if self.e_op == DELTAPARSE_OP_COPY {
                    Value::Integer(i64::from(self.a2))
                } else if self.e_op == DELTAPARSE_OP_INSERT {
                    let start = self.a2 as usize;
                    let len = self.a1 as usize;
                    if start.saturating_add(len) > self.delta.len() {
                        Value::Blob(vec![0u8; len])
                    } else {
                        Value::Blob(self.delta[start..start + len].to_vec())
                    }
                } else {
                    Value::Null
                }
            }
            DELTAPARSEVTAB_DELTA => Value::Blob(self.delta.clone()),
            _ => Value::Null,
        })
    }

    /// `deltaparsevtabRowid()` (`fossildelta.c:1014-1018`).
    fn rowid(&self) -> Result<i64> {
        Ok(self.i_cursor as i64)
    }
}

/// `sqlite3_fossildelta_init()` (`fossildelta.c:1150-1176`) on an unlocked `ConnectionInner`.
pub(crate) fn register_in_inner(inner: &mut ConnectionInner) -> Result<()> {
    let flags = FunctionFlags::INNOCUOUS;
    inner
        .functions
        .register_scalar("delta_create", Some(2), flags, delta_create_func);
    inner
        .functions
        .register_scalar("delta_apply", Some(2), flags, delta_apply_func);
    inner
        .functions
        .register_scalar("delta_output_size", Some(1), flags, delta_output_size_func);
    inner
        .db_set
        .vtab_registry_mut()
        .register_module(Arc::new(DeltaParseModule));
    inner.schema_generation += 1;
    inner.v1_expire_generation += 1;
    Ok(())
}

/// Register the `fossildelta` extension on `conn` (`sqlite3_fossildelta_init`).
pub fn register(conn: &Connection) -> Result<()> {
    let mut session = conn.shared.enter()?;
    register_in_inner(session.inner_mut())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fossildelta_roundtrip_and_copy_ops() {
        let conn = Connection::open_in_memory().unwrap();
        register(&conn).unwrap();
        let src = b"0123456789abcdef0123456789abcdef_shared_middle_section_0123456789abcdef";
        let dst = b"PREFIX_0123456789abcdef_shared_middle_section_0123456789abcdef_SUFFIX";
        let rows = conn
            .query(
                "SELECT delta_apply(?1, delta_create(?1, ?2)), delta_output_size(delta_create(?1, ?2))",
                &[Value::Blob(src.to_vec()), Value::Blob(dst.to_vec())],
            )
            .unwrap()
            .rows;
        assert_eq!(rows[0].values()[0], Value::Blob(dst.to_vec()));
        assert_eq!(rows[0].values()[1], Value::Integer(dst.len() as i64));

        let ops = conn
            .query(
                "SELECT op FROM delta_parse(delta_create(?1, ?2))",
                &[Value::Blob(src.to_vec()), Value::Blob(dst.to_vec())],
            )
            .unwrap()
            .rows;
        let names: Vec<String> = ops.iter().map(|r| r.values()[0].to_text_lossy()).collect();
        assert_eq!(names.first().map(String::as_str), Some("SIZE"));
        assert!(names.iter().any(|n| n == "COPY"));
        assert_eq!(names.last().map(String::as_str), Some("CHECKSUM"));

        // Bug 6697a7a0eb: malformed delta ends with ERROR row
        let bad = conn
            .query(
                "SELECT rowid, op, a1 FROM delta_parse(X'310A313A41')",
                &[],
            )
            .unwrap()
            .rows;
        assert_eq!(bad.len(), 3);
        assert_eq!(bad[2].values()[0], Value::Integer(5));
        assert_eq!(bad[2].values()[1], Value::Text("ERROR".to_owned()));
        assert_eq!(bad[2].values()[2], Value::Integer(5));
    }
}
