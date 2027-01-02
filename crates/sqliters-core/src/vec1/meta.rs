//! Metadata column encoding, decoding, compression, filtering, and integrity
//! verification for `ext/vec1` (`sqlite/ext/vec1/vec1.c:5569-5600, 7315-8250, 9912-10960, 12208-12475`).
#![forbid(unsafe_code)]

use sqliters_types::{ErrorCode, Result, SqliteError, Value};

use super::math::{
    Vec1Buffer, charge_bytes, corrupt_vtab, get_u32, get_u64, get_varint, nomem, put_u32, put_u64,
    put_varint,
};

pub const VEC1_META_GENERIC: u32 = 0x01;
pub const VEC1_META_1BYTEINT: u32 = 0x02;
pub const VEC1_META_4BYTEINT: u32 = 0x04;
pub const VEC1_META_REAL: u32 = 0x08;
pub const VEC1_META_HASNULL: u32 = 0x10;

pub const VEC1_META_TYPEMASK: u32 =
    VEC1_META_GENERIC | VEC1_META_1BYTEINT | VEC1_META_4BYTEINT | VEC1_META_REAL;

pub const VEC1_META_SZHDR: usize = 8;
pub const VEC1_META_1BYTENULL: i64 = 255;
pub const VEC1_META_REALNULL: u64 = 0x7FF8_0000_0000_0001;
pub const VEC1_META_4BYTEMIN: i64 = -2_147_483_648;
pub const VEC1_META_4BYTEMAX: i64 = 2_147_483_646;
pub const VEC1_META_4BYTENULL: i64 = 2_147_483_647;
pub const VEC1_META_PADDING: usize = 20;

pub const VEC1_OP_EQ: u8 = b'A';
pub const VEC1_OP_LT: u8 = b'B';
pub const VEC1_OP_GT: u8 = b'C';
pub const VEC1_OP_LE: u8 = b'D';
pub const VEC1_OP_GE: u8 = b'E';
pub const VEC1_OP_IS: u8 = b'F';
pub const VEC1_OP_ISNULL: u8 = b'G';
pub const VEC1_OP_NOTNULL: u8 = b'H';
pub const VEC1_OP_IN: u8 = b'I';
pub const VEC1_OP_LIMIT: u8 = b'L';
pub const VEC1_OP_PARAMS: u8 = b'P';

/// SQLite value type codes matching C's `SQLITE_INTEGER` .. `SQLITE_NULL`.
pub const SQLITE_INTEGER: u8 = 1;
pub const SQLITE_FLOAT: u8 = 2;
pub const SQLITE_TEXT: u8 = 3;
pub const SQLITE_BLOB: u8 = 4;
pub const SQLITE_NULL: u8 = 5;

#[derive(Clone, Debug)]
pub enum Vec1MetaVal<'a> {
    Null,
    Integer(i64),
    Float(f64),
    Text(&'a [u8]),
    Blob(&'a [u8]),
}

#[derive(Clone, Debug)]
pub struct Vec1Filter {
    pub vop: u8,
    pub i_meta: usize,
    pub e_type: u8,
    pub i_val: i64,
    pub f_val: f64,
    pub data: Vec<u8>,
}

impl Vec1Filter {
    pub fn from_value(vop: u8, i_meta: usize, val: &Value) -> Result<Self> {
        let mut f = Self {
            vop,
            i_meta,
            e_type: SQLITE_NULL,
            i_val: 0,
            f_val: 0.0,
            data: Vec::new(),
        };
        match val {
            Value::Null => {
                f.e_type = SQLITE_NULL;
            }
            Value::Integer(i) => {
                f.e_type = SQLITE_INTEGER;
                f.i_val = *i;
            }
            Value::Real(r) => {
                f.e_type = SQLITE_FLOAT;
                f.f_val = *r;
            }
            Value::Text(s) => {
                let bytes = s.as_bytes();
                let _g = charge_bytes(bytes.len() + 1)?;
                f.e_type = SQLITE_TEXT;
                f.i_val = bytes.len() as i64;
                f.data = bytes.to_vec();
            }
            Value::RawText(bytes) => {
                let _g = charge_bytes(bytes.len() + 1)?;
                f.e_type = SQLITE_TEXT;
                f.i_val = bytes.len() as i64;
                f.data = bytes.clone();
            }
            Value::Blob(b) => {
                let _g = charge_bytes(b.len() + 1)?;
                f.e_type = SQLITE_BLOB;
                f.i_val = b.len() as i64;
                f.data = b.clone();
            }
        }
        Ok(f)
    }
}

/// `Vec1MetaBuilder` (`vec1.c:5745`).
pub struct Vec1MetaBuilder {
    pub buf: Vec1Buffer,
    pub flags: u32,
    pub format: u32,
}

impl Default for Vec1MetaBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl Vec1MetaBuilder {
    pub fn new() -> Self {
        Self {
            buf: Vec1Buffer::new(),
            flags: VEC1_META_1BYTEINT | VEC1_META_4BYTEINT | VEC1_META_REAL,
            format: VEC1_META_GENERIC,
        }
    }

    pub fn init_empty(&mut self) {
        self.flags = VEC1_META_1BYTEINT | VEC1_META_4BYTEINT | VEC1_META_REAL;
        self.format = VEC1_META_GENERIC;
        self.buf.n = VEC1_META_SZHDR;
    }
}

/// `vec1MetaValueRead` (`vec1.c:7386`).
pub fn meta_value_read<'a>(buf: &'a [u8], n: usize, pi_off: &mut usize) -> Result<Vec1MetaVal<'a>> {
    let mut i_off = *pi_off;
    if i_off >= n {
        return Err(corrupt_vtab());
    }
    let val = match buf[i_off] {
        0 => {
            i_off += 1;
            Vec1MetaVal::Null
        }
        1 => {
            if i_off + 2 > n {
                return Err(corrupt_vtab());
            }
            let v = i64::from(buf[i_off + 1]);
            i_off += 2;
            Vec1MetaVal::Integer(v)
        }
        2 => {
            if i_off + 5 > n {
                return Err(corrupt_vtab());
            }
            let v = i64::from(get_u32(&buf[i_off + 1..i_off + 5]) as i32);
            i_off += 5;
            Vec1MetaVal::Integer(v)
        }
        3 => {
            if i_off + 9 > n {
                return Err(corrupt_vtab());
            }
            let v = get_u64(&buf[i_off + 1..i_off + 9]) as i64;
            i_off += 9;
            Vec1MetaVal::Integer(v)
        }
        4 => {
            if i_off + 9 > n {
                return Err(corrupt_vtab());
            }
            let bits = get_u64(&buf[i_off + 1..i_off + 9]);
            i_off += 9;
            Vec1MetaVal::Float(f64::from_bits(bits))
        }
        _ => {
            let (vlen, e_type) = get_varint(&buf[i_off..]);
            i_off += vlen;
            let payload_len = ((e_type.wrapping_sub(5) / 2) & 0xFFFF_FFFF) as usize;
            let end = i_off.checked_add(payload_len).ok_or_else(corrupt_vtab)?;
            if end > n {
                return Err(corrupt_vtab());
            }
            let slice = &buf[i_off..end];
            i_off = end;
            if (e_type & 1) != 0 {
                Vec1MetaVal::Text(slice)
            } else {
                Vec1MetaVal::Blob(slice)
            }
        }
    };
    if i_off > n {
        return Err(corrupt_vtab());
    }
    *pi_off = i_off;
    Ok(val)
}

/// `vec1MetaValueSize` (`vec1.c:10007`).
pub fn meta_value_size(buf: &[u8]) -> usize {
    let Some(&b0) = buf.first() else {
        return 0;
    };
    match b0 {
        0 => 1,
        1 => 2,
        2 => 5,
        3 | 4 => 9,
        _ => {
            let (n, v) = get_varint(buf);
            let payload = ((v.wrapping_sub(5) / 2) & 0xFFFF_FFFF) as usize;
            payload.saturating_add(n)
        }
    }
}

/// `vec1AppendMetaValue` (`vec1.c:10627`).
pub fn append_meta_value(buf: &mut Vec1Buffer, val: &Value) -> Result<()> {
    match val {
        Value::Null => {
            buf.grow(1)?;
            let n = buf.n;
            buf.a[n] = 0x00;
            buf.n += 1;
        }
        Value::Integer(i_val) => {
            buf.grow(9)?;
            let n = buf.n;
            if (0..=254).contains(i_val) {
                buf.a[n] = 0x01;
                buf.a[n + 1] = (*i_val & 0xFF) as u8;
                buf.n += 2;
            } else if (VEC1_META_4BYTEMIN..=VEC1_META_4BYTEMAX).contains(i_val) {
                buf.a[n] = 0x02;
                put_u32(&mut buf.a[n + 1..n + 5], (*i_val as i32) as u32);
                buf.n += 5;
            } else {
                buf.a[n] = 0x03;
                put_u64(&mut buf.a[n + 1..n + 9], *i_val as u64);
                buf.n += 9;
            }
        }
        Value::Real(f_val) => {
            buf.grow(9)?;
            let n = buf.n;
            buf.a[n] = 0x04;
            put_u64(&mut buf.a[n + 1..n + 9], f_val.to_bits());
            buf.n += 9;
        }
        Value::Text(s) => {
            let bytes = s.as_bytes();
            buf.grow(bytes.len() + 10)?;
            let n = buf.n;
            let vn = put_varint(&mut buf.a[n..], (bytes.len() as u64) * 2 + 5);
            buf.a[n + vn..n + vn + bytes.len()].copy_from_slice(bytes);
            buf.n += vn + bytes.len();
        }
        Value::RawText(bytes) => {
            buf.grow(bytes.len() + 10)?;
            let n = buf.n;
            let vn = put_varint(&mut buf.a[n..], (bytes.len() as u64) * 2 + 5);
            buf.a[n + vn..n + vn + bytes.len()].copy_from_slice(bytes);
            buf.n += vn + bytes.len();
        }
        Value::Blob(bytes) => {
            buf.grow(bytes.len() + 10)?;
            let n = buf.n;
            let vn = put_varint(&mut buf.a[n..], (bytes.len() as u64) * 2 + 6);
            buf.a[n + vn..n + vn + bytes.len()].copy_from_slice(bytes);
            buf.n += vn + bytes.len();
        }
    }
    Ok(())
}

/// `vec1MetaValueUpdateFlags` (`vec1.c:10708`).
pub fn meta_value_update_flags(tag: u8, flags: &mut u32) {
    match tag {
        0 => *flags |= VEC1_META_HASNULL,
        1 => {}
        2 => *flags &= !VEC1_META_1BYTEINT,
        4 => *flags &= !(VEC1_META_1BYTEINT | VEC1_META_4BYTEINT),
        _ => *flags &= !(VEC1_META_1BYTEINT | VEC1_META_4BYTEINT | VEC1_META_REAL),
    }
}

/// `vec1ExpandMetaValue` (`vec1.c:10739`): convert compact meta format back to GENERIC.
pub fn expand_meta_value(p: &mut Vec1MetaBuilder) -> Result<()> {
    let orig = std::mem::take(&mut p.buf);
    p.buf.n = VEC1_META_SZHDR;
    let mut b_has_null = false;

    p.buf.grow(orig.n.saturating_mul(2).max(VEC1_META_SZHDR))?;
    let mut i_in = VEC1_META_SZHDR;
    let mut i_out = VEC1_META_SZHDR;

    while i_in < orig.n {
        if p.format == VEC1_META_1BYTEINT {
            let v = orig.a[i_in];
            i_in += 1;
            if i64::from(v) == VEC1_META_1BYTENULL {
                p.buf.a[i_out] = 0x00;
                i_out += 1;
                b_has_null = true;
            } else {
                p.buf.a[i_out] = 0x01;
                p.buf.a[i_out + 1] = v;
                i_out += 2;
            }
        } else if p.format == VEC1_META_4BYTEINT {
            let v = get_u32(&orig.a[i_in..i_in + 4]);
            i_in += 4;
            if i64::from(v as i32) == VEC1_META_4BYTENULL {
                p.buf.a[i_out] = 0x00;
                i_out += 1;
                b_has_null = true;
            } else {
                p.buf.a[i_out] = 0x02;
                put_u32(&mut p.buf.a[i_out + 1..i_out + 5], v);
                i_out += 5;
            }
        } else {
            let v = get_u64(&orig.a[i_in..i_in + 8]);
            i_in += 8;
            if v == VEC1_META_REALNULL {
                p.buf.a[i_out] = 0x00;
                i_out += 1;
                b_has_null = true;
            } else {
                p.buf.a[i_out] = 0x04;
                put_u64(&mut p.buf.a[i_out + 1..i_out + 9], v);
                i_out += 9;
            }
        }
    }
    p.buf.n = i_out;

    if p.format == VEC1_META_1BYTEINT {
        p.flags = VEC1_META_4BYTEINT | VEC1_META_1BYTEINT | VEC1_META_REAL;
    } else if p.format == VEC1_META_4BYTEINT {
        p.flags = VEC1_META_4BYTEINT | VEC1_META_REAL;
    } else {
        p.flags = VEC1_META_REAL;
    }
    p.format = VEC1_META_GENERIC;
    if b_has_null {
        p.flags |= VEC1_META_HASNULL;
    }
    Ok(())
}

/// Append a `Value` to a `Vec1MetaBuilder`, matching `vec1WriterMetaFromArray` (`vec1.c:10813`).
pub fn meta_builder_append_value(p_meta: &mut Vec1MetaBuilder, val: &Value) -> Result<()> {
    let mut need_generic = p_meta.format == VEC1_META_GENERIC;
    if !need_generic {
        p_meta.buf.grow(8)?;
        let n = p_meta.buf.n;
        let mut handled = false;
        match val {
            Value::Integer(i_val) => {
                if p_meta.format == VEC1_META_1BYTEINT {
                    if (0..=254).contains(i_val) {
                        p_meta.buf.a[n] = (*i_val & 0xFF) as u8;
                        p_meta.buf.n += 1;
                        handled = true;
                    }
                } else if (VEC1_META_4BYTEMIN..=VEC1_META_4BYTEMAX).contains(i_val) {
                    if p_meta.format == VEC1_META_4BYTEINT {
                        put_u32(&mut p_meta.buf.a[n..n + 4], (*i_val as i32) as u32);
                        p_meta.buf.n += 4;
                    } else {
                        let f_val = *i_val as f64;
                        put_u64(&mut p_meta.buf.a[n..n + 8], f_val.to_bits());
                        p_meta.buf.n += 8;
                    }
                    handled = true;
                }
            }
            Value::Real(f_val) if p_meta.format == VEC1_META_REAL => {
                put_u64(&mut p_meta.buf.a[n..n + 8], f_val.to_bits());
                p_meta.buf.n += 8;
                handled = true;
            }
            Value::Null => {
                if p_meta.format == VEC1_META_1BYTEINT {
                    p_meta.buf.a[n] = VEC1_META_1BYTENULL as u8;
                    p_meta.buf.n += 1;
                } else if p_meta.format == VEC1_META_4BYTEINT {
                    put_u32(&mut p_meta.buf.a[n..n + 4], VEC1_META_4BYTENULL as u32);
                    p_meta.buf.n += 4;
                } else {
                    put_u64(&mut p_meta.buf.a[n..n + 8], VEC1_META_REALNULL);
                    p_meta.buf.n += 8;
                }
                p_meta.flags |= VEC1_META_HASNULL;
                handled = true;
            }
            _ => {}
        }
        if !handled {
            expand_meta_value(p_meta)?;
            need_generic = true;
        }
    }
    if need_generic {
        let i_off = p_meta.buf.n;
        append_meta_value(&mut p_meta.buf, val)?;
        let tag = p_meta.buf.a[i_off];
        meta_value_update_flags(tag, &mut p_meta.flags);
    }
    Ok(())
}

/// Compact a `Vec1MetaBuilder` into its optimal storage format before writing to `%_meta`
/// (`vec1WriteMeta`, `vec1.c:9934`).
pub fn finalize_meta_builder(p: &mut Vec1MetaBuilder, n_entry: usize) -> Result<()> {
    if (p.format & VEC1_META_GENERIC) != 0
        && (p.flags & (VEC1_META_1BYTEINT | VEC1_META_4BYTEINT | VEC1_META_REAL)) != 0
    {
        let (sz_elem, i_null, new_fmt) = if (p.flags & VEC1_META_1BYTEINT) != 0 {
            (1usize, VEC1_META_1BYTENULL, VEC1_META_1BYTEINT)
        } else if (p.flags & VEC1_META_4BYTEINT) != 0 {
            (4usize, VEC1_META_4BYTENULL, VEC1_META_4BYTEINT)
        } else {
            (8usize, VEC1_META_REALNULL as i64, VEC1_META_REAL)
        };
        let mut buf = Vec1Buffer::new();
        buf.ensure_size(VEC1_META_SZHDR + n_entry * sz_elem)?;
        let mut i_in = VEC1_META_SZHDR;
        let mut i_out = VEC1_META_SZHDR;
        while i_in < p.buf.n {
            let val = meta_value_read(&p.buf.a, p.buf.n, &mut i_in)?;
            let encoded_i64: u64 = match val {
                Vec1MetaVal::Null => i_null as u64,
                Vec1MetaVal::Integer(iv) => {
                    if new_fmt == VEC1_META_REAL {
                        (iv as f64).to_bits()
                    } else {
                        iv as u64
                    }
                }
                Vec1MetaVal::Float(fv) => fv.to_bits(),
                _ => return Err(corrupt_vtab()),
            };
            if sz_elem == 1 {
                buf.a[i_out] = (encoded_i64 & 0xFF) as u8;
            } else if sz_elem == 4 {
                put_u32(&mut buf.a[i_out..i_out + 4], encoded_i64 as u32);
            } else {
                put_u64(&mut buf.a[i_out..i_out + 8], encoded_i64);
            }
            i_out += sz_elem;
        }
        buf.n = i_out;
        p.format = new_fmt;
        p.buf = buf;
    }

    p.buf.ensure_size(VEC1_META_SZHDR)?;
    let f = p.format | (p.flags & VEC1_META_HASNULL);
    put_u32(&mut p.buf.a[0..4], f);
    put_u32(&mut p.buf.a[4..8], n_entry as u32);
    Ok(())
}

/// Validate a `%_meta` blob header and size (`vec1ReadMeta`, `vec1.c:7345-7378`).
pub fn validate_meta_blob(buf: &[u8], n_expect: u32) -> Result<()> {
    if buf.len() < VEC1_META_SZHDR {
        return Err(corrupt_vtab());
    }
    let tflag = get_u32(&buf[0..4]) & VEC1_META_TYPEMASK;
    let n_entry = get_u32(&buf[4..8]);
    if n_entry != n_expect {
        return Err(corrupt_vtab());
    }
    let sz: usize = match tflag {
        VEC1_META_1BYTEINT => 1,
        VEC1_META_4BYTEINT => 4,
        VEC1_META_REAL => 8,
        VEC1_META_GENERIC => 0,
        _ => return Err(corrupt_vtab()),
    };
    if sz != 0 && buf.len() != VEC1_META_SZHDR + sz * (n_entry as usize) {
        return Err(corrupt_vtab());
    }
    Ok(())
}

/// `vec1IntegrityCheckMetaArray` (`vec1.c:12455`).
pub fn integrity_check_meta_array(buf: &[u8]) -> Result<()> {
    let flags = get_u32(&buf[0..4]);
    if (flags & VEC1_META_GENERIC) != 0 {
        let n_entry = get_u32(&buf[4..8]) as usize;
        let mut i_off = VEC1_META_SZHDR;
        for _ in 0..n_entry {
            let _ = meta_value_read(buf, buf.len(), &mut i_off)?;
        }
    }
    Ok(())
}

/// `vec1IntegrityMetaValue` (`vec1.c:12208`).
pub fn integrity_meta_value(buf: &[u8], pi_off: &mut usize, expected: Option<&Value>) -> Result<()> {
    let f = get_u32(&buf[0..4]);
    let mut i_off = *pi_off;
    let val = if (f & VEC1_META_1BYTEINT) != 0 {
        if i_off >= buf.len() {
            return Err(corrupt_vtab());
        }
        let v = i64::from(buf[i_off]);
        i_off += 1;
        if v == VEC1_META_1BYTENULL {
            Vec1MetaVal::Null
        } else {
            Vec1MetaVal::Integer(v)
        }
    } else if (f & VEC1_META_4BYTEINT) != 0 {
        if i_off + 4 > buf.len() {
            return Err(corrupt_vtab());
        }
        let v = i64::from(get_u32(&buf[i_off..i_off + 4]) as i32);
        i_off += 4;
        if v == VEC1_META_4BYTENULL {
            Vec1MetaVal::Null
        } else {
            Vec1MetaVal::Integer(v)
        }
    } else if (f & VEC1_META_REAL) != 0 {
        if i_off + 8 > buf.len() {
            return Err(corrupt_vtab());
        }
        let v = get_u64(&buf[i_off..i_off + 8]);
        i_off += 8;
        if v == VEC1_META_REALNULL {
            Vec1MetaVal::Null
        } else {
            Vec1MetaVal::Float(f64::from_bits(v))
        }
    } else {
        meta_value_read(buf, buf.len(), &mut i_off)?
    };

    *pi_off = i_off;

    if let Some(p_val) = expected {
        let matched = match p_val {
            Value::Null => matches!(val, Vec1MetaVal::Null),
            Value::Integer(iv) => match val {
                Vec1MetaVal::Integer(mv) => mv == *iv,
                Vec1MetaVal::Float(fv) => fv == (*iv as f64),
                _ => false,
            },
            Value::Real(fv) => matches!(val, Vec1MetaVal::Float(mv) if mv == *fv),
            Value::Text(s) => matches!(val, Vec1MetaVal::Text(b) if b == s.as_bytes()),
            Value::RawText(s) => matches!(val, Vec1MetaVal::Text(b) if b == s.as_slice()),
            Value::Blob(b) => matches!(val, Vec1MetaVal::Blob(mb) if mb == b.as_slice()),
        };
        if !matched {
            return Err(SqliteError::new(ErrorCode::Error, "meta-value mismatch"));
        }
    }
    Ok(())
}

// ============================================================================
// Metadata Filtering (`vec1.c:7455-8245`)
// ============================================================================

#[inline]
fn cmp_f64(a: f64, b: f64) -> i32 {
    if a == b {
        0
    } else if a > b {
        1
    } else {
        -1
    }
}

#[inline]
fn cmp_i64(a: i64, b: i64) -> i32 {
    if a == b {
        0
    } else if a > b {
        1
    } else {
        -1
    }
}

/// `vec1MetaValueFilter` (`vec1.c:7465`): returns `true` if EXCLUDED (filtered out),
/// `false` if passes the filter.
pub fn meta_value_filter_excluded(filters: &[Vec1Filter], idx: usize, meta: &Vec1MetaVal<'_>) -> bool {
    let f = &filters[idx];
    if f.vop == VEC1_OP_IN {
        let count = f.i_val as usize;
        for ii in 0..count {
            if !meta_value_filter_excluded(filters, idx + 1 + ii, meta) {
                return false;
            }
        }
        return true;
    }

    let cmp: i32 = match meta {
        Vec1MetaVal::Integer(m_i) => match f.e_type {
            SQLITE_NULL => return true,
            SQLITE_INTEGER => cmp_i64(f.i_val, *m_i),
            SQLITE_FLOAT => cmp_f64(f.f_val, *m_i as f64),
            _ => 1,
        },
        Vec1MetaVal::Float(m_f) => match f.e_type {
            SQLITE_NULL => return true,
            SQLITE_INTEGER => cmp_f64(f.i_val as f64, *m_f),
            SQLITE_FLOAT => cmp_f64(f.f_val, *m_f),
            _ => 1,
        },
        Vec1MetaVal::Null => {
            return !(f.vop == VEC1_OP_IS && f.e_type == SQLITE_NULL);
        }
        Vec1MetaVal::Text(m_bytes) => match f.e_type {
            SQLITE_NULL => return true,
            SQLITE_INTEGER | SQLITE_FLOAT => -1,
            SQLITE_TEXT => match f.data.as_slice().cmp(*m_bytes) {
                std::cmp::Ordering::Less => -1,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            },
            _ => 1,
        },
        Vec1MetaVal::Blob(m_bytes) => match f.e_type {
            SQLITE_NULL => return true,
            SQLITE_INTEGER | SQLITE_FLOAT | SQLITE_TEXT => -1,
            _ => match f.data.as_slice().cmp(*m_bytes) {
                std::cmp::Ordering::Less => -1,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            },
        },
    };

    match f.vop {
        VEC1_OP_IS | VEC1_OP_EQ => cmp != 0,
        VEC1_OP_LT => cmp <= 0,
        VEC1_OP_LE => cmp < 0,
        VEC1_OP_GT => cmp >= 0,
        VEC1_OP_GE => cmp > 0,
        _ => false, // VEC1_OP_NOTNULL
    }
}

/// `vec1FilterToIntOp` (`vec1.c:7587`).
fn filter_to_int_op(
    filters: &[Vec1Filter],
    idx: usize,
    i_min: i64,
    i_max: i64,
    e_null: i64,
) -> Result<(u8, i32, Vec<i32>)> {
    let f = &filters[idx];
    let mut res: i32 = -1;
    let mut rval: i32 = 0;
    let mut op: u8 = 0;
    let mut rvals: Vec<i32> = Vec::new();

    if f.vop == VEC1_OP_IN {
        let count = f.i_val as usize;
        let _g = charge_bytes(4 * (count + 1))?;
        rvals.try_reserve_exact(count).map_err(|_| nomem())?;
        for ii in 0..count {
            let (sub_op, sub_rval, _) = filter_to_int_op(filters, idx + 1 + ii, i_min, i_max, e_null)?;
            if sub_op == VEC1_OP_EQ {
                rvals.push(sub_rval);
            }
        }
        op = VEC1_OP_IN;
        rval = rvals.len() as i32;
    } else if f.vop == VEC1_OP_NOTNULL {
        res = 1;
    } else if f.e_type == SQLITE_NULL && f.vop == VEC1_OP_IS {
        rval = e_null as i32;
        op = VEC1_OP_EQ;
    } else if f.e_type != SQLITE_NULL {
        let mut i_val = f.i_val;
        if f.e_type == SQLITE_TEXT || f.e_type == SQLITE_BLOB {
            i_val = i_max + 10;
        } else if f.e_type == SQLITE_FLOAT {
            // Note: clamp out-of-range floats carefully as in C.
            if f.f_val < (i_min as f64) {
                i_val = i_min - 10;
            } else if f.f_val > (i_max as f64) {
                i_val = i_max + 10;
            } else {
                i_val = f.f_val as i64;
                if (i_val as f64) != f.f_val {
                    if f.vop == VEC1_OP_EQ || f.vop == VEC1_OP_IS {
                        i_val = i_min - 10;
                    } else {
                        // vec1.c:7674-7677 (trunk c1ef106): cast rounds towards zero;
                        // adjust so i_val is rounded down for GT/LE and rounded up for LT/GE.
                        if (i_val as f64) > f.f_val {
                            i_val -= 1;
                        }
                        if f.vop == VEC1_OP_LT || f.vop == VEC1_OP_GE {
                            i_val += 1;
                        }
                    }
                }
            }
        }
        if i_val < i_min {
            res = i32::from(f.vop == VEC1_OP_GT || f.vop == VEC1_OP_GE);
        } else if i_val > i_max {
            res = i32::from(f.vop == VEC1_OP_LT || f.vop == VEC1_OP_LE);
        } else {
            rval = i_val as i32;
            op = if f.vop == VEC1_OP_IS { VEC1_OP_EQ } else { f.vop };
        }
    }

    if res > 0 {
        op = VEC1_OP_LT;
        rval = e_null as i32;
    }
    Ok((op, rval, rvals))
}

/// Branchless 8-element SIMD-friendly scanner for `VEC1_META_1BYTEINT` (`vec1.c:7750`).
#[optimize(speed)]
#[inline]
fn meta_filter_1byte(data: &[u8], bitmask: &mut [u8], op: u8, rval: u8) {
    const NULL_U8: u8 = VEC1_META_1BYTENULL as u8;
    let (chunks16, rem16) = data.as_chunks::<16>();
    let (mask16_bytes, mask_rest) = bitmask.split_at_mut(chunks16.len() * 2);
    let (mask16, _) = mask16_bytes.as_chunks_mut::<2>();
    let (chunks8, rem) = rem16.as_chunks::<8>();
    let (mask8, mask_tail) = mask_rest.split_at_mut(chunks8.len());

    macro_rules! scan_1byte {
        ($excl:expr) => {{
            let excl_fn: fn(u8, u8) -> bool = $excl;
            for (m, c) in mask16.iter_mut().zip(chunks16.iter()) {
                let mut mask = 0u16;
                for (bit, &v) in c.iter().enumerate() {
                    mask |= u16::from(excl_fn(v, rval)) << bit;
                }
                m[0] |= mask as u8;
                m[1] |= (mask >> 8) as u8;
            }
            for (m, c) in mask8.iter_mut().zip(chunks8.iter()) {
                let mut mask = 0u8;
                for (bit, &v) in c.iter().enumerate() {
                    mask |= u8::from(excl_fn(v, rval)) << bit;
                }
                *m |= mask;
            }
            if !rem.is_empty() {
                let mut mask = 0u8;
                for (bit, &v) in rem.iter().enumerate() {
                    mask |= u8::from(excl_fn(v, rval)) << bit;
                }
                mask_tail[0] |= mask;
            }
        }};
    }

    match op {
        VEC1_OP_EQ => scan_1byte!(|v, r| v != r),
        VEC1_OP_GT => scan_1byte!(|v, r| (v <= r) | (v == NULL_U8)),
        VEC1_OP_LT => scan_1byte!(|v, r| v >= r),
        VEC1_OP_GE => scan_1byte!(|v, r| (v < r) | (v == NULL_U8)),
        VEC1_OP_LE => scan_1byte!(|v, r| v > r),
        _ => {}
    }
}

/// Branchless 8-element SIMD-friendly scanner for `VEC1_META_4BYTEINT` (`vec1.c:7950`).
#[optimize(speed)]
#[inline]
fn meta_filter_4byte(words: &[[u8; 4]], bitmask: &mut [u8], op: u8, rval: i32) {
    const NULL_I32: i32 = VEC1_META_4BYTENULL as i32;
    let (chunks, rem) = words.as_chunks::<8>();
    let (mask_main, mask_tail) = bitmask.split_at_mut(chunks.len());

    macro_rules! scan_4byte {
        ($excl:expr) => {{
            let excl_fn: fn(i32, i32) -> bool = $excl;
            for (m, c) in mask_main.iter_mut().zip(chunks.iter()) {
                let mut mask = 0u8;
                for (bit, w) in c.iter().enumerate() {
                    let v = i32::from_be_bytes(*w);
                    mask |= u8::from(excl_fn(v, rval)) << bit;
                }
                *m |= mask;
            }
            if !rem.is_empty() {
                let mut mask = 0u8;
                for (bit, w) in rem.iter().enumerate() {
                    let v = i32::from_be_bytes(*w);
                    mask |= u8::from(excl_fn(v, rval)) << bit;
                }
                mask_tail[0] |= mask;
            }
        }};
    }

    match op {
        VEC1_OP_EQ => scan_4byte!(|v, r| v != r),
        VEC1_OP_GT => scan_4byte!(|v, r| (v <= r) | (v == NULL_I32)),
        VEC1_OP_LT => scan_4byte!(|v, r| v >= r),
        VEC1_OP_GE => scan_4byte!(|v, r| (v < r) | (v == NULL_I32)),
        VEC1_OP_LE => scan_4byte!(|v, r| v > r),
        _ => {}
    }
}

/// Apply one meta filter over a loaded `%_meta` blob, setting bit `j` in `bitmask`
/// for every entry excluded by the filter (`vec1DoMetaFilters` inner body, `vec1.c:8150-8245`).
#[optimize(speed)]
pub fn apply_meta_filter_blob(
    filters: &[Vec1Filter],
    filter_idx: usize,
    n_entry: usize,
    meta_buf: &[u8],
    bitmask: &mut [u8],
) -> Result<()> {
    let f = get_u32(&meta_buf[0..4]);
    if (f & (VEC1_META_1BYTEINT | VEC1_META_4BYTEINT)) != 0 {
        let sz_int: usize = if (f & VEC1_META_4BYTEINT) != 0 { 4 } else { 1 };
        if meta_buf.len() < VEC1_META_SZHDR + n_entry * sz_int {
            return Err(corrupt_vtab());
        }
        let (i_min, i_max, e_null) = if sz_int == 4 {
            (VEC1_META_4BYTEMIN, VEC1_META_4BYTEMAX, VEC1_META_4BYTENULL)
        } else {
            (0, 254, VEC1_META_1BYTENULL)
        };
        let (op, rval, rvals) = filter_to_int_op(filters, filter_idx, i_min, i_max, e_null)?;
        if op == 0 {
            bitmask.fill(0xFF);
        } else if matches!(
            op,
            VEC1_OP_EQ | VEC1_OP_GT | VEC1_OP_LT | VEC1_OP_GE | VEC1_OP_LE
        ) {
            let data = &meta_buf[VEC1_META_SZHDR..VEC1_META_SZHDR + n_entry * sz_int];
            if sz_int == 1 {
                debug_assert!((0..=255).contains(&rval));
                meta_filter_1byte(data, bitmask, op, rval as u8);
            } else {
                let words = data.as_chunks::<4>().0;
                meta_filter_4byte(words, bitmask, op, rval);
            }
        } else {
            let data = &meta_buf[VEC1_META_SZHDR..VEC1_META_SZHDR + n_entry * sz_int];
            for jj in 0..n_entry {
                let i_val = if sz_int == 1 {
                    i32::from(data[jj])
                } else {
                    get_u32(&data[jj * 4..jj * 4 + 4]) as i32
                };
                let pass = op == VEC1_OP_IN && rvals.contains(&i_val);
                if !pass {
                    bitmask[jj / 8] |= 1 << (jj % 8);
                }
            }
        }
    } else if (f & VEC1_META_REAL) != 0 {
        if meta_buf.len() < VEC1_META_SZHDR + n_entry * 8 {
            return Err(corrupt_vtab());
        }
        for jj in 0..n_entry {
            let off = VEC1_META_SZHDR + jj * 8;
            let bits = get_u64(&meta_buf[off..off + 8]);
            let val = if bits == VEC1_META_REALNULL {
                Vec1MetaVal::Null
            } else {
                Vec1MetaVal::Float(f64::from_bits(bits))
            };
            if meta_value_filter_excluded(filters, filter_idx, &val) {
                bitmask[jj / 8] |= 1 << (jj % 8);
            }
        }
    } else {
        let mut i_off = VEC1_META_SZHDR;
        for jj in 0..n_entry {
            let val = meta_value_read(meta_buf, meta_buf.len(), &mut i_off)?;
            if meta_value_filter_excluded(filters, filter_idx, &val) {
                bitmask[jj / 8] |= 1 << (jj % 8);
            }
        }
    }
    Ok(())
}
