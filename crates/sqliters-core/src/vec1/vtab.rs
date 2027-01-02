//! `vec1` and `vec1cat` virtual table modules (`sqlite/ext/vec1/vec1.c:5595-13010`).
#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};

use sqliters_types::{
    ErrorCode, Result, SQLITE_INDEX_SCAN_UNIQUE, SqliteError, VTabConfigOption, VTabConstraintOp,
    VTabHostContext, VTabIndexInfo, VTabIndexInfoCalls, VTabRiskFlags, VTabUpdateOperation, Value,
    VirtualCursor, VirtualTable, VirtualTableModule, membudget,
};

use super::math::{
    VEC1_BLOCKSIZE_DEFAULT, VEC1_BLOCKSIZE_MAX, VEC1_BLOCKSIZE_MIN, VEC1_BLOCKSIZE_MIN_DEFAULT,
    VEC1_CURRENT_FMTVERSION, VEC1_DISTANCE_COS, VEC1_DISTANCE_L2, VEC1_HEADER_SIZE, VEC1_MAX_K,
    VEC1_MODEL_BITQUANT, VEC1_MODEL_INDEX, VEC1_MODEL_RESIDUAL, VEC1_MODEL_ROTATE, VEC1_MODEL_WHT,
    VEC1_PQ_BLOCKSIZE, VEC1_PQ_CODEBOOK_SZ, VEC1_VECSIZE_MAX, VEC1_VECSIZE_MIN, Vec1AnnHeap,
    Vec1BucketResult, Vec1Buffer, Vec1Model, Vec1ModelHeader, alloc_tracked_vec, ann_result_sort,
    best_match_simple, bucket_is_near_tie, bucket_select, bucket_sort, bytes_is_non_finite,
    bytes_to_f32_vec, charge_bytes, check_vector_size, corrupt_vtab, cos_dist_bytes,
    f32_slice_to_byte_vec, float_within_tolerance, get_u32, get_u64, l2_dist, l2_dist_bytes, nomem,
    put_u32, put_u64, sub, sub_in_place, vector_norm2,
};
use super::meta::{
    SQLITE_BLOB, SQLITE_FLOAT, SQLITE_INTEGER, SQLITE_NULL, SQLITE_TEXT, VEC1_META_1BYTEINT,
    VEC1_META_4BYTEINT, VEC1_META_GENERIC, VEC1_META_PADDING, VEC1_META_SZHDR, VEC1_META_TYPEMASK,
    VEC1_OP_EQ, VEC1_OP_GE, VEC1_OP_GT, VEC1_OP_IN, VEC1_OP_IS, VEC1_OP_ISNULL, VEC1_OP_LE,
    VEC1_OP_LIMIT, VEC1_OP_LT, VEC1_OP_NOTNULL, VEC1_OP_PARAMS, Vec1Filter, Vec1MetaBuilder,
    append_meta_value, apply_meta_filter_blob, finalize_meta_builder, integrity_check_meta_array,
    integrity_meta_value, meta_builder_append_value, meta_value_size, meta_value_update_flags,
    validate_meta_blob,
};
use super::{
    JsonCfgEntry, Vec1TabList, config_distance, config_enum, hardware_timer,
    parse_json_config_vtab, value_int, value_int64, value_numeric_type,
};

// ============================================================================
// Constants (`vec1.c:5598-5825`)
// ============================================================================

const VEC1_LIST_64BIT: u32 = 0x01;
const VEC1_LIST_SORTED: u32 = 0x02;
const VEC1_LIST_SZHDR: usize = 12;

const VEC1_TOMBSTONE_32: i64 = 0xFFFF_FFFF;
const VEC1_TOMBSTONE_64: i64 = 0;

const VEC1_COLUMN_CMD: i32 = 0;
const VEC1_COLUMN_ARG: i32 = 1;
const VEC1_COLUMN_DISTANCE: i32 = 2;
const VEC1_COLUMN_VECTOR: i32 = 3;

const VEC1_CONFIG_MODEL: i32 = 0;
const VEC1_CONFIG_BLOCKSIZE: i32 = 1;
const VEC1_CONFIG_NELEM: i32 = 2;
const VEC1_CONFIG_BLOCKSIZE_MIN: i32 = 3;
const VEC1_CONFIG_FMTVERSION: i32 = 5;

const VEC1_BLOCKED_NONE: u8 = 0;
const VEC1_BLOCKED_PQ: u8 = 1;
const VEC1_BLOCKED_BIN: u8 = 2;

const VEC1_META_COLUMN_BITS: u32 = 8;
const VEC1_MAX_META_COLUMNS: usize = 1 << VEC1_META_COLUMN_BITS;

const VEC1_QINSTR_TOTAL: usize = 0;
const VEC1_QINSTR_INITQUERY: usize = 1;
const VEC1_QINSTR_COARSE: usize = 2;
const VEC1_QINSTR_IDXREAD: usize = 3;
const VEC1_QINSTR_METAREAD: usize = 4;
const VEC1_QINSTR_METASCAN: usize = 5;
const VEC1_QINSTR_LUT: usize = 6;
const VEC1_QINSTR_PQSCAN: usize = 7;
const VEC1_QINSTR_FINALSORT: usize = 8;
const VEC1_QINSTR_NCOUNTER: usize = 9;

const VEC1_INDEX_NONE: u8 = 1;
const VEC1_INDEX_FLAT: u8 = 2;

const HEX_DIGITS: [u8; 16] = *b"0123456789abcdef";

// ============================================================================
// SQL quoting & shadow schema helpers (`vec1.c:5645-5712, 6207-6328`)
// ============================================================================

/// SQLite `%Q`: single-quoted string literal with `'` doubled.
fn sql_q(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// SQLite `%q`: escape single quotes without adding outer quotes.
fn sql_esc(s: &str) -> String {
    s.replace('\'', "''")
}

/// Format `%Q.'%q_<suffix>'`.
fn shadow_tbl(z_db: &str, z_name: &str, suffix: &str) -> String {
    format!("{}.'{}_{}'", sql_q(z_db), sql_esc(z_name), suffix)
}

/// `vec1CheckColumnName` (`vec1.c:6224`).
fn check_column_name(z_name: &str) -> Result<()> {
    let bytes = z_name.as_bytes();
    let mut i = 0usize;
    let mut parsed = Vec::with_capacity(16);

    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }

    if i < bytes.len() && matches!(bytes[i], b'"' | b'\'' | b'`') {
        let q = bytes[i];
        i += 1;
        loop {
            if i >= bytes.len() {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "vec1: unmatched quote character",
                ));
            }
            if bytes[i] == q {
                i += 1;
                if i >= bytes.len() || bytes[i] != q {
                    break;
                }
            }
            if parsed.len() < 16 {
                parsed.push(bytes[i]);
            }
            i += 1;
        }
    } else if i < bytes.len() && bytes[i] == b'[' {
        i += 1;
        while i < bytes.len() && bytes[i] != b']' {
            if parsed.len() < 16 {
                parsed.push(bytes[i]);
            }
            i += 1;
        }
        if i >= bytes.len() {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "vec1: unmatched [ character",
            ));
        }
        i += 1;
    } else {
        while i < bytes.len() && !matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
            if parsed.len() < 16 {
                parsed.push(bytes[i]);
            }
            i += 1;
        }
    }

    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    if i < bytes.len() {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "vec1: trailing characters after column name",
        ));
    }

    if parsed.eq_ignore_ascii_case(b"rowid") || parsed.eq_ignore_ascii_case(b"distance") {
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("vec1: reserved column name: {z_name}"),
        ));
    }
    Ok(())
}

/// `vec1DeclareVtab` (`vec1.c:6284`).
/// Note: `VirtualTableModule::{create, connect}` passes only user arguments (`argv[3..]`).
fn declare_vec1_vtab(ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<()> {
    for a in args {
        check_column_name(a)?;
    }
    let z_vector = args.first().map_or("vector", String::as_str);
    let mut extra = String::new();
    for a in args.iter().skip(1) {
        extra.push_str(", ");
        extra.push_str(a);
    }
    let create_sql = format!(
        "CREATE TABLE v1(cmd HIDDEN, arg HIDDEN, distance HIDDEN, {z_vector} BLOB{extra})"
    );
    ctx.declare_vtab(&create_sql).map_err(|e| {
        if e.code == ErrorCode::NoMem {
            e
        } else {
            SqliteError::with_extended(e.extended_code, format!("vec1: {}", e.message))
        }
    })
}

/// Create the 5 shadow tables + `%_idx_idx` index (`vec1ShadowSchema`, `vec1.c:5645`).
fn create_shadow_schema(
    ctx: &mut dyn VTabHostContext,
    z_db: &str,
    z_tab: &str,
    n_meta: usize,
) -> Result<()> {
    let db_q = sql_q(z_db);
    let tab_e = sql_esc(z_tab);
    let mut meta_cols = String::new();
    for ii in 0..n_meta {
        meta_cols.push_str(&format!(", c{ii}"));
    }
    ctx.execute_sql(
        &format!("CREATE TABLE {db_q}.'{tab_e}_config'(id INTEGER PRIMARY KEY, val ANY)"),
        &[],
    )?;
    ctx.execute_sql(
        &format!("CREATE TABLE {db_q}.'{tab_e}_base'(id INTEGER PRIMARY KEY, vector BLOB{meta_cols})"),
        &[],
    )?;
    ctx.execute_sql(
        &format!(
            "CREATE TABLE {db_q}.'{tab_e}_idx'(id INTEGER PRIMARY KEY, bucket INTEGER, first INTEGER, last INTEGER, val BLOB)"
        ),
        &[],
    )?;
    ctx.execute_sql(
        &format!("CREATE INDEX {db_q}.'{tab_e}_idx_idx' ON '{tab_e}_idx'(bucket, first, last)"),
        &[],
    )?;
    ctx.execute_sql(
        &format!("CREATE TABLE {db_q}.'{tab_e}_model'(id INTEGER PRIMARY KEY, val BLOB)"),
        &[],
    )?;
    ctx.execute_sql(
        &format!("CREATE TABLE {db_q}.'{tab_e}_meta'(id INTEGER PRIMARY KEY, val BLOB)"),
        &[],
    )?;
    Ok(())
}

/// Drop the 5 shadow tables (`vec1DropShadowSchema`, `vec1.c:5699`).
fn drop_shadow_schema(ctx: &mut dyn VTabHostContext, z_db: &str, z_tab: &str) -> Result<()> {
    for suffix in ["config", "base", "idx", "model", "meta"] {
        ctx.execute_sql(
            &format!("DROP TABLE IF EXISTS {}", shadow_tbl(z_db, z_tab, suffix)),
            &[],
        )?;
    }
    Ok(())
}

#[inline]
fn list_blocked_offset(ii: usize, n_vector_size: usize) -> usize {
    (ii / VEC1_PQ_BLOCKSIZE) * VEC1_PQ_BLOCKSIZE * n_vector_size + (ii % VEC1_PQ_BLOCKSIZE)
}

#[inline]
fn list_norm_offset(ii: usize, n_codebook: usize) -> usize {
    (ii / VEC1_PQ_BLOCKSIZE) * VEC1_PQ_BLOCKSIZE * (n_codebook + 4) + (ii % VEC1_PQ_BLOCKSIZE) * 4
}

#[inline]
fn list_code_offset(ii: usize, n_codebook: usize) -> usize {
    (ii / VEC1_PQ_BLOCKSIZE) * VEC1_PQ_BLOCKSIZE * (n_codebook + 4)
        + (VEC1_PQ_BLOCKSIZE * 4)
        + (ii % VEC1_PQ_BLOCKSIZE)
}

#[inline]
fn tombstone_threshold(n_entry: usize) -> usize {
    (n_entry * 2) / 10
}

fn decode_meta_idx(z: &[u8]) -> usize {
    let hi = match z[0] {
        b'0'..=b'9' => (z[0] - b'0') as usize,
        b'a'..=b'f' => (10 + z[0] - b'a') as usize,
        _ => 0,
    };
    let lo = match z[1] {
        b'0'..=b'9' => (z[1] - b'0') as usize,
        b'a'..=b'f' => (10 + z[1] - b'a') as usize,
        _ => 0,
    };
    (hi << 4) | lo
}

// ============================================================================
// Persistent Config, ListBuilder, Writer, and Table Inner State
// ============================================================================

#[derive(Clone, Copy, Debug)]
pub struct Vec1Config {
    pub i_model_version: i64,
    pub n_blocksize: i32,
    pub n_blocksize_min: i32,
    pub n_elem: usize,
}

impl Default for Vec1Config {
    fn default() -> Self {
        Self {
            i_model_version: 0,
            n_blocksize: VEC1_BLOCKSIZE_DEFAULT,
            n_blocksize_min: VEC1_BLOCKSIZE_MIN_DEFAULT,
            n_elem: 0,
        }
    }
}

/// `Vec1ListBuilder` (`vec1.c:5753`).
pub struct Vec1ListBuilder {
    pub initialized: bool,
    pub n_vector_size: usize,
    pub i_bucket: usize,
    pub e_blocked: u8,
    pub i_id: i64,
    pub i_first: i64,
    pub i_last: i64,
    pub b_sorted: bool,
    pub sz_rowid: usize,
    pub n_tombstone: usize,
    pub buf_rowid: Vec1Buffer,
    pub buf_data: Vec1Buffer,
    pub a_meta: Vec<Vec1MetaBuilder>,
}

impl Vec1ListBuilder {
    fn empty(i_bucket: usize) -> Self {
        Self {
            initialized: false,
            n_vector_size: 0,
            i_bucket,
            e_blocked: VEC1_BLOCKED_NONE,
            i_id: 0,
            i_first: 0,
            i_last: 0,
            b_sorted: true,
            sz_rowid: 4,
            n_tombstone: 0,
            buf_rowid: Vec1Buffer::new(),
            buf_data: Vec1Buffer::new(),
            a_meta: Vec::new(),
        }
    }

    fn init(&mut self, mod_ref: &Vec1Model, cfg_n_elem: usize, n_meta: usize) -> Result<()> {
        self.initialized = true;
        self.sz_rowid = 4;
        self.b_sorted = true;
        self.i_id = 0;
        self.n_tombstone = 0;
        if mod_ref.hdr.n_codebook > 0 {
            self.e_blocked = if (mod_ref.hdr.flags & VEC1_MODEL_BITQUANT) != 0 {
                VEC1_BLOCKED_BIN
            } else {
                VEC1_BLOCKED_PQ
            };
            self.n_vector_size = mod_ref.encoded_vector_size();
        } else {
            self.n_vector_size = cfg_n_elem * 4;
            self.e_blocked = VEC1_BLOCKED_NONE;
        }
        if n_meta > 0 {
            let _g = charge_bytes(n_meta * 64)?;
            self.a_meta = (0..n_meta).map(|_| Vec1MetaBuilder::new()).collect();
            self.init_meta_array();
        }
        Ok(())
    }

    fn init_meta_array(&mut self) {
        for m in &mut self.a_meta {
            m.init_empty();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn load(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        z_db: &str,
        z_name: &str,
        mod_ref: &Vec1Model,
        cfg_n_elem: usize,
        n_meta: usize,
        i_id: i64,
        i_first: i64,
        i_last: i64,
        a_val: &[u8],
    ) -> Result<()> {
        if check_idx_size(mod_ref, cfg_n_elem, a_val) {
            return Err(corrupt_vtab());
        }
        let flags = get_u32(&a_val[0..4]);
        let n_entry = get_u32(&a_val[4..8]) as usize;
        self.n_tombstone = get_u32(&a_val[8..12]) as usize;
        self.sz_rowid = if (flags & VEC1_LIST_64BIT) != 0 { 8 } else { 4 };
        self.e_blocked = if (mod_ref.hdr.flags & VEC1_MODEL_BITQUANT) != 0 {
            VEC1_BLOCKED_BIN
        } else if mod_ref.hdr.n_codebook > 0 {
            VEC1_BLOCKED_PQ
        } else {
            VEC1_BLOCKED_NONE
        };
        self.b_sorted = (flags & VEC1_LIST_SORTED) != 0;
        self.i_first = i_first;
        self.i_last = i_last;
        self.i_id = i_id;

        let n_rowid = n_entry * self.sz_rowid;
        let n_data = a_val.len() - VEC1_LIST_SZHDR - n_rowid;
        self.buf_rowid.n = 0;
        self.buf_rowid.grow(n_rowid)?;
        self.buf_rowid.a[..n_rowid].copy_from_slice(&a_val[VEC1_LIST_SZHDR..VEC1_LIST_SZHDR + n_rowid]);
        self.buf_rowid.n = n_rowid;

        self.buf_data.n = 0;
        self.buf_data.grow(n_data)?;
        self.buf_data.a[..n_data].copy_from_slice(&a_val[VEC1_LIST_SZHDR + n_rowid..]);
        self.buf_data.n = n_data;

        for (ii, meta) in self.a_meta.iter_mut().enumerate().take(n_meta) {
            read_meta_into(ctx, z_db, z_name, n_entry as u32, &mut meta.buf, i_id, ii)?;
            let f = get_u32(&meta.buf.a[0..4]);
            meta.format = f & VEC1_META_TYPEMASK;
            meta.flags = f;
        }
        Ok(())
    }

    fn flush(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        z_db: &str,
        z_name: &str,
        n_meta: usize,
    ) -> Result<()> {
        if self.buf_rowid.n > 0 {
            let n_entry = self.buf_rowid.n / self.sz_rowid;
            let n_blob = VEC1_LIST_SZHDR + self.buf_rowid.n + self.buf_data.n;
            let (mut a_blob, _g) = alloc_tracked_vec::<u8>(n_blob)?;
            let mut flags = 0u32;
            if self.b_sorted {
                flags |= VEC1_LIST_SORTED;
            }
            if self.sz_rowid == 8 {
                flags |= VEC1_LIST_64BIT;
            }
            put_u32(&mut a_blob[0..4], flags);
            put_u32(&mut a_blob[4..8], n_entry as u32);
            put_u32(&mut a_blob[8..12], self.n_tombstone as u32);
            a_blob[VEC1_LIST_SZHDR..VEC1_LIST_SZHDR + self.buf_rowid.n]
                .copy_from_slice(self.buf_rowid.as_slice());
            if self.buf_data.n > 0 {
                a_blob[VEC1_LIST_SZHDR + self.buf_rowid.n..]
                    .copy_from_slice(self.buf_data.as_slice());
            }

            let idx_tbl = shadow_tbl(z_db, z_name, "idx");
            if self.i_id > 0 {
                ctx.execute_sql(
                    &format!("DELETE FROM {idx_tbl} WHERE id = ?"),
                    &[Value::Integer(self.i_id)],
                )?;
            }
            let id_param = if self.i_id == 0 {
                Value::Null
            } else {
                Value::Integer(self.i_id)
            };
            ctx.execute_sql_counted(
                &format!("INSERT INTO {idx_tbl}(id, bucket, first, last, val) VALUES(?,?,?,?,?)"),
                &[
                    id_param,
                    Value::Integer(self.i_bucket as i64),
                    Value::Integer(self.i_first),
                    Value::Integer(self.i_last),
                    Value::Blob(a_blob),
                ],
            )?;
            let i_id = ctx.last_insert_rowid();
            self.buf_rowid.n = 0;
            self.buf_data.n = 0;
            self.i_id = 0;

            let meta_tbl = shadow_tbl(z_db, z_name, "meta");
            for (ii, meta) in self.a_meta.iter_mut().enumerate().take(n_meta) {
                finalize_meta_builder(meta, n_entry)?;
                let i_meta_id = (i_id << VEC1_META_COLUMN_BITS) + (ii as i64);
                ctx.execute_sql(
                    &format!("REPLACE INTO {meta_tbl} VALUES(?, ?)"),
                    &[
                        Value::Integer(i_meta_id),
                        Value::Blob(meta.buf.as_slice().to_vec()),
                    ],
                )?;
                meta.buf.n = VEC1_META_SZHDR;
            }
            self.b_sorted = true;
        } else if self.i_id > 0 {
            let idx_tbl = shadow_tbl(z_db, z_name, "idx");
            ctx.execute_sql(
                &format!("DELETE FROM {idx_tbl} WHERE id = ?"),
                &[Value::Integer(self.i_id)],
            )?;
            if n_meta > 0 {
                let meta_tbl = shadow_tbl(z_db, z_name, "meta");
                let lo = self.i_id << VEC1_META_COLUMN_BITS;
                let hi = lo + 255;
                ctx.execute_sql(
                    &format!("DELETE FROM {meta_tbl} WHERE id BETWEEN ? AND ?"),
                    &[Value::Integer(lo), Value::Integer(hi)],
                )?;
            }
            self.i_id = 0;
        }
        Ok(())
    }

    /// `vec1ListBuilderCompress` (`vec1.c:10226`).
    fn compress(&mut self, n_meta: usize, i_del: i64) -> Result<()> {
        let n_entry = self.buf_rowid.n / self.sz_rowid;
        let tomb1 = if self.sz_rowid == 8 {
            VEC1_TOMBSTONE_64
        } else {
            VEC1_TOMBSTONE_32
        };
        let mut a_meta_in = vec![VEC1_META_SZHDR; n_meta];
        let mut a_meta_out = vec![VEC1_META_SZHDR; n_meta];
        if n_meta > 0 {
            let _g = charge_bytes(n_meta * 8)?;
        }

        self.i_first = i64::MAX;
        self.i_last = i64::MIN;
        let mut i_out = 0usize;

        for ii in 0..n_entry {
            let i_off = self.sz_rowid * ii;
            let i_rowid = if self.sz_rowid == 8 {
                get_u64(&self.buf_rowid.a[i_off..i_off + 8]) as i64
            } else {
                i64::from(get_u32(&self.buf_rowid.a[i_off..i_off + 4]))
            };
            let b_tomb = i_rowid == tomb1 || i_rowid == i_del;

            if !b_tomb {
                self.i_first = self.i_first.min(i_rowid);
                self.i_last = self.i_last.max(i_rowid);

                if ii != i_out {
                    let i_off2 = self.sz_rowid * i_out;
                    let sz_r = self.sz_rowid;
                    self.buf_rowid.a.copy_within(i_off..i_off + sz_r, i_off2);

                    if self.e_blocked == VEC1_BLOCKED_NONE {
                        let i1 = self.n_vector_size * i_out;
                        let i2 = self.n_vector_size * ii;
                        let vs = self.n_vector_size;
                        self.buf_data.a.copy_within(i2..i2 + vs, i1);
                    } else {
                        let (n_codebook, i_from, i_to) = if self.e_blocked == VEC1_BLOCKED_BIN {
                            let nc = self.n_vector_size - 4;
                            let n_from = list_norm_offset(ii, nc);
                            let n_to = list_norm_offset(i_out, nc);
                            self.buf_data.a.copy_within(n_from..n_from + 4, n_to);
                            (nc, list_code_offset(ii, nc), list_code_offset(i_out, nc))
                        } else {
                            let nc = self.n_vector_size;
                            (nc, list_blocked_offset(ii, nc), list_blocked_offset(i_out, nc))
                        };
                        for jj in 0..n_codebook {
                            let v = self.buf_data.a[i_from + jj * VEC1_PQ_BLOCKSIZE];
                            self.buf_data.a[i_to + jj * VEC1_PQ_BLOCKSIZE] = v;
                        }
                    }
                }
                i_out += 1;
            }

            for i_meta in 0..n_meta {
                let p_meta = &mut self.a_meta[i_meta];
                if p_meta.format == VEC1_META_GENERIC {
                    let pos_in = a_meta_in[i_meta];
                    if pos_in >= p_meta.buf.n {
                        return Err(corrupt_vtab());
                    }
                    let n_in = meta_value_size(&p_meta.buf.a[pos_in..]);
                    if n_in == 0 || n_in > p_meta.buf.n - pos_in {
                        return Err(corrupt_vtab());
                    }
                    if !b_tomb {
                        let pos_out = a_meta_out[i_meta];
                        if pos_in != pos_out {
                            p_meta.buf.a.copy_within(pos_in..pos_in + n_in, pos_out);
                        }
                        a_meta_out[i_meta] += n_in;
                    }
                    a_meta_in[i_meta] += n_in;
                } else {
                    let sz_elem = match p_meta.format {
                        VEC1_META_1BYTEINT => 1,
                        VEC1_META_4BYTEINT => 4,
                        _ => 8,
                    };
                    if !b_tomb {
                        let pos_in = a_meta_in[i_meta];
                        let pos_out = a_meta_out[i_meta];
                        if pos_in != pos_out {
                            p_meta.buf.a.copy_within(pos_in..pos_in + sz_elem, pos_out);
                        }
                        a_meta_out[i_meta] += sz_elem;
                    }
                    a_meta_in[i_meta] += sz_elem;
                }
            }
        }

        self.n_tombstone = 0;
        self.buf_rowid.n = i_out * self.sz_rowid;
        if self.e_blocked == VEC1_BLOCKED_NONE {
            self.buf_data.n = self.n_vector_size * i_out;
        } else {
            self.buf_data.n = self.n_vector_size
                * VEC1_PQ_BLOCKSIZE
                * i_out.div_ceil(VEC1_PQ_BLOCKSIZE);
        }
        for i_meta in 0..n_meta {
            self.a_meta[i_meta].buf.n = a_meta_out[i_meta];
        }
        Ok(())
    }

    /// `vec1ListBuilderAdd` (`vec1.c:10361`).
    #[allow(clippy::too_many_arguments)]
    fn add(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        z_db: &str,
        z_name: &str,
        n_meta: usize,
        n_blocksize: i32,
        i_rowid: i64,
        a_pq: &[u8],
    ) -> Result<()> {
        let n_final = self.buf_rowid.n + self.buf_data.n + self.sz_rowid + self.n_vector_size;
        if n_final > (n_blocksize as usize)
            || (self.sz_rowid == 4 && (!(0..VEC1_TOMBSTONE_32).contains(&i_rowid)))
            || (self.sz_rowid == 8 && i_rowid == VEC1_TOMBSTONE_64)
        {
            self.flush(ctx, z_db, z_name, n_meta)?;
            self.sz_rowid = if (0..VEC1_TOMBSTONE_32).contains(&i_rowid) {
                4
            } else {
                8
            };
            self.b_sorted = true;
            self.i_id = 0;
            self.n_tombstone = 0;
            self.init_meta_array();
        }

        if self.buf_rowid.n == 0 {
            self.i_first = i_rowid;
            self.i_last = i_rowid;
        } else if i_rowid < self.i_last {
            self.b_sorted = false;
            self.i_first = self.i_first.min(i_rowid);
        } else {
            self.i_last = i_rowid;
        }

        self.buf_rowid.grow(self.sz_rowid)?;
        if self.e_blocked == VEC1_BLOCKED_NONE {
            self.buf_data.grow(self.n_vector_size)?;
        } else {
            let n_entry = self.buf_rowid.n / self.sz_rowid;
            if n_entry.is_multiple_of(VEC1_PQ_BLOCKSIZE) {
                let n_req = VEC1_PQ_BLOCKSIZE * self.n_vector_size;
                self.buf_data.grow(n_req)?;
                let start = self.buf_data.n;
                self.buf_data.a[start..start + n_req].fill(0);
                self.buf_data.n += n_req;
            }
        }

        if self.e_blocked == VEC1_BLOCKED_NONE {
            if self.n_vector_size > 0 {
                let dst = self.buf_data.n;
                self.buf_data.a[dst..dst + self.n_vector_size]
                    .copy_from_slice(&a_pq[..self.n_vector_size]);
                self.buf_data.n += self.n_vector_size;
            }
        } else {
            let vs = self.n_vector_size;
            let i_entry = self.buf_rowid.n / self.sz_rowid;
            let i_blk_off = (i_entry / VEC1_PQ_BLOCKSIZE) * vs * VEC1_PQ_BLOCKSIZE;
            let i_blk_entry = i_entry % VEC1_PQ_BLOCKSIZE;
            let mut ii = 0usize;
            let i_off = i_blk_off + i_blk_entry;
            if self.e_blocked == VEC1_BLOCKED_BIN {
                let i_norm = i_blk_off + 4 * i_blk_entry;
                self.buf_data.a[i_norm..i_norm + 4].copy_from_slice(&a_pq[0..4]);
                ii = 4;
                // Keep code bytes immediately after the 16 * 4 norm bytes:
                // i_off + ii * 16 == i_blk_off + 4*16 + (ii-4)*16 + i_blk_entry
            }
            while ii < self.n_vector_size {
                self.buf_data.a[i_off + ii * VEC1_PQ_BLOCKSIZE] = a_pq[ii];
                ii += 1;
            }
        }

        let r_off = self.buf_rowid.n;
        if self.sz_rowid == 8 {
            put_u64(&mut self.buf_rowid.a[r_off..r_off + 8], i_rowid as u64);
        } else {
            put_u32(&mut self.buf_rowid.a[r_off..r_off + 4], i_rowid as u32);
        }
        self.buf_rowid.n += self.sz_rowid;
        Ok(())
    }
}

/// `Vec1Writer` (`vec1.c:5781`).
pub struct Vec1Writer {
    pub a_residual: Vec<f32>,
    pub a_pq: Vec<u8>,
    pub a_bld: Vec<Vec1ListBuilder>,
    _guard: membudget::MemGuard,
}

impl Vec1Writer {
    fn alloc(
        mod_ref: &Vec1Model,
        cfg_n_elem: usize,
        n_meta: usize,
        n_tmp_vec: usize,
        b_rebuild: bool,
    ) -> Result<Self> {
        let n_bld = if mod_ref.hdr.n_bucket > 0 {
            mod_ref.hdr.n_bucket as usize
        } else {
            1
        };
        let n_encoded = mod_ref.encoded_vector_size();
        let n_byte = n_bld * 128 + n_tmp_vec * 4 + n_encoded + 64;
        let guard = charge_bytes(n_byte)?;
        let mut a_bld: Vec<Vec1ListBuilder> = (0..n_bld).map(Vec1ListBuilder::empty).collect();
        if b_rebuild {
            for b in &mut a_bld {
                b.init(mod_ref, cfg_n_elem, n_meta)?;
            }
        }
        Ok(Self {
            a_residual: vec![0.0f32; n_tmp_vec.max(cfg_n_elem)],
            a_pq: vec![0u8; n_encoded],
            a_bld,
            _guard: guard,
        })
    }
}

/// `Vec1Tab` mutable state shared safely between `Vec1Tab` and `Vec1CatModule` (`vec1.c:5827`).
pub struct Vec1TabInner {
    pub z_db: String,
    pub z_name: String,
    pub n_meta: usize,
    pub cfg: Vec1Config,
    pub mod_data: Vec1Model,
    pub writer: Option<Vec1Writer>,
    pub a_tmp_vec: Vec<f32>,
    pub n_tmp_vec: usize,
    pub b_hw_timer: bool,
    pub a_cycle: [u64; VEC1_QINSTR_NCOUNTER],
    pub a_count: [u64; VEC1_QINSTR_NCOUNTER],
    pub tab_list: Arc<Mutex<Vec1TabList>>,
    _guard_tmp: membudget::MemGuard,
}

impl Vec1TabInner {
    fn qinstr_start(&mut self, e: usize) {
        if self.b_hw_timer {
            self.a_cycle[e] = self.a_cycle[e].wrapping_sub(hardware_timer());
        }
    }

    fn qinstr_stop(&mut self, e: usize) {
        self.a_count[e] += 1;
        if self.b_hw_timer {
            self.a_cycle[e] = self.a_cycle[e].wrapping_add(hardware_timer());
        }
    }

    fn unload_model(&mut self) {
        self.mod_data.reset();
        self.cfg.i_model_version = 0;
    }

    fn unload_config(&mut self) {
        self.cfg.n_elem = 0;
    }

    fn load_model(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        self.unload_model();
        let train_tbl = format!("{}_model", self.z_name);
        let mut blob = ctx.blob_open(&train_tbl, "val", 1, false)?;
        let n_byte = ctx.blob_bytes(&blob);
        let res = (|| -> Result<Vec1Model> {
            let (mut data, _g) = alloc_tracked_vec::<u8>(n_byte)?;
            if n_byte > 0 {
                ctx.blob_read(&mut blob, &mut data, 0)?;
            }
            let mut m = Vec1Model::decode(&data)?;
            m.build_transposed_model()?;
            Ok(m)
        })();
        let close_res = ctx.blob_close(blob);
        match res {
            Ok(m) => {
                close_res?;
                self.mod_data = m;
                Ok(())
            }
            Err(e) => {
                let _ = close_res;
                self.unload_model();
                Err(e)
            }
        }
    }

    /// `vec1LoadConfig` (`vec1.c:8686`, trunk `ce23643`).
    pub fn load_config(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        // vec1.c:8709 (trunk ce23643): if there is an active writer, the config and model
        // were already loaded earlier in this transaction and cannot have changed.
        if self.writer.is_some() {
            return Ok(());
        }
        self.cfg.n_blocksize = VEC1_BLOCKSIZE_DEFAULT;
        self.cfg.n_blocksize_min = VEC1_BLOCKSIZE_MIN_DEFAULT;
        self.cfg.n_elem = 0;

        let cfg_tbl = shadow_tbl(&self.z_db, &self.z_name, "config");
        let rows = ctx.query_sql(&format!("SELECT id, val FROM {cfg_tbl}"), &[])?;

        for row in rows {
            let i_field = row.first().map_or(0, value_int);
            let val = row.get(1).unwrap_or(&Value::Null);
            match i_field {
                VEC1_CONFIG_MODEL => {
                    let i_new = value_int64(val);
                    if self.cfg.i_model_version != i_new {
                        if let Err(e) = self.load_model(ctx) {
                            self.cfg.n_elem = 0;
                            return Err(e);
                        }
                        self.cfg.i_model_version = i_new;
                    }
                }
                VEC1_CONFIG_BLOCKSIZE => {
                    let v = value_int(val)
                        .max(VEC1_BLOCKSIZE_MIN as i32)
                        .min(VEC1_BLOCKSIZE_MAX as i32);
                    self.cfg.n_blocksize = v;
                }
                VEC1_CONFIG_BLOCKSIZE_MIN => {
                    let v = value_int(val)
                        .max(VEC1_BLOCKSIZE_MIN as i32)
                        .min(VEC1_BLOCKSIZE_MAX as i32);
                    self.cfg.n_blocksize_min = v;
                }
                VEC1_CONFIG_NELEM => {
                    let n_elem = value_int(val);
                    if n_elem < VEC1_VECSIZE_MIN as i32 || n_elem > VEC1_VECSIZE_MAX as i32 {
                        self.cfg.n_elem = 0;
                        return Err(SqliteError::with_extended(
                            sqliters_types::extended::SQLITE_CORRUPT_VTAB,
                            "invalid vector size in config",
                        ));
                    }
                    self.cfg.n_elem = n_elem as usize;
                }
                VEC1_CONFIG_FMTVERSION => {
                    let i_ver = value_int(val);
                    if i_ver < VEC1_CURRENT_FMTVERSION {
                        self.cfg.n_elem = 0;
                        return Err(SqliteError::new(
                            ErrorCode::Error,
                            "unrecognized index version",
                        ));
                    } else if i_ver > VEC1_CURRENT_FMTVERSION {
                        self.cfg.n_elem = 0;
                        return Err(SqliteError::new(
                            ErrorCode::Error,
                            format!(
                                "unsupported index version - requires vec1 {}.{}",
                                i_ver / 1000,
                                i_ver % 1000
                            ),
                        ));
                    }
                }
                other => {
                    self.cfg.n_elem = 0;
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        format!("unrecognized config entry: {other}"),
                    ));
                }
            }
        }

        let n_req = (self.mod_data.hdr.n_elem as usize)
            .max(self.mod_data.n_code_elem * (self.mod_data.hdr.n_codebook as usize));
        if n_req > 0 && n_req != self.n_tmp_vec {
            let (v, g) = alloc_tracked_vec::<f32>(n_req).inspect_err(|_| {
                self.cfg.n_elem = 0;
                self.n_tmp_vec = 0;
            })?;
            self.a_tmp_vec = v;
            self.n_tmp_vec = n_req;
            self._guard_tmp = g;
        }

        if self.mod_data.hdr.n_elem != 0 && self.cfg.n_elem != self.mod_data.hdr.n_elem as usize {
            let msg = format!(
                "model/data vector size mismatch: {}/{}",
                self.mod_data.hdr.n_elem, self.cfg.n_elem
            );
            self.unload_model();
            self.cfg.n_elem = 0;
            return Err(SqliteError::new(ErrorCode::Error, msg));
        }
        Ok(())
    }

    fn load_config_if_required(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        if self.cfg.n_elem == 0 {
            self.load_config(ctx)?;
        }
        Ok(())
    }

    fn write_config_i64(&self, ctx: &mut dyn VTabHostContext, field: i32, val: i64) -> Result<()> {
        let cfg_tbl = shadow_tbl(&self.z_db, &self.z_name, "config");
        ctx.execute_sql(
            &format!("REPLACE INTO {cfg_tbl}(id, val) VALUES(?, ?)"),
            &[Value::Integer(i64::from(field)), Value::Integer(val)],
        )?;
        Ok(())
    }

    fn fix_vector_size(&mut self, ctx: &mut dyn VTabHostContext, n_vec: usize) -> Result<()> {
        if let Err(msg) = check_vector_size(n_vec) {
            return Err(SqliteError::new(ErrorCode::Error, format!("vec1: {msg}")));
        }
        let n_elem = n_vec / 4;
        self.write_config_i64(ctx, VEC1_CONFIG_NELEM, n_elem as i64)?;
        self.cfg.n_elem = n_elem;
        Ok(())
    }

    fn finish_writer(&mut self, ctx: &mut dyn VTabHostContext, b_discard: bool) -> Result<()> {
        let Some(mut writer) = self.writer.take() else {
            return Ok(());
        };
        let i_last_rowid = ctx.last_insert_rowid();
        let mut res = Ok(());
        if !b_discard {
            for bld in &mut writer.a_bld {
                if let Err(e) = bld.flush(ctx, &self.z_db, &self.z_name, self.n_meta) {
                    res = Err(e);
                    break;
                }
            }
        }
        ctx.set_last_insert_rowid(i_last_rowid);
        res
    }

    fn interpret_nprobe(&self, f_val: f64) -> usize {
        let n_bucket = self.mod_data.hdr.n_bucket as usize;
        let mut n_probe = if f_val >= 1.0 {
            f_val as usize
        } else {
            (f_val * (n_bucket as f64)) as usize
        };
        n_probe = n_probe.min(n_bucket);
        n_probe = n_probe.max(1);
        n_probe
    }

    fn vector_size_error(&self, n_have: usize) -> SqliteError {
        SqliteError::new(
            ErrorCode::Error,
            format!(
                "vec1: unexpected vector blob size {n_have} bytes, expected {}",
                self.cfg.n_elem * 4
            ),
        )
    }

    /// `vec1WriterVector` (`vec1.c:10554`).
    fn writer_vector(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        i_rowid: i64,
        a_vector_bytes: &[u8],
        pi_bucket: &mut i32,
    ) -> Result<()> {
        let mut i_bld = *pi_bucket;
        let mod_ref = &self.mod_data;
        let cfg_n_elem = self.cfg.n_elem;
        let n_meta = self.n_meta;
        let n_blocksize = self.cfg.n_blocksize;
        let n_blocksize_min = self.cfg.n_blocksize_min;
        let z_db = self.z_db.clone();
        let z_name = self.z_name.clone();

        let writer = self.writer.as_mut().expect("writer present");
        if i_bld < 0 {
            let a_vec_f32 = bytes_to_f32_vec(a_vector_bytes);
            i_bld = mod_ref.quantize_vector(&mut writer.a_residual, &a_vec_f32, &mut writer.a_pq) as i32;
        }
        let bld_idx = i_bld as usize;
        let p_bld = &mut writer.a_bld[bld_idx];

        if !p_bld.initialized {
            let load_res: Result<()> = (|| {
                p_bld.init(mod_ref, cfg_n_elem, n_meta)?;
                let idx_tbl = shadow_tbl(&z_db, &z_name, "idx");
                let rows = ctx.query_sql(
                    &format!(
                        "SELECT id, first, last, val FROM {idx_tbl} WHERE bucket=? AND length(val)<? LIMIT 1"
                    ),
                    &[
                        Value::Integer(i64::from(i_bld)),
                        Value::Integer(i64::from(n_blocksize_min)),
                    ],
                )?;
                if let Some(row) = rows.first() {
                    let i_id = row.first().map_or(0, value_int64);
                    let i_first = row.get(1).map_or(0, value_int64);
                    let i_last = row.get(2).map_or(0, value_int64);
                    if let Some(Value::Blob(val_bytes)) = row.get(3) {
                        p_bld.load(
                            ctx,
                            &z_db,
                            &z_name,
                            mod_ref,
                            cfg_n_elem,
                            n_meta,
                            i_id,
                            i_first,
                            i_last,
                            val_bytes,
                        )?;
                    }
                }
                Ok(())
            })();
            if let Err(e) = load_res {
                // vec1.c:10621 (trunk bffc876): return builder to uninitialized state on error
                *p_bld = Vec1ListBuilder::empty(bld_idx);
                return Err(e);
            }
        }

        let store_bytes: &[u8] = if mod_ref.hdr.n_codebook > 0 {
            &writer.a_pq
        } else {
            a_vector_bytes
        };
        p_bld.add(ctx, &z_db, &z_name, n_meta, n_blocksize, i_rowid, store_bytes)?;
        *pi_bucket = i_bld;
        Ok(())
    }

    /// `vec1FlatToNone` (`vec1.c:11382`).
    fn flat_to_none(&self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        let idx_tbl = shadow_tbl(&self.z_db, &self.z_name, "idx");
        let base_tbl = shadow_tbl(&self.z_db, &self.z_name, "base");
        let rows = ctx.query_sql(&format!("SELECT val, bucket, rowid FROM {idx_tbl}"), &[])?;
        let sz_vec = self.cfg.n_elem * 4;
        for row in rows {
            let Some(Value::Blob(a_blob)) = row.first() else {
                return Err(corrupt_vtab());
            };
            let i_idx_rowid = row.get(2).map_or(0, value_int64);
            if check_idx_size(&self.mod_data, self.cfg.n_elem, a_blob) {
                return Err(corrupt_vtab());
            }
            let flags = get_u32(&a_blob[0..4]);
            let sz_rowid = if (flags & VEC1_LIST_64BIT) != 0 { 8 } else { 4 };
            let n_entry = get_u32(&a_blob[4..8]) as usize;
            for ii in 0..n_entry {
                let r_off = VEC1_LIST_SZHDR + ii * sz_rowid;
                let i_rowid = if sz_rowid == 4 {
                    let r = i64::from(get_u32(&a_blob[r_off..r_off + 4]));
                    if r == VEC1_TOMBSTONE_32 {
                        continue;
                    }
                    r
                } else {
                    let r = get_u64(&a_blob[r_off..r_off + 8]) as i64;
                    if r == VEC1_TOMBSTONE_64 {
                        continue;
                    }
                    r
                };
                let v_off = VEC1_LIST_SZHDR + n_entry * sz_rowid + ii * sz_vec;
                let vec_slice = a_blob[v_off..v_off + sz_vec].to_vec();
                ctx.execute_sql(
                    &format!("UPDATE {base_tbl} SET vector = ? WHERE id = ?"),
                    &[Value::Blob(vec_slice), Value::Integer(i_rowid)],
                )?;
            }
            ctx.execute_sql(
                &format!("DELETE FROM {idx_tbl} WHERE id = ?"),
                &[Value::Integer(i_idx_rowid)],
            )?;
        }
        Ok(())
    }

    /// `vec1RebuildIndex` (`vec1.c:11233`).
    fn rebuild_index(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        let idx_tbl = shadow_tbl(&self.z_db, &self.z_name, "idx");
        let meta_tbl = shadow_tbl(&self.z_db, &self.z_name, "meta");
        let base_tbl = shadow_tbl(&self.z_db, &self.z_name, "base");
        ctx.execute_sql(&format!("DELETE FROM {idx_tbl}"), &[])?;
        ctx.execute_sql(&format!("DELETE FROM {meta_tbl}"), &[])?;
        if (self.mod_data.hdr.flags & VEC1_MODEL_INDEX) == 0 {
            return Ok(());
        }

        let b_flat = self.mod_data.is_flat();
        let b_zero_base = b_flat && self.mod_data.hdr.n_bucket == 0;
        let n_elem = self.cfg.n_elem;
        let n_meta = self.n_meta;
        let n_blocksize = self.cfg.n_blocksize;
        let z_db = self.z_db.clone();
        let z_name = self.z_name.clone();

        let mut writer = Vec1Writer::alloc(&self.mod_data, n_elem, n_meta, self.n_tmp_vec, true)?;
        let rows = ctx.query_sql(&format!("SELECT * FROM {base_tbl} ORDER BY 1"), &[])?;

        let mut res: Result<()> = Ok(());

        for row in &rows {
            let id = row.first().map_or(0, value_int64);

            let vec_bytes: &[u8] = match row.get(1) {
                Some(Value::Blob(b)) => b.as_slice(),
                _ => &[],
            };
            if vec_bytes.len() != n_elem * 4 {
                res = Err(SqliteError::new(
                    ErrorCode::Error,
                    format!(
                        "vec1: unexpected vector size in {}_base: {}",
                        sql_esc(&z_name),
                        vec_bytes.len()
                    ),
                ));
                break;
            }

            let vec_f32 = bytes_to_f32_vec(vec_bytes);
            let i_bucket = if b_zero_base {
                0usize
            } else {
                self.mod_data
                    .quantize_vector(&mut writer.a_residual, &vec_f32, &mut writer.a_pq)
            };
            let store_bytes: &[u8] = if self.mod_data.hdr.n_codebook > 0 {
                &writer.a_pq
            } else {
                vec_bytes
            };

            if let Err(e) = writer.a_bld[i_bucket].add(
                ctx,
                &z_db,
                &z_name,
                n_meta,
                n_blocksize,
                id,
                store_bytes,
            ) {
                res = Err(e);
                break;
            }

            // vec1.c:11305 (trunk 9c1e089): update %_base one row at a time for both
            // b_zero_base and bucketed flat indexes so no multi-row statement transaction
            // is opened unless a trigger/FK on %_base forces one.
            if b_flat
                && let Err(e) = ctx.execute_sql(
                    &format!("UPDATE {base_tbl} SET vector = ?, id=id WHERE id = ?"),
                    &[Value::Integer(i_bucket as i64), Value::Integer(id)],
                )
            {
                res = Err(e);
                break;
            }

            for (ii, p_meta) in writer.a_bld[i_bucket].a_meta.iter_mut().enumerate().take(n_meta) {
                let val = row.get(2 + ii).unwrap_or(&Value::Null);
                let i_off = p_meta.buf.n;
                if let Err(e) = append_meta_value(&mut p_meta.buf, val) {
                    res = Err(e);
                    break;
                }
                let tag = p_meta.buf.a[i_off];
                meta_value_update_flags(tag, &mut p_meta.flags);
            }
            if res.is_err() {
                break;
            }
        }

        if res.is_ok() {
            for bld in &mut writer.a_bld {
                if let Err(e) = bld.flush(ctx, &z_db, &z_name, n_meta) {
                    res = Err(e);
                    break;
                }
            }
        }
        res
    }

    /// `vec1SpecialInsert` (`vec1.c:11631`).
    fn special_insert(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        z_cmd: &str,
        p_arg: &Value,
    ) -> Result<()> {
        let i_cmd = if z_cmd.eq_ignore_ascii_case("blocksize") {
            0
        } else if z_cmd.eq_ignore_ascii_case("rebuild") {
            1
        } else if z_cmd.eq_ignore_ascii_case("blocksize-min") {
            2
        } else {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("vec1: unknown command: {z_cmd}"),
            ));
        };

        self.finish_writer(ctx, false)?;

        match i_cmd {
            0 => {
                let val = interpret_integer(p_arg, "blocksize", VEC1_BLOCKSIZE_MIN, VEC1_BLOCKSIZE_MAX)?;
                self.write_config_i64(ctx, VEC1_CONFIG_BLOCKSIZE, val)
            }
            2 => {
                let val = interpret_integer(
                    p_arg,
                    "blocksize-min",
                    VEC1_BLOCKSIZE_MIN,
                    VEC1_BLOCKSIZE_MAX,
                )?;
                self.write_config_i64(ctx, VEC1_CONFIG_BLOCKSIZE_MIN, val)
            }
            _ => {
                if !p_arg.is_null() {
                    let model_bytes: Vec<u8> = match p_arg {
                        Value::Blob(b) => b.clone(),
                        _ => {
                            let z_text = p_arg.to_text_lossy();
                            let mut e_index = 0u8;
                            let mut e_distance = VEC1_DISTANCE_L2;
                            parse_json_config_vtab(ctx, &z_text, |entry| {
                                if entry.key.eq_ignore_ascii_case("distance") {
                                    e_distance = config_distance(&entry.z_val)?;
                                } else if entry.key.eq_ignore_ascii_case("index") {
                                    let opt = config_enum(&entry.z_val, &["none", "flat"], "index")?;
                                    e_index = if opt == 0 {
                                        VEC1_INDEX_NONE
                                    } else {
                                        VEC1_INDEX_FLAT
                                    };
                                } else {
                                    return Err(SqliteError::new(
                                        ErrorCode::Error,
                                        format!("unknown parameter: {}", entry.key),
                                    ));
                                }
                                Ok(())
                            })
                            .map_err(|e| {
                                if e.code == ErrorCode::NoMem || e.message.starts_with("vec1: ") {
                                    e
                                } else {
                                    SqliteError::with_extended(
                                        e.extended_code,
                                        format!("vec1: {}", e.message),
                                    )
                                }
                            })?;
                            if e_index == 0 {
                                return Err(SqliteError::new(
                                    ErrorCode::Error,
                                    "vec1: required parameter missing: index",
                                ));
                            }
                            let mut hdr = vec![0u8; VEC1_HEADER_SIZE];
                            let flags = if e_index == VEC1_INDEX_FLAT {
                                VEC1_MODEL_INDEX
                            } else {
                                0
                            };
                            Vec1ModelHeader::write(&mut hdr, flags, 0, 0, 0, e_distance);
                            hdr
                        }
                    };

                    let decoded = Vec1Model::decode(&model_bytes)?;
                    if decoded.hdr.n_elem > 0 {
                        if self.cfg.n_elem == 0 {
                            self.fix_vector_size(ctx, (decoded.hdr.n_elem as usize) * 4)?;
                        } else if self.cfg.n_elem != decoded.hdr.n_elem as usize {
                            return Err(SqliteError::new(
                                ErrorCode::Error,
                                format!(
                                    "vec1: model/data vector size mismatch: {}/{}",
                                    decoded.hdr.n_elem, self.cfg.n_elem
                                ),
                            ));
                        }
                    }

                    let model_tbl = shadow_tbl(&self.z_db, &self.z_name, "model");
                    ctx.execute_sql(
                        &format!("REPLACE INTO {model_tbl} VALUES(1, ?)"),
                        &[Value::Blob(model_bytes)],
                    )?;
                    let cfg_tbl = shadow_tbl(&self.z_db, &self.z_name, "config");
                    ctx.execute_sql(
                        &format!(
                            "INSERT INTO {cfg_tbl}(id, val) VALUES(?, 1) ON CONFLICT(id) DO UPDATE SET val=val+1"
                        ),
                        &[Value::Integer(i64::from(VEC1_CONFIG_MODEL))],
                    )?;
                }

                if self.mod_data.is_flat() {
                    self.flat_to_none(ctx)?;
                }
                self.load_config(ctx)?;
                self.rebuild_index(ctx)
            }
        }
    }

    /// Locate `i_rowid` in bucket `i_bucket` either in the in-memory writer or on disk
    /// (`vec1FindByRowid`, `vec1.c:9382`).
    fn find_by_rowid(
        &self,
        ctx: &mut dyn VTabHostContext,
        i_bucket: usize,
        b_write: bool,
        i_rowid: i64,
    ) -> Result<Option<RowidLocation>> {
        let n_bld = if self.mod_data.hdr.n_bucket > 0 {
            self.mod_data.hdr.n_bucket as usize
        } else {
            1
        };
        if i_bucket >= n_bld {
            return Err(corrupt_vtab());
        }

        if let Some(ref writer) = self.writer {
            let bld = &writer.a_bld[i_bucket];
            if bld.initialized
                && ((bld.sz_rowid == 4 && i_rowid != VEC1_TOMBSTONE_32)
                    || (bld.sz_rowid == 8 && i_rowid != VEC1_TOMBSTONE_64))
            {
                let n_entry = bld.buf_rowid.n / bld.sz_rowid;
                for ii in 0..n_entry {
                    let off = ii * bld.sz_rowid;
                    let i_read = if bld.sz_rowid == 4 {
                        i64::from(get_u32(&bld.buf_rowid.a[off..off + 4]))
                    } else {
                        get_u64(&bld.buf_rowid.a[off..off + 8]) as i64
                    };
                    if i_read == i_rowid {
                        return Ok(Some(RowidLocation {
                            i_entry: ii,
                            n_entry,
                            n_tombstone: bld.n_tombstone,
                            sz_rowid: bld.sz_rowid,
                            in_writer_bucket: Some(i_bucket),
                            disk_blob: None,
                            i_idx: 0,
                        }));
                    }
                }
            }
        }

        let idx_tbl = shadow_tbl(&self.z_db, &self.z_name, "idx");
        let idx_tbl_plain = format!("{}_idx", self.z_name);
        let rows = ctx.query_sql(
            &format!("SELECT id FROM {idx_tbl} WHERE bucket=? AND ? BETWEEN first AND last"),
            &[Value::Integer(i_bucket as i64), Value::Integer(i_rowid)],
        )?;
        let mut buf = Vec1Buffer::new();

        for row in rows {
            let i_idx = row.first().map_or(0, value_int64);
            let mut blob = ctx.blob_open(&idx_tbl_plain, "val", i_idx, b_write)?;
            let blob_len = ctx.blob_bytes(&blob);
            let mut hdr = [0u8; VEC1_LIST_SZHDR];
            let read_res = if blob_len < VEC1_LIST_SZHDR {
                Err(corrupt_vtab())
            } else {
                ctx.blob_read(&mut blob, &mut hdr, 0).and_then(|()| {
                    if check_idx_header_size(&self.mod_data, self.cfg.n_elem, &hdr, blob_len) {
                        Err(corrupt_vtab())
                    } else {
                        Ok(())
                    }
                })
            };
            if let Err(e) = read_res {
                let _ = ctx.blob_close(blob);
                return Err(e);
            }
            let flags = get_u32(&hdr[0..4]);
            let n_entry = get_u32(&hdr[4..8]) as usize;
            let n_tombstone = get_u32(&hdr[8..12]) as usize;
            let sz_rowid = if (flags & VEC1_LIST_64BIT) != 0 { 8 } else { 4 };

            if (sz_rowid == 4 && i_rowid != VEC1_TOMBSTONE_32)
                || (sz_rowid == 8 && i_rowid != VEC1_TOMBSTONE_64)
            {
                let rowid_bytes = n_entry * sz_rowid;
                buf.n = 0;
                if let Err(e) = buf.grow(rowid_bytes) {
                    let _ = ctx.blob_close(blob);
                    return Err(e);
                }
                if rowid_bytes > 0
                    && let Err(e) =
                        ctx.blob_read(&mut blob, &mut buf.a[..rowid_bytes], VEC1_LIST_SZHDR)
                {
                    let _ = ctx.blob_close(blob);
                    return Err(e);
                }
                for ii in 0..n_entry {
                    let off = ii * sz_rowid;
                    let i_read = if sz_rowid == 4 {
                        i64::from(get_u32(&buf.a[off..off + 4]))
                    } else {
                        get_u64(&buf.a[off..off + 8]) as i64
                    };
                    if i_read == i_rowid {
                        return Ok(Some(RowidLocation {
                            i_entry: ii,
                            n_entry,
                            n_tombstone,
                            sz_rowid,
                            in_writer_bucket: None,
                            disk_blob: Some(blob),
                            i_idx,
                        }));
                    }
                }
            }
            let _ = ctx.blob_close(blob);
        }

        Ok(None)
    }

    /// `vec1DeleteFindRowid` (`vec1.c:11790`).
    fn delete_find_rowid(
        &self,
        ctx: &mut dyn VTabHostContext,
        a_vec: &[f32],
        i_rowid: i64,
    ) -> Result<Option<(usize, RowidLocation)>> {
        let n_elem = self.mod_data.hdr.n_elem as usize;
        let n_bucket = self.mod_data.hdr.n_bucket as usize;
        let mut f_best = 0.0f64;
        let i_best = if n_bucket > 0 {
            best_match_simple(&self.mod_data.a_centroid, n_bucket, a_vec, n_elem, Some(&mut f_best))
        } else {
            0
        };
        if let Some(loc) = self.find_by_rowid(ctx, i_best, true, i_rowid)? {
            return Ok(Some((i_best, loc)));
        }
        for i_pass in 0..2 {
            for ii in 0..n_bucket {
                if ii != i_best {
                    let cent = &self.mod_data.a_centroid[ii * n_elem..(ii + 1) * n_elem];
                    let f_dist = l2_dist(&a_vec[..n_elem], cent);
                    if bucket_is_near_tie(f_best, f_dist) == (i_pass == 0)
                        && let Some(loc) = self.find_by_rowid(ctx, ii, true, i_rowid)?
                    {
                        return Ok(Some((ii, loc)));
                    }
                }
            }
        }
        Ok(None)
    }

    /// `vec1DeleteByRowid` (`vec1.c:11841`).
    fn delete_by_rowid(&mut self, ctx: &mut dyn VTabHostContext, i_rowid: i64) -> Result<()> {
        let base_tbl = shadow_tbl(&self.z_db, &self.z_name, "base");
        let rows = ctx.query_sql(
            &format!("DELETE FROM {base_tbl} WHERE id=? RETURNING vector"),
            &[Value::Integer(i_rowid)],
        )?;
        let Some(row) = rows.first() else {
            return Ok(());
        };
        if (self.mod_data.hdr.flags & VEC1_MODEL_INDEX) == 0 {
            return Ok(());
        }

        let found: Option<(usize, RowidLocation)> = if self.mod_data.hdr.n_codebook == 0 {
            let i_bucket = row.first().map_or(0, value_int);
            if i_bucket < 0 {
                return Err(corrupt_vtab());
            }
            self.find_by_rowid(ctx, i_bucket as usize, true, i_rowid)?
                .map(|loc| (i_bucket as usize, loc))
        } else {
            let vec_bytes: &[u8] = match row.first() {
                Some(Value::Blob(b)) => b.as_slice(),
                _ => &[],
            };
            if vec_bytes.len() != self.cfg.n_elem * 4 {
                return Err(corrupt_vtab());
            }
            let a_in = bytes_to_f32_vec(vec_bytes);
            let used_tmp = self
                .mod_data
                .transform_input_vector(&mut self.a_tmp_vec, &a_in);
            let a_trans = if used_tmp {
                self.a_tmp_vec.clone()
            } else {
                a_in
            };
            self.delete_find_rowid(ctx, &a_trans, i_rowid)?
        };

        let Some((i_bucket, mut loc)) = found else {
            return Err(corrupt_vtab());
        };

        let res = (|| -> Result<()> {
            if (loc.n_tombstone + 1) > tombstone_threshold(loc.n_entry) {
                if let Some(b_idx) = loc.in_writer_bucket {
                    let n_meta = self.n_meta;
                    let bld = &mut self.writer.as_mut().expect("writer").a_bld[b_idx];
                    bld.compress(n_meta, i_rowid)?;
                } else if let Some(ref mut blob) = loc.disk_blob {
                    let n_val = ctx.blob_bytes(blob);
                    let (mut a_val, _g) = alloc_tracked_vec::<u8>(n_val)?;
                    if n_val > 0 {
                        ctx.blob_read(blob, &mut a_val, 0)?;
                    }
                    let mut list = Vec1ListBuilder::empty(i_bucket);
                    list.init(&self.mod_data, self.cfg.n_elem, self.n_meta)?;
                    list.load(
                        ctx,
                        &self.z_db,
                        &self.z_name,
                        &self.mod_data,
                        self.cfg.n_elem,
                        self.n_meta,
                        loc.i_idx,
                        0,
                        0,
                        &a_val,
                    )?;
                    list.compress(self.n_meta, i_rowid)?;
                    // Close blob handle before DELETE/INSERT on the same row!
                    if let Some(b) = loc.disk_blob.take() {
                        ctx.blob_close(b)?;
                    }
                    list.flush(ctx, &self.z_db, &self.z_name, self.n_meta)?;
                }
            } else {
                const TOMB4: [u8; 4] = [0xFF, 0xFF, 0xFF, 0xFF];
                const TOMB8: [u8; 8] = [0; 8];
                let tomb: &[u8] = if loc.sz_rowid == 4 { &TOMB4 } else { &TOMB8 };
                if let Some(b_idx) = loc.in_writer_bucket {
                    let bld = &mut self.writer.as_mut().expect("writer").a_bld[b_idx];
                    let off = loc.i_entry * loc.sz_rowid;
                    bld.buf_rowid.a[off..off + loc.sz_rowid].copy_from_slice(tomb);
                    bld.n_tombstone += 1;
                } else if let Some(ref mut blob) = loc.disk_blob {
                    let off = VEC1_LIST_SZHDR + loc.i_entry * loc.sz_rowid;
                    ctx.blob_write(blob, tomb, off)?;
                    let mut ts = [0u8; 4];
                    put_u32(&mut ts, (loc.n_tombstone + 1) as u32);
                    ctx.blob_write(blob, &ts, 8)?;
                }
            }
            Ok(())
        })();

        if let Some(b) = loc.disk_blob.take() {
            let close_res = ctx.blob_close(b);
            res?;
            close_res?;
        } else {
            res?;
        }
        Ok(())
    }
}

struct RowidLocation {
    i_entry: usize,
    n_entry: usize,
    n_tombstone: usize,
    sz_rowid: usize,
    in_writer_bucket: Option<usize>,
    disk_blob: Option<sqliters_types::ModuleBlob>,
    i_idx: i64,
}

fn interpret_integer(val: &Value, name: &str, i_min: i64, i_max: i64) -> Result<i64> {
    let (e_type, i_val, _) = value_numeric_type(val);
    if e_type == SQLITE_INTEGER && i_val >= i_min && i_val <= i_max {
        return Ok(i_val);
    }
    Err(SqliteError::new(
        ErrorCode::Error,
        format!("'{name}' requires an integer value between {i_min} and {i_max}"),
    ))
}

fn check_idx_header_size(
    mod_ref: &Vec1Model,
    cfg_n_elem: usize,
    hdr: &[u8; VEC1_LIST_SZHDR],
    n_blob: usize,
) -> bool {
    let flags = get_u32(&hdr[0..4]);
    let n_entry = get_u32(&hdr[4..8]) as usize;
    let sz_rowid: usize = if (flags & VEC1_LIST_64BIT) != 0 { 8 } else { 4 };
    let expected = if mod_ref.hdr.n_codebook > 0 {
        let n_blk = n_entry.div_ceil(VEC1_PQ_BLOCKSIZE);
        let sz_blk = VEC1_PQ_BLOCKSIZE * mod_ref.encoded_vector_size();
        VEC1_LIST_SZHDR
            .checked_add(n_entry.saturating_mul(sz_rowid))
            .and_then(|x| x.checked_add(n_blk.saturating_mul(sz_blk)))
    } else {
        let sz_vec = cfg_n_elem * 4;
        VEC1_LIST_SZHDR
            .checked_add(n_entry.saturating_mul(sz_rowid))
            .and_then(|x| x.checked_add(n_entry.saturating_mul(sz_vec)))
    };
    expected != Some(n_blob)
}

fn check_idx_size(mod_ref: &Vec1Model, cfg_n_elem: usize, a_blob: &[u8]) -> bool {
    if a_blob.len() < VEC1_LIST_SZHDR {
        return true;
    }
    let mut hdr = [0u8; VEC1_LIST_SZHDR];
    hdr.copy_from_slice(&a_blob[..VEC1_LIST_SZHDR]);
    check_idx_header_size(mod_ref, cfg_n_elem, &hdr, a_blob.len())
}

fn read_meta_into(
    ctx: &mut dyn VTabHostContext,
    z_db: &str,
    z_name: &str,
    n_expect: u32,
    p_buf: &mut Vec1Buffer,
    i_id: i64,
    i_meta: usize,
) -> Result<()> {
    let meta_tbl = shadow_tbl(z_db, z_name, "meta");
    let i_meta_id = (i_id << VEC1_META_COLUMN_BITS) + (i_meta as i64);
    p_buf.n = 0;
    let rows = ctx.query_sql(
        &format!("SELECT val FROM {meta_tbl} WHERE id=?"),
        &[Value::Integer(i_meta_id)],
    )?;
    if let Some(Some(Value::Blob(bytes))) = rows.first().map(|r| r.first()) {
        p_buf.grow(bytes.len() + VEC1_META_PADDING)?;
        if !bytes.is_empty() {
            p_buf.a[..bytes.len()].copy_from_slice(bytes);
        }
        p_buf.a[bytes.len()..bytes.len() + VEC1_META_PADDING].fill(0);
        p_buf.n = bytes.len();
    }
    validate_meta_blob(p_buf.as_slice(), n_expect)?;
    Ok(())
}

// ============================================================================
// `Vec1Module` & `Vec1Tab` (`VirtualTableModule` / `VirtualTable`)
// ============================================================================

pub struct Vec1Module {
    list: Arc<Mutex<Vec1TabList>>,
}

impl Vec1Module {
    pub fn new(list: Arc<Mutex<Vec1TabList>>) -> Self {
        Self { list }
    }

    fn create_or_connect(
        &self,
        b_create: bool,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        ctx.set_vtab_config(VTabConfigOption::ConstraintSupport)?;
        ctx.set_vtab_config(VTabConfigOption::Innocuous)?;

        let _g = charge_bytes(std::mem::size_of::<Vec1TabInner>())?;
        let z_db = ctx.db_name().to_owned();
        let z_name = ctx.table_name().to_owned();
        let n_meta = args.len().saturating_sub(1);
        if n_meta > VEC1_MAX_META_COLUMNS {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("too many meta-data columns (max is {VEC1_MAX_META_COLUMNS})"),
            ));
        }

        declare_vec1_vtab(ctx, args)?;

        if b_create {
            create_shadow_schema(ctx, &z_db, &z_name, n_meta)?;
            let cfg_tbl = shadow_tbl(&z_db, &z_name, "config");
            ctx.execute_sql(
                &format!("REPLACE INTO {cfg_tbl}(id, val) VALUES(?, ?)"),
                &[
                    Value::Integer(i64::from(VEC1_CONFIG_FMTVERSION)),
                    Value::Integer(i64::from(VEC1_CURRENT_FMTVERSION)),
                ],
            )?;
        }

        let b_hw_timer = self
            .list
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .b_hw_timer;

        let inner = Arc::new(Mutex::new(Vec1TabInner {
            z_db,
            z_name,
            n_meta,
            cfg: Vec1Config::default(),
            mod_data: Vec1Model::default(),
            writer: None,
            a_tmp_vec: Vec::new(),
            n_tmp_vec: 0,
            b_hw_timer,
            a_cycle: [0; VEC1_QINSTR_NCOUNTER],
            a_count: [0; VEC1_QINSTR_NCOUNTER],
            tab_list: Arc::clone(&self.list),
            _guard_tmp: membudget::MemGuard::none(),
        }));

        let list_id = self
            .list
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .add_table(Arc::clone(&inner));

        let z_name_tab = inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .z_name
            .clone();
        Ok(Box::new(Vec1Tab {
            inner,
            z_name: z_name_tab,
            list_id,
            list: Arc::clone(&self.list),
        }))
    }
}

impl VirtualTableModule for Vec1Module {
    fn name(&self) -> &str {
        "vec1"
    }

    fn risk_flags(&self) -> VTabRiskFlags {
        VTabRiskFlags::Innocuous
    }

    /// `vec1ShadowNameMethod` (`vec1.c:12772`, trunk `4285117`).
    fn shadow_table_suffixes(&self) -> &'static [&'static str] {
        &["base", "config", "idx", "meta", "model"]
    }

    fn create(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        self.create_or_connect(true, ctx, args)
    }

    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        self.create_or_connect(false, ctx, args)
    }
}

pub struct Vec1Tab {
    inner: Arc<Mutex<Vec1TabInner>>,
    z_name: String,
    list_id: u64,
    list: Arc<Mutex<Vec1TabList>>,
}

/// `vec1CheckRecursion` error (`vec1.c:6690`, trunk `8b7c885` + `9c1e089`).
fn vec1_recursion_error(z_name: &str) -> SqliteError {
    SqliteError::with_extended(
        sqliters_types::extended::SQLITE_CORRUPT_VTAB,
        format!("vec1: unsupported trigger, view or foreign key on shadow table of \"{z_name}\""),
    )
}

impl Drop for Vec1Tab {
    fn drop(&mut self) {
        self.list
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_table(self.list_id);
    }
}

/// Stateless `vec1BestIndexMethod` (`vec1.c:9755`).
fn vec1_best_index_calls(
    info: &mut VTabIndexInfo,
    calls: &mut dyn VTabIndexInfoCalls,
) -> Result<()> {
    const OP_MAP: &[(VTabConstraintOp, u8)] = &[
        (VTabConstraintOp::Eq, VEC1_OP_EQ),
        (VTabConstraintOp::Lt, VEC1_OP_LT),
        (VTabConstraintOp::Gt, VEC1_OP_GT),
        (VTabConstraintOp::Le, VEC1_OP_LE),
        (VTabConstraintOp::Ge, VEC1_OP_GE),
        (VTabConstraintOp::Is, VEC1_OP_IS),
        (VTabConstraintOp::IsNull, VEC1_OP_ISNULL),
        (VTabConstraintOp::IsNotNull, VEC1_OP_NOTNULL),
    ];
    let b_distance =
        (info.col_used & ((1u64 << VEC1_COLUMN_DISTANCE) | (1u64 << VEC1_COLUMN_VECTOR))) != 0;

    let mut i_cmd: Option<usize> = None;
    let mut i_arg: Option<usize> = None;
    let mut i_rowid: Option<usize> = None;

    for (ii, c) in info.constraints.iter().enumerate() {
        if c.op == VTabConstraintOp::Eq {
            if c.usable {
                if c.i_column == VEC1_COLUMN_CMD {
                    i_cmd = Some(ii);
                } else if c.i_column == VEC1_COLUMN_ARG {
                    i_arg = Some(ii);
                } else if c.i_column < 0 {
                    i_rowid = Some(ii);
                }
            } else if c.i_column == VEC1_COLUMN_CMD || c.i_column == VEC1_COLUMN_ARG {
                return Err(SqliteError::new(
                    ErrorCode::Constraint,
                    "constraint failed",
                ));
            }
        }
    }

    if let Some(cmd_idx) = i_cmd {
        let _g = charge_bytes(info.constraints.len() * 8 + 1)?;
        let mut idx_str = String::new();
        let mut argv_index = 0usize;
        let mut i_limit: Option<usize> = None;

        info.idx_num = 5;
        info.need_to_free_idx_str = true;
        argv_index += 1;
        info.constraint_usage[cmd_idx].argv_index = argv_index;
        info.constraint_usage[cmd_idx].omit = true;

        if let Some(arg_idx) = i_arg {
            argv_index += 1;
            info.constraint_usage[arg_idx].argv_index = argv_index;
            info.constraint_usage[arg_idx].omit = true;
            idx_str.push(VEC1_OP_PARAMS as char);
        }

        for (ii, c) in info.constraints.iter().enumerate() {
            if !c.usable {
                continue;
            }
            if c.i_column > VEC1_COLUMN_VECTOR {
                if !calls.collation(ii).eq_ignore_ascii_case("binary") {
                    continue;
                }
                if let Some(&(op_kind, op_ch)) = OP_MAP.iter().find(|&&(o, _)| o == c.op) {
                    let i_meta = (c.i_column - 1 - VEC1_COLUMN_VECTOR) as usize;
                    if op_kind == VTabConstraintOp::Eq && calls.vtab_in(ii, -1) {
                        idx_str.push(VEC1_OP_IN as char);
                        calls.vtab_in(ii, 1);
                    } else {
                        idx_str.push(op_ch as char);
                    }
                    idx_str.push(HEX_DIGITS[(i_meta >> 4) & 0xF] as char);
                    idx_str.push(HEX_DIGITS[i_meta & 0xF] as char);
                    argv_index += 1;
                    info.constraint_usage[ii].argv_index = argv_index;
                    info.constraint_usage[ii].omit = true;
                }
            }
            if c.op == VTabConstraintOp::Limit {
                i_limit = Some(ii);
            }
        }

        if let Some(lim_idx) = i_limit
            && info.order_by.is_empty()
            && argv_index == info.constraints.len() - 1
        {
            idx_str.push(VEC1_OP_LIMIT as char);
            argv_index += 1;
            info.constraint_usage[lim_idx].argv_index = argv_index;
            info.constraint_usage[lim_idx].omit = true;
        }
        info.idx_str = Some(idx_str);
    } else if let Some(rid_idx) = i_rowid {
        info.idx_num = if b_distance { 3 } else { 2 };
        info.constraint_usage[rid_idx].argv_index = 1;
        info.constraint_usage[rid_idx].omit = true;
        info.idx_flags |= SQLITE_INDEX_SCAN_UNIQUE;
        info.estimated_cost = 10.0;
        info.estimated_rows = 1;
    } else if b_distance {
        info.idx_num = 1;
    } else {
        info.idx_num = 0;
    }

    Ok(())
}

impl VirtualTable for Vec1Tab {
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        struct DefaultCalls;
        impl VTabIndexInfoCalls for DefaultCalls {
            fn vtab_in(&mut self, _i_cons: usize, _b_handle: i32) -> bool {
                false
            }
            fn rhs_value(&mut self, _i_cons: usize) -> Option<Value> {
                None
            }
            fn distinct(&self) -> i32 {
                0
            }
            fn collation(&mut self, _i_cons: usize) -> String {
                "BINARY".to_owned()
            }
        }
        self.best_index_calls(info, &mut DefaultCalls)
    }

    /// `vec1BestIndexMethod` (`vec1.c:9755`).
    fn best_index_calls(
        &self,
        info: &mut VTabIndexInfo,
        calls: &mut dyn VTabIndexInfoCalls,
    ) -> Result<()> {
        vec1_best_index_calls(info, calls)
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        let _g = charge_bytes(std::mem::size_of::<Vec1Csr>())?;
        Ok(Box::new(Vec1Csr::new(Arc::clone(&self.inner), self.z_name.clone())))
    }

    /// `vec1UpdateMethod` (`vec1.c:11962`).
    fn update(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        op: VTabUpdateOperation,
    ) -> Result<Option<i64>> {
        let Ok(mut inner) = self.inner.try_lock() else {
            return Err(vec1_recursion_error(&self.z_name));
        };
        let i_last_rowid = ctx.last_insert_rowid();

        inner.load_config_if_required(ctx)?;

        let res: Result<Option<i64>> = (|| {
            match op {
                VTabUpdateOperation::Delete { old_rowid } => {
                    inner.delete_by_rowid(ctx, value_int64(&old_rowid))?;
                    Ok(None)
                }
                VTabUpdateOperation::Insert { new_rowid, values } => {
                    let cmd_val = values.get(VEC1_COLUMN_CMD as usize).unwrap_or(&Value::Null);
                    if !cmd_val.is_null() {
                        let z_cmd = cmd_val.to_text_lossy();
                        let arg_val = values.get(VEC1_COLUMN_ARG as usize).unwrap_or(&Value::Null);
                        let p_val = if arg_val.is_null() {
                            values.get(VEC1_COLUMN_VECTOR as usize).unwrap_or(&Value::Null)
                        } else {
                            arg_val
                        };
                        inner.special_insert(ctx, &z_cmd, p_val)?;
                        return Ok(Some(i_last_rowid));
                    }

                    let vec_val = values.get(VEC1_COLUMN_VECTOR as usize).unwrap_or(&Value::Null);
                    let vec_bytes = validate_insert_vector(&mut inner, ctx, vec_val)?;
                    let new_id_val = new_rowid.unwrap_or(Value::Null);
                    let meta_vals = if values.len() > 4 { &values[4..] } else { &[] };
                    let out_rowid = insert_row_into_table(&mut inner, ctx, &new_id_val, vec_bytes, meta_vals)?;
                    Ok(Some(out_rowid))
                }
                VTabUpdateOperation::Update {
                    old_rowid,
                    new_rowid,
                    values,
                } => {
                    let cmd_val = values.get(VEC1_COLUMN_CMD as usize).unwrap_or(&Value::Null);
                    if !cmd_val.is_null() {
                        let z_cmd = cmd_val.to_text_lossy();
                        let arg_val = values.get(VEC1_COLUMN_ARG as usize).unwrap_or(&Value::Null);
                        let p_val = if arg_val.is_null() {
                            values.get(VEC1_COLUMN_VECTOR as usize).unwrap_or(&Value::Null)
                        } else {
                            arg_val
                        };
                        inner.special_insert(ctx, &z_cmd, p_val)?;
                        return Ok(Some(i_last_rowid));
                    }

                    let vec_val = values.get(VEC1_COLUMN_VECTOR as usize).unwrap_or(&Value::Null);
                    let vec_bytes = validate_insert_vector(&mut inner, ctx, vec_val)?;

                    let old_id = value_int64(&old_rowid);
                    let new_id_int = value_int64(&new_rowid);
                    let same_rowid = matches!(old_rowid, Value::Integer(_)) && old_id == new_id_int;
                    if same_rowid {
                        inner.delete_by_rowid(ctx, old_id)?;
                    }
                    let meta_vals = if values.len() > 4 { &values[4..] } else { &[] };
                    let out_rowid = insert_row_into_table(&mut inner, ctx, &new_rowid, vec_bytes, meta_vals)?;
                    if !same_rowid && matches!(old_rowid, Value::Integer(_)) {
                        inner.delete_by_rowid(ctx, old_id)?;
                    }
                    Ok(Some(out_rowid))
                }
            }
        })();

        ctx.set_last_insert_rowid(i_last_rowid);
        res
    }

    fn begin(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.load_config(ctx)
    }

    fn sync(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.load_config_if_required(ctx)?;
        inner.finish_writer(ctx, false)
    }

    fn rollback(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.unload_model();
        inner.finish_writer(ctx, true)
    }

    fn savepoint(&mut self, ctx: &mut dyn VTabHostContext, _idx: usize) -> Result<()> {
        let Ok(mut inner) = self.inner.try_lock() else {
            return Err(vec1_recursion_error(&self.z_name));
        };
        inner.load_config_if_required(ctx)?;
        inner.finish_writer(ctx, false)
    }

    fn release(&mut self, ctx: &mut dyn VTabHostContext, _idx: usize) -> Result<()> {
        let Ok(mut inner) = self.inner.try_lock() else {
            return Err(vec1_recursion_error(&self.z_name));
        };
        inner.load_config_if_required(ctx)?;
        inner.finish_writer(ctx, false)
    }

    fn rollback_to(&mut self, ctx: &mut dyn VTabHostContext, _idx: usize) -> Result<()> {
        let Ok(mut inner) = self.inner.try_lock() else {
            return Err(vec1_recursion_error(&self.z_name));
        };
        let _ = inner.finish_writer(ctx, true);
        inner.unload_config();
        inner.unload_model();
        Ok(())
    }

    fn has_rename(&self) -> bool {
        true
    }

    fn reentrant_error(&self) -> Option<SqliteError> {
        Some(vec1_recursion_error(&self.z_name))
    }

    fn reentrant_best_index_fn(
        &self,
    ) -> Option<fn(&mut VTabIndexInfo, &mut dyn VTabIndexInfoCalls) -> Result<()>> {
        Some(vec1_best_index_calls)
    }

    /// `vec1RenameMethod` (`vec1.c:12113`).
    fn rename(&mut self, ctx: &mut dyn VTabHostContext, new_name: &str) -> Result<()> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let z_db = inner.z_db.clone();
        let z_old = inner.z_name.clone();
        drop(inner);

        let prev_def = ctx.set_defensive(false);
        let prev_ws = ctx.set_writable_schema(true);

        let db_q = sql_q(&z_db);
        let old_e = sql_esc(&z_old);
        let new_e = sql_esc(new_name);
        let res = (|| -> Result<()> {
            for suffix in ["config", "base", "idx", "model", "meta"] {
                ctx.execute_sql(
                    &format!("ALTER TABLE {db_q}.'{old_e}_{suffix}' RENAME TO '{new_e}_{suffix}'"),
                    &[],
                )?;
            }
            ctx.execute_sql(
                &format!(
                    "UPDATE {db_q}.sqlite_schema SET name = '{new_e}_idx_idx', \
                     sql = 'CREATE INDEX ' || quote('{new_e}_idx_idx') || ' ON ' || quote('{new_e}_idx') || '(bucket, first, last)' \
                     WHERE type='index' AND name='{old_e}_idx_idx'"
                ),
                &[],
            )?;
            Ok(())
        })();

        ctx.set_defensive(prev_def);
        ctx.set_writable_schema(prev_ws);
        if res.is_ok() {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.z_name = new_name.to_owned();
            self.z_name = new_name.to_owned();
        }
        res
    }

    fn destroy(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        let (z_db, z_name) = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (inner.z_db.clone(), inner.z_name.clone())
        };
        drop_shadow_schema(ctx, &z_db, &z_name)?;
        self.list
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_table(self.list_id);
        Ok(())
    }

    fn disconnect(&mut self) -> Result<()> {
        self.list
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_table(self.list_id);
        Ok(())
    }

    /// `vec1IntegrityMethod` (`vec1.c:12475`, trunk `9c1e089`).
    fn integrity(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        _schema: &str,
        z_tab_name: &str,
        _is_quick: bool,
    ) -> Result<Option<String>> {
        let Ok(mut inner) = self.inner.try_lock() else {
            return Err(vec1_recursion_error(&self.z_name));
        };
        inner.load_config(ctx)?;
        if (inner.mod_data.hdr.flags & VEC1_MODEL_INDEX) == 0 {
            return Ok(None);
        }

        let b_flat = inner.mod_data.is_flat();
        let n_codebook = inner.mod_data.hdr.n_codebook as usize;
        let n_elem = inner.cfg.n_elem;
        let n_meta = inner.n_meta;
        let z_db = inner.z_db.clone();
        let z_name = inner.z_name.clone();

        let (mut a_residual, _g_res) = if n_codebook > 0 && inner.mod_data.hdr.n_bucket > 0 {
            alloc_tracked_vec::<f32>(inner.n_tmp_vec.max(n_elem))?
        } else {
            (Vec::new(), membudget::MemGuard::none())
        };
        let _g_pq = if n_codebook > 0 {
            charge_bytes((n_codebook + 4) * 2)?
        } else {
            membudget::MemGuard::none()
        };

        let mut a_buf_meta: Vec<Vec1Buffer> = (0..n_meta).map(|_| Vec1Buffer::new()).collect();
        let mut ai_off_meta = vec![VEC1_META_SZHDR; n_meta];
        if n_meta > 0 {
            let _g = charge_bytes(n_meta * 64)?;
        }

        let idx_tbl = shadow_tbl(&z_db, &z_name, "idx");
        let base_tbl = shadow_tbl(&z_db, &z_name, "base");
        let all_base_rows = ctx.query_sql(&format!("SELECT * FROM {base_tbl}"), &[])?;
        let n_got = all_base_rows.len() as i64;
        let mut base_map: std::collections::HashMap<i64, Vec<Value>> =
            std::collections::HashMap::with_capacity(all_base_rows.len());
        for brow in all_base_rows {
            if let Some(id_val) = brow.first() {
                base_map.insert(value_int64(id_val), brow);
            }
        }
        let idx_rows = ctx.query_sql(&format!("SELECT val, bucket, rowid FROM {idx_tbl}"), &[])?;
        let mut n_total_entry: i64 = 0;
        let mut base_f32: Vec<f32> = vec![0.0f32; n_elem];

        for row in idx_rows {
            let a_blob: &[u8] = match row.first() {
                Some(Value::Blob(b)) => b.as_slice(),
                _ => &[],
            };
            let i_bucket = row.get(1).map_or(0, value_int);
            let i_id = row.get(2).map_or(0, value_int64);

            if check_idx_size(&inner.mod_data, n_elem, a_blob) {
                return Ok(Some(format!("{z_tab_name}: %_idx entry id={i_id} is corrupt")));
            }
            let flags = get_u32(&a_blob[0..4]);
            let n_entry = get_u32(&a_blob[4..8]) as usize;
            let n_tombstone = get_u32(&a_blob[8..12]) as usize;
            let sz_rowid = if (flags & VEC1_LIST_64BIT) != 0 { 8 } else { 4 };

            for i_meta in 0..n_meta {
                let meta_res = read_meta_into(
                    ctx,
                    &z_db,
                    &z_name,
                    n_entry as u32,
                    &mut a_buf_meta[i_meta],
                    i_id,
                    i_meta,
                )
                .and_then(|()| integrity_check_meta_array(a_buf_meta[i_meta].as_slice()));
                if let Err(e) = meta_res {
                    if e.code == ErrorCode::Corrupt {
                        return Ok(Some(format!(
                            "{z_tab_name}: error reading meta-list id={i_id},meta={i_meta}"
                        )));
                    }
                    return Err(e);
                }
                ai_off_meta[i_meta] = VEC1_META_SZHDR;
            }

            let mut n_non_tombstone = 0usize;
            for ii in 0..n_entry {
                let r_off = VEC1_LIST_SZHDR + sz_rowid * ii;
                let (i_rowid, b_tomb) = if sz_rowid == 4 {
                    let r = i64::from(get_u32(&a_blob[r_off..r_off + 4]));
                    (r, r == VEC1_TOMBSTONE_32)
                } else {
                    let r = get_u64(&a_blob[r_off..r_off + 8]) as i64;
                    (r, r == VEC1_TOMBSTONE_64)
                };

                if b_tomb {
                    for i_meta in 0..n_meta {
                        let _ = integrity_meta_value(
                            a_buf_meta[i_meta].as_slice(),
                            &mut ai_off_meta[i_meta],
                            None,
                        );
                    }
                    continue;
                }
                n_non_tombstone += 1;

                let Some(base_row) = base_map.get(&i_rowid) else {
                    return Ok(Some(format!(
                        "{z_tab_name}: %_idx row {i_rowid} missing from %_base"
                    )));
                };

                for i_meta in 0..n_meta {
                    let expected = base_row.get(2 + i_meta).unwrap_or(&Value::Null);
                    if integrity_meta_value(
                        a_buf_meta[i_meta].as_slice(),
                        &mut ai_off_meta[i_meta],
                        Some(expected),
                    )
                    .is_err()
                    {
                        return Ok(Some(format!(
                            "{z_tab_name}: meta-value value mismatch for row {i_rowid}"
                        )));
                    }
                }

                if b_flat {
                    let i_base_bucket = base_row.get(1).map_or(0, value_int);
                    if i_base_bucket != i_bucket {
                        return Ok(Some(format!(
                            "{z_tab_name}: bucket value in %_base row {i_rowid} is incorrect"
                        )));
                    }
                } else {
                    let a_base_vec: &[u8] = match base_row.get(1) {
                        Some(Value::Blob(b)) => b.as_slice(),
                        _ => &[],
                    };
                    if a_base_vec.len() != n_elem * 4 {
                        return Ok(Some(format!(
                            "{z_tab_name}: vector in %_base row {i_rowid} is wrong size"
                        )));
                    }
                    for (dst, chunk) in base_f32.iter_mut().zip(a_base_vec.as_chunks::<4>().0) {
                        *dst = f32::from_ne_bytes(*chunk);
                    }
                    let inner_ref = &mut *inner;
                    let used_tmp = inner_ref
                        .mod_data
                        .transform_input_vector(&mut inner_ref.a_tmp_vec, &base_f32);
                    let a_transform: &[f32] = if used_tmp {
                        &inner_ref.a_tmp_vec
                    } else {
                        &base_f32
                    };

                    if integrity_check_bucket(&inner_ref.mod_data, a_transform, i_bucket) {
                        return Ok(Some(format!(
                            "{z_tab_name}: vector from row {i_rowid} is in wrong bucket"
                        )));
                    }

                    let a_enc: &[f32] = if (inner_ref.mod_data.hdr.flags & VEC1_MODEL_RESIDUAL) != 0 {
                        let b = i_bucket as usize;
                        let cent = &inner_ref.mod_data.a_centroid[b * n_elem..(b + 1) * n_elem];
                        sub(&mut a_residual, a_transform, cent, n_elem);
                        for v in a_residual.iter_mut().skip(n_elem) {
                            *v = 0.0;
                        }
                        &a_residual
                    } else {
                        a_transform
                    };

                    if integrity_check_encoded(&inner_ref.mod_data, a_enc, ii, a_blob)? {
                        let z_type = if (inner_ref.mod_data.hdr.flags & VEC1_MODEL_BITQUANT) != 0 {
                            "BQ"
                        } else {
                            "PQ"
                        };
                        return Ok(Some(format!(
                            "{z_tab_name}: %_idx {z_type} does not match calculated {z_type} for row {i_rowid}"
                        )));
                    }
                }
            }

            if n_non_tombstone + n_tombstone != n_entry {
                return Ok(Some(format!("{z_tab_name}: bad tombstone count")));
            }
            n_total_entry += n_non_tombstone as i64;
        }

        if n_got != n_total_entry {
            return Ok(Some(format!(
                "{z_tab_name}: wrong number of entries in %_base - have {n_got}, expect {n_total_entry}"
            )));
        }

        Ok(None)
    }
}

fn validate_insert_vector<'a>(
    inner: &mut Vec1TabInner,
    ctx: &mut dyn VTabHostContext,
    vec_val: &'a Value,
) -> Result<&'a [u8]> {
    let bytes = match vec_val {
        Value::Blob(b) => b.as_slice(),
        Value::Integer(_) => {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "vec1: unexpected vector type INTEGER, expected BLOB",
            ));
        }
        Value::Real(_) => {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "vec1: unexpected vector type FLOAT, expected BLOB",
            ));
        }
        Value::Text(_) | Value::RawText(_) => {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "vec1: unexpected vector type TEXT, expected BLOB",
            ));
        }
        Value::Null => {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "vec1: unexpected vector type NULL, expected BLOB",
            ));
        }
    };
    if inner.cfg.n_elem > 0 {
        if bytes.len() != inner.cfg.n_elem * 4 {
            return Err(inner.vector_size_error(bytes.len()));
        }
    } else {
        inner.fix_vector_size(ctx, bytes.len())?;
    }
    if bytes_is_non_finite(bytes) {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "vec1: non-finite value not allowed in vector",
        ));
    }
    Ok(bytes)
}

fn insert_row_into_table(
    inner: &mut Vec1TabInner,
    ctx: &mut dyn VTabHostContext,
    new_id_val: &Value,
    vec_bytes: &[u8],
    meta_vals: &[Value],
) -> Result<i64> {
    if (inner.mod_data.hdr.flags & VEC1_MODEL_INDEX) != 0 && inner.writer.is_none() {
        inner.writer = Some(Vec1Writer::alloc(
            &inner.mod_data,
            inner.cfg.n_elem,
            inner.n_meta,
            inner.n_tmp_vec,
            false,
        )?);
    }

    let mut i_bucket: i32 = 0;
    if let Some(ref mut writer) = inner.writer {
        let a_vec = bytes_to_f32_vec(vec_bytes);
        i_bucket = inner
            .mod_data
            .quantize_vector(&mut writer.a_residual, &a_vec, &mut writer.a_pq) as i32;
    }

    let base_tbl = shadow_tbl(&inner.z_db, &inner.z_name, "base");
    let mut placeholders = String::from("?, ?");
    for _ in 0..inner.n_meta {
        placeholders.push_str(",?");
    }
    let mut params = Vec::with_capacity(2 + inner.n_meta);
    params.push(new_id_val.clone());
    if inner.mod_data.is_flat() {
        params.push(Value::Integer(i64::from(i_bucket)));
    } else {
        params.push(Value::Blob(vec_bytes.to_vec()));
    }
    for ii in 0..inner.n_meta {
        params.push(meta_vals.get(ii).cloned().unwrap_or(Value::Null));
    }
    ctx.execute_sql_counted(
        &format!("INSERT INTO {base_tbl} VALUES({placeholders})"),
        &params,
    )
    .map_err(|e| {
        if e.code == ErrorCode::Constraint {
            SqliteError::new(ErrorCode::Constraint, "constraint failed")
        } else {
            e
        }
    })?;
    let out_rowid = ctx.last_insert_rowid();

    if (inner.mod_data.hdr.flags & VEC1_MODEL_INDEX) != 0 {
        inner.writer_vector(ctx, out_rowid, vec_bytes, &mut i_bucket)?;
        let bld = &mut inner.writer.as_mut().expect("writer").a_bld[i_bucket as usize];
        for (ii, meta) in bld.a_meta.iter_mut().enumerate().take(inner.n_meta) {
            let val = meta_vals.get(ii).unwrap_or(&Value::Null);
            meta_builder_append_value(meta, val)?;
        }
    }
    Ok(out_rowid)
}

/// `vec1IntegrityCheckBucket` (`vec1.c:12429`).
fn integrity_check_bucket(p_mod: &Vec1Model, a_vec: &[f32], i_bucket: i32) -> bool {
    let n_elem = p_mod.hdr.n_elem as usize;
    let n_bucket = p_mod.hdr.n_bucket as usize;
    if n_bucket == 0 {
        return i_bucket != 0;
    }
    if i_bucket < 0 || (i_bucket as usize) >= n_bucket {
        return true;
    }
    let ib = i_bucket as usize;
    let mut f_best = 0.0f64;
    let i_best = best_match_simple(&p_mod.a_centroid, n_bucket, a_vec, n_elem, Some(&mut f_best));
    if i_best == ib {
        return false;
    }
    let f_dist = l2_dist(&a_vec[..n_elem], &p_mod.a_centroid[ib * n_elem..(ib + 1) * n_elem]);
    !bucket_is_near_tie(f_best, f_dist)
}

/// `vec1IntegrityCheckEncoded` (`vec1.c:12324`).
fn integrity_check_encoded(
    p_mod: &Vec1Model,
    a_vec: &[f32],
    i_entry: usize,
    a_blob: &[u8],
) -> Result<bool> {
    let n_enc = p_mod.encoded_vector_size();
    let n_elem = p_mod.hdr.n_elem as usize;
    let n_codebook = p_mod.hdr.n_codebook as usize;
    let _g = charge_bytes(n_elem * 4 + n_enc * 2)?;

    let mut a_enc = vec![0u8; n_enc];
    let mut a_idx = vec![0u8; n_enc];
    p_mod.encode_vector(a_vec, &mut a_enc);

    let flags = get_u32(&a_blob[0..4]);
    let n_entry = get_u32(&a_blob[4..8]) as usize;
    let mut i_off = VEC1_LIST_SZHDR + n_entry * if (flags & VEC1_LIST_64BIT) != 0 { 8 } else { 4 };
    let mut i_out = 0usize;
    if (p_mod.hdr.flags & VEC1_MODEL_BITQUANT) != 0 {
        let i_norm = i_off + list_norm_offset(i_entry, n_codebook);
        a_idx[0..4].copy_from_slice(&a_blob[i_norm..i_norm + 4]);
        i_off += list_code_offset(i_entry, n_codebook);
        i_out = 4;
    } else {
        i_off += list_blocked_offset(i_entry, n_codebook);
    }
    for _ in 0..n_codebook {
        a_idx[i_out] = a_blob[i_off];
        i_out += 1;
        i_off += VEC1_PQ_BLOCKSIZE;
    }

    if a_enc != a_idx {
        const F_TOL: f32 = 0.000001;
        if (p_mod.hdr.flags & VEC1_MODEL_BITQUANT) != 0 {
            let norm1 = f32::from_ne_bytes([a_enc[0], a_enc[1], a_enc[2], a_enc[3]]);
            let norm2 = f32::from_ne_bytes([a_idx[0], a_idx[1], a_idx[2], a_idx[3]]);
            if !float_within_tolerance(norm1, norm2, F_TOL) {
                return Ok(true);
            }
            if a_enc[4..] != a_idx[4..] {
                return Ok(true);
            }
        } else {
            let mut v1 = vec![0.0f32; n_elem];
            p_mod.decode_vector(&a_enc, &mut v1);
            let e1 = l2_dist(&v1, &a_vec[..n_elem]) as f32;
            p_mod.decode_vector(&a_idx, &mut v1);
            let e2 = l2_dist(&v1, &a_vec[..n_elem]) as f32;
            if !float_within_tolerance(e1, e2, F_TOL) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

// ============================================================================
// Query Execution & Cursor (`Vec1Query`, `Vec1Csr`, `vec1.c:6458-9730`)
// ============================================================================

struct Vec1Query {
    k: i64,
    n_probe: usize,
    n_probe_slack: f64,
    b_streaming: bool,
    filters: Vec<Vec1Filter>,
    a_vector: Vec<f32>,
    a_transform: Vec<f32>,
    a_buckets_rem: Vec<Vec1BucketResult>,
    n_orig_res: usize,
    heap: Vec1AnnHeap,
    _guard: membudget::MemGuard,
}

#[allow(clippy::large_enum_variant)]
enum CsrMode {
    Eof,
    /// Full scan, rowid lookup, or SQL-based NN (`index:"none"` / `K=0`).
    Rows {
        rows: Vec<Vec<Value>>,
        pos: usize,
        b_sql_nn: bool,
    },
    /// Indexed ANN / flat / streaming query (`pQuery != NULL`).
    Indexed {
        query: Vec1Query,
        i_cur: usize,
        n_cur: usize,
        seeked_row: Option<Vec<Value>>,
        /// True when `eDistance == COS && nCodebook > 0` (`vec1.c:9711`, trunk `fa264d4`).
        b_cos_quantized: bool,
    },
}

pub struct Vec1Csr {
    tab: Arc<Mutex<Vec1TabInner>>,
    z_name: String,
    mode: CsrMode,
    b_load_config: bool,
    z_distance_cache: Option<String>,
}

impl Vec1Csr {
    fn new(tab: Arc<Mutex<Vec1TabInner>>, z_name: String) -> Self {
        Self {
            tab,
            z_name,
            mode: CsrMode::Eof,
            b_load_config: false,
            z_distance_cache: None,
        }
    }

    fn reset(&mut self) {
        self.mode = CsrMode::Eof;
        self.z_distance_cache = None;
    }

    /// `vec1SetupKANNQuery` (`vec1.c:9032`).
    fn setup_kann_query(
        inner: &Vec1TabInner,
        ctx: &mut dyn VTabHostContext,
        idx_str: &str,
        args: &[Value],
        in_lists: &[Option<Vec<Value>>],
    ) -> Result<Vec1Query> {
        let n_elem = inner.cfg.n_elem;
        let n_space = n_elem.max(inner.n_tmp_vec);
        let vec_bytes: &[u8] = match args.first() {
            Some(Value::Blob(b)) => b.as_slice(),
            Some(Value::Text(s)) => s.as_bytes(),
            Some(Value::RawText(b)) => b.as_slice(),
            _ => &[],
        };
        let b_transform = inner.mod_data.transform_required();
        let n_bit = if (inner.mod_data.hdr.flags & VEC1_MODEL_BITQUANT) != 0 {
            4 + inner.mod_data.hdr.n_codebook as usize
        } else {
            0
        };
        let guard = charge_bytes(
            128 + n_space * 4 * (1 + usize::from(b_transform)) + n_bit,
        )?;

        let mut a_vector = vec![0.0f32; n_space];
        if n_elem != 0 {
            if vec_bytes.len() != n_elem * 4 {
                return Err(inner.vector_size_error(vec_bytes.len()));
            }
            for (i, chunk) in vec_bytes.as_chunks::<4>().0.iter().enumerate() {
                a_vector[i] = f32::from_ne_bytes(*chunk);
            }
        }
        if bytes_is_non_finite(vec_bytes) {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "vec1: non-finite value not allowed in vector",
            ));
        }

        let default_nprobe_arg = inner
            .tab_list
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .n_probe_arg;
        let mut q = Vec1Query {
            k: i64::MIN,
            n_probe: inner.interpret_nprobe(default_nprobe_arg),
            n_probe_slack: 0.0,
            b_streaming: false,
            filters: Vec::new(),
            a_vector,
            a_transform: vec![0.0f32; n_space],
            a_buckets_rem: Vec::new(),
            n_orig_res: 0,
            heap: Vec1AnnHeap::default(),
            _guard: guard,
        };

        let idx_bytes = idx_str.as_bytes();
        let mut i_str = 0usize;
        let mut i_arg = 1usize;

        if i_str < idx_bytes.len() && idx_bytes[i_str] == VEC1_OP_PARAMS {
            let p_val = args.get(i_arg).unwrap_or(&Value::Null);
            i_arg += 1;
            i_str += 1;
            let (e_num, i_v, f_v) = value_numeric_type(p_val);
            if e_num == SQLITE_INTEGER {
                q.k = if i_v < 0 { -1 } else { i_v };
            } else if e_num == SQLITE_FLOAT {
                if f_v > 0.0 && f_v <= (VEC1_MAX_K as f64) && f_v == (f_v as i64) as f64 {
                    q.k = f_v as i64;
                } else {
                    q.k = -1;
                }
            } else if matches!(p_val, Value::Text(_) | Value::RawText(_)) {
                let z_json = p_val.to_text_lossy();
                parse_json_config_vtab(ctx, &z_json, |entry: &JsonCfgEntry<'_>| {
                    const OPTS: &[&str] = &["nprobe", "K", "streaming", "nprobe_slack"];
                    let opt = config_enum(entry.key, OPTS, "option")?;
                    match opt {
                        0 => {
                            if entry.f_val <= 0.0 || !entry.f_val.is_finite() {
                                return Err(SqliteError::new(
                                    ErrorCode::Error,
                                    "vec1: nprobe must be a numeric value greater than 0.0",
                                ));
                            }
                            q.n_probe = inner.interpret_nprobe(entry.f_val);
                        }
                        1 => {
                            if entry.e_type == SQLITE_INTEGER && entry.i_val != i64::MIN {
                                q.k = entry.i_val;
                            } else {
                                q.k = -1;
                            }
                        }
                        2 => {
                            q.b_streaming = (entry.f_val as i32) != 0;
                        }
                        _ => {
                            q.n_probe_slack = entry.f_val;
                        }
                    }
                    Ok(())
                })?;
            } else {
                q.k = -1;
            }
        }

        while i_str < idx_bytes.len() {
            let c = idx_bytes[i_str];
            i_str += 1;
            let arg_idx = i_arg;
            let p_val = args.get(arg_idx).unwrap_or(&Value::Null);
            i_arg += 1;
            if c == VEC1_OP_LIMIT {
                let iv = value_int(p_val);
                if iv >= 0 && (q.k == i64::MIN || q.k > 0) {
                    q.k = if q.k < 0 {
                        i64::from(iv)
                    } else {
                        q.k.min(i64::from(iv))
                    };
                }
            } else {
                let i_meta = decode_meta_idx(&idx_bytes[i_str..i_str + 2]);
                i_str += 2;
                if c == VEC1_OP_IN {
                    let list_vals = in_lists
                        .get(arg_idx)
                        .and_then(|o| o.as_ref())
                        .map_or(&[][..], Vec::as_slice);
                    q.filters.push(Vec1Filter {
                        vop: VEC1_OP_IN,
                        i_meta,
                        e_type: SQLITE_NULL,
                        i_val: list_vals.len() as i64,
                        f_val: 0.0,
                        data: Vec::new(),
                    });
                    for lv in list_vals {
                        q.filters.push(Vec1Filter::from_value(VEC1_OP_EQ, i_meta, lv)?);
                    }
                } else if c == VEC1_OP_NOTNULL {
                    q.filters.push(Vec1Filter {
                        vop: VEC1_OP_NOTNULL,
                        i_meta,
                        e_type: SQLITE_BLOB,
                        i_val: 0,
                        f_val: 0.0,
                        data: Vec::new(),
                    });
                } else if c == VEC1_OP_ISNULL {
                    q.filters.push(Vec1Filter {
                        vop: VEC1_OP_IS,
                        i_meta,
                        e_type: SQLITE_NULL,
                        i_val: 0,
                        f_val: 0.0,
                        data: Vec::new(),
                    });
                } else {
                    q.filters.push(Vec1Filter::from_value(c, i_meta, p_val)?);
                }
            }
        }

        if q.k == i64::MIN {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "vec1: no K value or visible LIMIT clause",
            ));
        }
        if q.k < 0 || q.k > VEC1_MAX_K {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("vec1: K must be an integer value between 0 and {VEC1_MAX_K}"),
            ));
        }
        if q.b_streaming && q.k == 0 {
            q.k = 1;
        }
        Ok(q)
    }

    /// `vec1QueryToSql` (`vec1.c:9238`): SQL fallback for `index:"none"` / empty / `K=0`.
    fn query_to_sql(
        inner: &Vec1TabInner,
        ctx: &mut dyn VTabHostContext,
        q: &Vec1Query,
    ) -> Result<Vec<Vec<Value>>> {
        let mut z_where = String::new();
        let mut params: Vec<Value> = Vec::new();
        let mut i_next_var = 1usize;
        let mut ii = 0usize;

        while ii < q.filters.len() {
            if !z_where.is_empty() {
                z_where.push_str(" AND ");
            }
            let f = &q.filters[ii];
            if f.vop == VEC1_OP_IN {
                let cnt = f.i_val as usize;
                z_where.push_str(&format!("c{} IN(", f.i_meta));
                for jj in 0..cnt {
                    if jj > 0 {
                        z_where.push_str(", ");
                    }
                    z_where.push_str(&format!("?{i_next_var}"));
                    i_next_var += 1;
                    params.push(filter_to_value(&q.filters[ii + 1 + jj]));
                }
                z_where.push(')');
                ii += 1 + cnt;
            } else {
                let (op_str, has_rhs) = match f.vop {
                    VEC1_OP_EQ => ("=", true),
                    VEC1_OP_LT => ("<", true),
                    VEC1_OP_GT => (">", true),
                    VEC1_OP_LE => ("<=", true),
                    VEC1_OP_GE => (">=", true),
                    VEC1_OP_IS => ("IS", true),
                    _ => ("IS NOT NULL", false),
                };
                z_where.push_str(&format!("c{} {op_str}", f.i_meta));
                if has_rhs {
                    z_where.push_str(&format!(" ?{i_next_var}"));
                    i_next_var += 1;
                    params.push(filter_to_value(f));
                }
                ii += 1;
            }
        }

        let z_dist = if inner.mod_data.hdr.e_distance == VEC1_DISTANCE_COS {
            "vec1_cos_distance"
        } else {
            "vec1_l2_distance"
        };
        let base_tbl = shadow_tbl(&inner.z_db, &inner.z_name, "base");
        let where_clause = if z_where.is_empty() {
            String::new()
        } else {
            format!(" WHERE {z_where}")
        };
        let lim = if q.b_streaming { -1 } else { q.k };
        let vec_blob = f32_slice_to_byte_vec(&q.a_vector[..inner.cfg.n_elem]);
        params.push(Value::Blob(vec_blob));
        let sql = format!(
            "SELECT *, {z_dist}(?{i_next_var}, vector) AS d FROM {base_tbl}{where_clause} ORDER BY d LIMIT {lim}"
        );
        ctx.query_sql(&sql, &params)
    }

    /// `vec1DoKANNBucket` (`vec1.c:8470`).
    #[allow(clippy::too_many_arguments)]
    fn do_kann_bucket(
        inner: &mut Vec1TabInner,
        ctx: &mut dyn VTabHostContext,
        q: &mut Vec1Query,
        i_bucket: Option<usize>,
        p_dist: &mut Vec<f32>,
        p_dist_guard: &mut membudget::MemGuard,
        p_meta: &mut Vec1Buffer,
        p_bitmask: &mut Vec1Buffer,
    ) -> Result<()> {
        let n_elem = inner.cfg.n_elem;
        let b_use_bq = (inner.mod_data.hdr.flags & VEC1_MODEL_BITQUANT) != 0;
        let n_codebook = inner.mod_data.hdr.n_codebook as usize;
        let b_use_pq = n_codebook > 0 && !b_use_bq;
        let mut f_residual_norm2 = 0.0f32;

        if b_use_pq || b_use_bq {
            if p_dist.is_empty() {
                let lut_len = if b_use_pq {
                    n_codebook * VEC1_PQ_CODEBOOK_SZ
                } else {
                    n_elem.div_ceil(8) * 256
                };
                let (lut, g) = alloc_tracked_vec::<f32>(lut_len)?;
                *p_dist = lut;
                *p_dist_guard = g;

                inner.qinstr_start(VEC1_QINSTR_LUT);
                let a_encode: &[f32] = if (inner.mod_data.hdr.flags & VEC1_MODEL_RESIDUAL) != 0 {
                    let b = i_bucket.expect("residual requires bucket");
                    let cent = &inner.mod_data.a_centroid[b * n_elem..(b + 1) * n_elem];
                    sub(&mut inner.a_tmp_vec, &q.a_transform, cent, n_elem);
                    for v in inner.a_tmp_vec.iter_mut().skip(n_elem) {
                        *v = 0.0;
                    }
                    &inner.a_tmp_vec
                } else {
                    &q.a_transform
                };
                if b_use_pq {
                    inner.mod_data.pq_lut_build(a_encode, p_dist);
                } else {
                    inner.mod_data.binary_quant_lut_build(n_elem, a_encode, p_dist);
                    f_residual_norm2 = vector_norm2(&a_encode[..n_elem]) as f32;
                }
                inner.qinstr_stop(VEC1_QINSTR_LUT);
            } else if b_use_bq {
                f_residual_norm2 = vector_norm2(&q.a_transform[..n_elem]) as f32;
            }
        }

        let idx_tbl = shadow_tbl(&inner.z_db, &inner.z_name, "idx");
        inner.qinstr_start(VEC1_QINSTR_IDXREAD);
        let rows = match i_bucket {
            None => ctx.query_sql(&format!("SELECT val, bucket, rowid FROM {idx_tbl}"), &[])?,
            Some(b) => ctx.query_sql(
                &format!("SELECT val, bucket, rowid FROM {idx_tbl} WHERE bucket = 0+?"),
                &[Value::Integer(b as i64)],
            )?,
        };
        inner.qinstr_stop(VEC1_QINSTR_IDXREAD);

        let z_db = inner.z_db.clone();
        let z_name = inner.z_name.clone();

        for row in rows {
            let a_blob: &[u8] = match row.first() {
                Some(Value::Blob(b)) => b.as_slice(),
                _ => &[],
            };
            if check_idx_size(&inner.mod_data, n_elem, a_blob) {
                return Err(corrupt_vtab());
            }
            let n_entry = get_u32(&a_blob[4..8]) as usize;
            let i_id = row.get(2).map_or(0, value_int64);

            p_bitmask.n = 0;
            if !q.filters.is_empty() {
                let n_byte = n_entry.div_ceil(8);
                p_bitmask.grow(n_byte)?;
                p_bitmask.a[..n_byte].fill(0);
                p_bitmask.n = n_byte;

                let mut fi = 0usize;
                while fi < q.filters.len() {
                    let i_meta = q.filters[fi].i_meta;
                    inner.qinstr_start(VEC1_QINSTR_METAREAD);
                    read_meta_into(ctx, &z_db, &z_name, n_entry as u32, p_meta, i_id, i_meta)?;
                    inner.qinstr_stop(VEC1_QINSTR_METAREAD);

                    inner.qinstr_start(VEC1_QINSTR_METASCAN);
                    apply_meta_filter_blob(
                        &q.filters,
                        fi,
                        n_entry,
                        p_meta.as_slice(),
                        &mut p_bitmask.a[..n_byte],
                    )?;
                    inner.qinstr_stop(VEC1_QINSTR_METASCAN);

                    if q.filters[fi].vop == VEC1_OP_IN {
                        fi += 1 + q.filters[fi].i_val as usize;
                    } else {
                        fi += 1;
                    }
                }
            }

            inner.qinstr_start(VEC1_QINSTR_PQSCAN);
            let flags = get_u32(&a_blob[0..4]);
            let sz_rowid = if (flags & VEC1_LIST_64BIT) != 0 { 8 } else { 4 };
            let mask_opt = if p_bitmask.n > 0 {
                Some(p_bitmask.as_slice())
            } else {
                None
            };

            if !p_dist.is_empty() {
                scan_blocked(
                    &mut q.heap,
                    mask_opt,
                    p_dist,
                    n_codebook,
                    a_blob,
                    sz_rowid,
                    n_entry,
                    if b_use_bq { 4 } else { 0 },
                    f_residual_norm2,
                );
            } else {
                let sz_vec = n_elem * 4;
                let e_dist = inner.mod_data.hdr.e_distance;
                let q_vec = &q.a_vector[..n_elem];
                for ii in 0..n_entry {
                    if let Some(m) = mask_opt
                        && (m[ii / 8] & (1 << (ii % 8))) != 0
                    {
                        continue;
                    }
                    let r_off = VEC1_LIST_SZHDR + ii * sz_rowid;
                    let i_rowid = if sz_rowid == 4 {
                        let r = i64::from(get_u32(&a_blob[r_off..r_off + 4]));
                        if r == VEC1_TOMBSTONE_32 {
                            continue;
                        }
                        r
                    } else {
                        let r = get_u64(&a_blob[r_off..r_off + 8]) as i64;
                        if r == VEC1_TOMBSTONE_64 {
                            continue;
                        }
                        r
                    };
                    let v_off = VEC1_LIST_SZHDR + n_entry * sz_rowid + ii * sz_vec;
                    let f_dist = if e_dist == VEC1_DISTANCE_COS {
                        cos_dist_bytes(q_vec, &a_blob[v_off..v_off + sz_vec])
                    } else {
                        l2_dist_bytes(q_vec, &a_blob[v_off..v_off + sz_vec])
                    };
                    q.heap.insert(i_rowid, f_dist);
                }
            }
            inner.qinstr_stop(VEC1_QINSTR_PQSCAN);

            if let Some(err) = q.heap.rc.take() {
                return Err(err);
            }
        }
        Ok(())
    }

    /// `vec1DoKANNQuery` (`vec1.c:8588`).
    fn do_kann_query(
        inner: &mut Vec1TabInner,
        ctx: &mut dyn VTabHostContext,
        q: &mut Vec1Query,
    ) -> Result<usize> {
        inner.qinstr_start(VEC1_QINSTR_INITQUERY);
        let used_tmp = inner
            .mod_data
            .transform_input_vector(&mut q.a_transform, &q.a_vector);
        if !used_tmp {
            q.a_transform.copy_from_slice(&q.a_vector);
        }
        q.heap.init(q.k as usize, q.b_streaming)?;
        inner.qinstr_stop(VEC1_QINSTR_INITQUERY);

        inner.qinstr_start(VEC1_QINSTR_COARSE);
        let n_bucket = inner.mod_data.hdr.n_bucket as usize;
        let mut buckets: Vec<Vec1BucketResult> = Vec::new();
        let mut _buckets_guard = membudget::MemGuard::none();
        if n_bucket > 0 {
            let (mut b_vec, g) = alloc_tracked_vec::<Vec1BucketResult>(n_bucket)?;
            let n_elem = inner.mod_data.hdr.n_elem as usize;
            for (ii, slot) in b_vec.iter_mut().enumerate() {
                let cent = &inner.mod_data.a_centroid[ii * n_elem..(ii + 1) * n_elem];
                slot.i_bucket = ii;
                slot.f_dist = l2_dist(&q.a_transform[..n_elem], cent) as f32;
            }
            if q.n_probe < n_bucket {
                bucket_select(&mut b_vec, q.n_probe);
                bucket_sort(&mut b_vec[..q.n_probe])?;
            }
            buckets = b_vec;
            _buckets_guard = g;
        }
        inner.qinstr_stop(VEC1_QINSTR_COARSE);

        let mut p_meta = Vec1Buffer::new();
        let mut p_bitmask = Vec1Buffer::new();
        let mut p_dist: Vec<f32> = Vec::new();
        let mut p_dist_guard = membudget::MemGuard::none();

        let mut i_probe = 0usize;
        while i_probe < q.n_probe {
            let bucket_opt = if n_bucket > 0 {
                if q.n_probe_slack > 0.0
                    && f64::from(buckets[i_probe].f_dist)
                        > f64::from(buckets[0].f_dist) * (1.0 + q.n_probe_slack)
                {
                    break;
                }
                Some(buckets[i_probe].i_bucket)
            } else {
                None
            };
            if (inner.mod_data.hdr.flags & VEC1_MODEL_RESIDUAL) != 0 {
                p_dist.clear();
            }
            Self::do_kann_bucket(
                inner,
                ctx,
                q,
                bucket_opt,
                &mut p_dist,
                &mut p_dist_guard,
                &mut p_meta,
                &mut p_bitmask,
            )?;
            i_probe += 1;
        }

        inner.qinstr_start(VEC1_QINSTR_FINALSORT);
        let n_sort = q.heap.n_res.min(q.k as usize);
        if q.b_streaming {
            if n_bucket > i_probe {
                q.a_buckets_rem = buckets[i_probe..n_bucket].to_vec();
            }
            q.n_orig_res = q.heap.n_res.max(16);
        }
        ann_result_sort(&mut q.heap.a_res[..n_sort])?;
        inner.qinstr_stop(VEC1_QINSTR_FINALSORT);
        Ok(n_sort)
    }

    /// `vec1StreamingNext` (`vec1.c:6681`).
    fn streaming_next(
        inner: &mut Vec1TabInner,
        ctx: &mut dyn VTabHostContext,
        q: &mut Vec1Query,
        prev_n_cur: usize,
    ) -> Result<usize> {
        let n_res = q.heap.n_res;
        let n_sort_avail = n_res.saturating_sub(prev_n_cur);
        // Re-heapify the remaining results after `prev_n_cur`
        let remaining: Vec<_> = q.heap.a_res[prev_n_cur..n_res].to_vec();
        q.heap.n_res = 0;
        for item in remaining {
            q.heap.insert(item.i_rowid, item.f_dist);
        }
        if let Some(err) = q.heap.rc.take() {
            return Err(err);
        }

        let mut p_dist = Vec::new();
        let mut p_dist_guard = membudget::MemGuard::none();
        let mut p_meta = Vec1Buffer::new();
        let mut p_bitmask = Vec1Buffer::new();

        while !q.a_buckets_rem.is_empty() && n_sort_avail <= (q.n_orig_res / 2) {
            let mut i_best = 0usize;
            for ii in 1..q.a_buckets_rem.len() {
                if q.a_buckets_rem[ii].f_dist < q.a_buckets_rem[i_best].f_dist {
                    i_best = ii;
                }
            }
            let i_bucket = q.a_buckets_rem.swap_remove(i_best).i_bucket;
            p_dist.clear();
            Self::do_kann_bucket(
                inner,
                ctx,
                q,
                Some(i_bucket),
                &mut p_dist,
                &mut p_dist_guard,
                &mut p_meta,
                &mut p_bitmask,
            )?;
            if q.heap.n_res > (q.n_orig_res / 2) {
                break;
            }
        }

        let n_sort = q.heap.n_max.min(q.heap.n_res);
        ann_result_sort(&mut q.heap.a_res[..n_sort])?;
        Ok(n_sort)
    }

    fn seek_current_row(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        let CsrMode::Indexed {
            query,
            i_cur,
            seeked_row,
            ..
        } = &mut self.mode
        else {
            return Ok(());
        };
        if seeked_row.is_some() {
            return Ok(());
        }
        let i_rowid = query.heap.a_res[*i_cur].i_rowid;
        let base_tbl = {
            let inner = self
                .tab
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            shadow_tbl(&inner.z_db, &inner.z_name, "base")
        };
        let rows = ctx.query_sql(
            &format!("SELECT * FROM {base_tbl} WHERE id=?"),
            &[Value::Integer(i_rowid)],
        )?;
        let Some(row) = rows.into_iter().next() else {
            self.mode = CsrMode::Eof;
            return Err(corrupt_vtab());
        };
        *seeked_row = Some(row);
        Ok(())
    }

    fn current_base_row(&self) -> Option<&[Value]> {
        match &self.mode {
            CsrMode::Rows { rows, pos, .. } => rows.get(*pos).map(Vec::as_slice),
            CsrMode::Indexed { seeked_row, .. } => seeked_row.as_deref(),
            CsrMode::Eof => None,
        }
    }

    /// `vec1GetVector` (`vec1.c:9510`).
    fn get_vector(&mut self, ctx: &mut dyn VTabHostContext) -> Result<Option<Vec<u8>>> {
        self.seek_current_row(ctx)?;
        let (is_flat, i_rowid, i_bucket, direct_bytes) = {
            let inner = self
                .tab
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let row = self.current_base_row().ok_or_else(corrupt_vtab)?;
            if inner.mod_data.is_flat() {
                (
                    true,
                    row.first().map_or(0, value_int64),
                    row.get(1).map_or(0, value_int),
                    None,
                )
            } else {
                let bytes = match row.get(1) {
                    Some(Value::Blob(b)) => Some(b.clone()),
                    Some(Value::Text(s)) => Some(s.as_bytes().to_vec()),
                    Some(Value::RawText(b)) => Some(b.clone()),
                    _ => None,
                };
                (false, 0, 0, bytes)
            }
        };

        if !is_flat {
            return Ok(direct_bytes);
        }
        if i_bucket < 0 {
            return Err(corrupt_vtab());
        }
        let inner = self
            .tab
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(mut loc) = inner.find_by_rowid(ctx, i_bucket as usize, false, i_rowid)? else {
            return Ok(None);
        };
        let n_vec = inner.cfg.n_elem * 4;
        let (mut a_vec, _g) = alloc_tracked_vec::<u8>(n_vec)?;
        let res = if let Some(b_idx) = loc.in_writer_bucket {
            let bld = &inner.writer.as_ref().expect("writer").a_bld[b_idx];
            let off = n_vec * loc.i_entry;
            a_vec.copy_from_slice(&bld.buf_data.a[off..off + n_vec]);
            Ok(())
        } else if let Some(ref mut blob) = loc.disk_blob {
            let off = VEC1_LIST_SZHDR + (loc.n_entry * loc.sz_rowid) + (loc.i_entry * n_vec);
            ctx.blob_read(blob, &mut a_vec, off)
        } else {
            Ok(())
        };
        if let Some(b) = loc.disk_blob.take() {
            let _ = ctx.blob_close(b);
        }
        res?;
        Ok(Some(a_vec))
    }

    /// `vec1DistanceStats` (`vec1.c:9611`).
    fn distance_stats(&mut self, ctx: &mut dyn VTabHostContext) -> Result<Option<String>> {
        if let Some(ref cached) = self.z_distance_cache {
            return Ok(Some(cached.clone()));
        }
        let Some(vec_bytes) = self.get_vector(ctx)? else {
            return Ok(None);
        };
        let mut inner = self
            .tab
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let n_elem = inner.cfg.n_elem;
        if vec_bytes.is_empty() {
            return Ok(None);
        }
        if vec_bytes.len() != n_elem * 4 {
            return Err(corrupt_vtab());
        }
        let a_vec = bytes_to_f32_vec(&vec_bytes);
        let mut i_bucket = 0usize;
        let mut f_coarse_err = 0.0f64;
        let mut f_recon_err = 0.0f64;

        let n_bucket = inner.mod_data.hdr.n_bucket as usize;
        let n_codebook = inner.mod_data.hdr.n_codebook as usize;

        if n_bucket > 1 || n_codebook > 0 {
            let inner_ref = &mut *inner;
            let used_tmp = inner_ref
                .mod_data
                .transform_input_vector(&mut inner_ref.a_tmp_vec, &a_vec);
            let mut work = if used_tmp {
                inner_ref.a_tmp_vec.clone()
            } else {
                let mut v = vec![0.0f32; inner_ref.n_tmp_vec.max(n_elem)];
                v[..n_elem].copy_from_slice(&a_vec);
                v
            };

            if n_bucket > 1 {
                i_bucket = best_match_simple(
                    &inner.mod_data.a_centroid,
                    n_bucket,
                    &work,
                    n_elem,
                    Some(&mut f_coarse_err),
                );
                if (inner.mod_data.hdr.flags & VEC1_MODEL_RESIDUAL) != 0 {
                    let cent = &inner.mod_data.a_centroid[i_bucket * n_elem..(i_bucket + 1) * n_elem];
                    sub_in_place(&mut work, cent, n_elem);
                }
            }

            if n_codebook > 0 {
                let n_code = inner.mod_data.encoded_vector_size();
                // vec1.c:9597 (trunk 12afef8): no longer formats code string or divides by norm
                let _g = charge_bytes(n_elem * 4 + n_code)?;
                let mut a_code = vec![0u8; n_code];
                let mut a_round = vec![0.0f32; n_elem];
                inner.mod_data.encode_vector(&work, &mut a_code);
                inner.mod_data.decode_vector(&a_code, &mut a_round);
                f_recon_err = l2_dist(&work[..n_elem], &a_round);
            }
        }

        let ce_s = String::from_utf8_lossy(
            &sqliters_vdbe::printf::sqlite_printf(b"%f", &[Value::Real(f_coarse_err)])
                .map_err(|_| nomem())?,
        )
        .into_owned();
        let re_s = String::from_utf8_lossy(
            &sqliters_vdbe::printf::sqlite_printf(b"%f", &[Value::Real(f_recon_err)])
                .map_err(|_| nomem())?,
        )
        .into_owned();
        let text = format!(
            "{{bucket:{i_bucket}, coarse_error:{ce_s}, reconstruction_error:{re_s}}}"
        );
        self.z_distance_cache = Some(text.clone());
        Ok(Some(text))
    }
}

fn filter_to_value(f: &Vec1Filter) -> Value {
    match f.e_type {
        SQLITE_NULL => Value::Null,
        SQLITE_INTEGER => Value::Integer(f.i_val),
        SQLITE_FLOAT => Value::Real(f.f_val),
        SQLITE_TEXT => match std::str::from_utf8(&f.data) {
            Ok(s) => Value::Text(s.to_owned()),
            Err(_) => Value::RawText(f.data.clone()),
        },
        _ => Value::Blob(f.data.clone()),
    }
}

/// `vec1ScanBlocked` (`vec1.c:8394` blocked PQ scan path).
#[optimize(speed)]
#[allow(clippy::too_many_arguments)]
fn scan_blocked(
    p_heap: &mut Vec1AnnHeap,
    a_mask: Option<&[u8]>,
    a_dist: &[f32],
    n_codebook: usize,
    a_blob: &[u8],
    sz_rowid: usize,
    n_entry: usize,
    n_norm: usize,
    f_residual_norm2: f32,
) {
    let sz_blk = VEC1_PQ_BLOCKSIZE * (n_codebook + n_norm);
    let i_early = if n_norm == 0 && !p_heap.b_streaming {
        n_codebook / 4
    } else {
        n_codebook
    };
    let tables = &a_dist.as_chunks::<VEC1_PQ_CODEBOOK_SZ>().0[..n_codebook];

    let mut i_off = VEC1_LIST_SZHDR + n_entry * sz_rowid;
    let mut i_blk = 0usize;
    while i_off < a_blob.len() {
        let a_blk = &a_blob[i_off..];
        let rowid_base = VEC1_LIST_SZHDR + i_blk * VEC1_PQ_BLOCKSIZE * sz_rowid;
        let n_slot = VEC1_PQ_BLOCKSIZE.min(n_entry - i_blk * VEC1_PQ_BLOCKSIZE);
        let mut a_acc = [0.0f32; VEC1_PQ_BLOCKSIZE];

        let code_chunks = &a_blk[n_norm * VEC1_PQ_BLOCKSIZE..]
            .as_chunks::<VEC1_PQ_BLOCKSIZE>()
            .0[..n_codebook];
        let mut skipped = false;
        for (i_book, (a_table, a_code)) in tables.iter().zip(code_chunks.iter()).enumerate() {
            for (acc, &code) in a_acc.iter_mut().zip(a_code.iter()) {
                *acc += a_table[usize::from(code)];
            }
            if i_book >= i_early && (i_book & 0x03) == 0x03 {
                let f_min = p_heap.f_min as f32;
                if !a_acc.iter().any(|&v| v < f_min) {
                    skipped = true;
                    break;
                }
            }
        }

        if !skipped {
            if n_norm != 0 {
                for jj in 0..n_slot {
                    let norm = f32::from_ne_bytes([
                        a_blk[jj * 4],
                        a_blk[jj * 4 + 1],
                        a_blk[jj * 4 + 2],
                        a_blk[jj * 4 + 3],
                    ]);
                    a_acc[jj] = (f64::from(f_residual_norm2)
                        + (f64::from(norm) - 2.0 * f64::from(a_acc[jj])) * f64::from(norm))
                        as f32;
                }
            }
            for (ii, &dist_f32) in a_acc.iter().enumerate().take(n_slot) {
                let dist = f64::from(dist_f32);
                if dist < p_heap.f_min {
                    if let Some(m) = a_mask {
                        let bit_idx = i_blk * VEC1_PQ_BLOCKSIZE + ii;
                        if (m[bit_idx / 8] & (1 << (ii % 8))) != 0 {
                            continue;
                        }
                    }
                    let r_off = rowid_base + ii * sz_rowid;
                    let i_rowid = if sz_rowid == 4 {
                        let r = i64::from(get_u32(&a_blob[r_off..r_off + 4]));
                        if r == VEC1_TOMBSTONE_32 {
                            continue;
                        }
                        r
                    } else {
                        let r = get_u64(&a_blob[r_off..r_off + 8]) as i64;
                        if r == VEC1_TOMBSTONE_64 {
                            continue;
                        }
                        r
                    };
                    p_heap.insert(i_rowid, dist);
                }
            }
        }

        i_off += sz_blk;
        i_blk += 1;
    }
}

impl VirtualCursor for Vec1Csr {
    fn set_lazy(&mut self, _lazy: bool) -> bool {
        true
    }

    fn filter(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        self.filter_c(ctx, idx_num, idx_str, args, &[])
    }

    /// `vec1FilterMethod` (`vec1.c:11528`, trunk `9c1e089`).
    fn filter_c(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        idx_str: Option<&str>,
        args: &[Value],
        in_lists: &[Option<Vec<Value>>],
    ) -> Result<()> {
        self.reset();
        let Ok(mut inner) = self.tab.try_lock() else {
            return Err(vec1_recursion_error(&self.z_name));
        };
        let b_hw = inner
            .tab_list
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .b_hw_timer;
        inner.b_hw_timer = b_hw;

        let map_inner_corrupt = |e: SqliteError| {
            if e.code == ErrorCode::Corrupt {
                corrupt_vtab()
            } else {
                e
            }
        };

        if !self.b_load_config && (idx_num & 1) != 0 {
            inner.load_config(ctx).map_err(map_inner_corrupt)?;
            self.b_load_config = true;
        }

        let base_tbl = shadow_tbl(&inner.z_db, &inner.z_name, "base");
        if idx_num == 0 || idx_num == 1 {
            let rows = ctx
                .query_sql(&format!("SELECT * FROM {base_tbl}"), &[])
                .map_err(map_inner_corrupt)?;
            self.mode = if rows.is_empty() {
                CsrMode::Eof
            } else {
                CsrMode::Rows {
                    rows,
                    pos: 0,
                    b_sql_nn: false,
                }
            };
        } else if idx_num == 2 || idx_num == 3 {
            let rid = args.first().cloned().unwrap_or(Value::Null);
            let rows = ctx
                .query_sql(&format!("SELECT * FROM {base_tbl} WHERE rowid=?"), &[rid])
                .map_err(map_inner_corrupt)?;
            self.mode = if rows.is_empty() {
                CsrMode::Eof
            } else {
                CsrMode::Rows {
                    rows,
                    pos: 0,
                    b_sql_nn: false,
                }
            };
        } else {
            // idx_num == 5: ANN search
            inner.finish_writer(ctx, false).map_err(map_inner_corrupt)?;
            let b_cos_quantized = inner.mod_data.hdr.e_distance == VEC1_DISTANCE_COS
                && inner.mod_data.hdr.n_codebook > 0;
            inner.qinstr_start(VEC1_QINSTR_TOTAL);
            let res = (|| -> Result<CsrMode> {
                let mut q =
                    Self::setup_kann_query(&inner, ctx, idx_str.unwrap_or(""), args, in_lists)?;
                if (inner.mod_data.hdr.flags & VEC1_MODEL_INDEX) == 0
                    || inner.cfg.n_elem == 0
                    || q.k == 0
                {
                    let rows = Self::query_to_sql(&inner, ctx, &q)?;
                    Ok(if rows.is_empty() {
                        CsrMode::Eof
                    } else {
                        CsrMode::Rows {
                            rows,
                            pos: 0,
                            b_sql_nn: true,
                        }
                    })
                } else {
                    let n_cur = Self::do_kann_query(&mut inner, ctx, &mut q)?;
                    if n_cur == 0 {
                        if q.b_streaming {
                            let n2 = Self::streaming_next(&mut inner, ctx, &mut q, 0)?;
                            if n2 > 0 {
                                return Ok(CsrMode::Indexed {
                                    query: q,
                                    i_cur: 0,
                                    n_cur: n2,
                                    seeked_row: None,
                                    b_cos_quantized,
                                });
                            }
                        }
                        Ok(CsrMode::Eof)
                    } else {
                        Ok(CsrMode::Indexed {
                            query: q,
                            i_cur: 0,
                            n_cur,
                            seeked_row: None,
                            b_cos_quantized,
                        })
                    }
                }
            })();
            inner.qinstr_stop(VEC1_QINSTR_TOTAL);
            self.mode = res.map_err(map_inner_corrupt)?;
        }
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.z_distance_cache = None;
        match &mut self.mode {
            CsrMode::Eof => {}
            CsrMode::Rows { rows, pos, .. } => {
                *pos += 1;
                if *pos >= rows.len() {
                    self.mode = CsrMode::Eof;
                }
            }
            CsrMode::Indexed {
                i_cur,
                n_cur,
                seeked_row,
                ..
            } => {
                *i_cur += 1;
                *seeked_row = None;
                if *i_cur >= *n_cur {
                    self.mode = CsrMode::Eof;
                }
            }
        }
        Ok(())
    }

    fn next_ctx(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        self.z_distance_cache = None;
        let need_stream = match &mut self.mode {
            CsrMode::Eof => return Ok(()),
            CsrMode::Rows { rows, pos, .. } => {
                *pos += 1;
                if *pos >= rows.len() {
                    self.mode = CsrMode::Eof;
                }
                return Ok(());
            }
            CsrMode::Indexed {
                query,
                i_cur,
                n_cur,
                seeked_row,
                ..
            } => {
                *i_cur += 1;
                *seeked_row = None;
                if *i_cur < *n_cur {
                    return Ok(());
                }
                query.b_streaming
            }
        };

        if need_stream
            && let CsrMode::Indexed {
                query,
                i_cur,
                n_cur,
                seeked_row,
                ..
            } = &mut self.mode
        {
            let Ok(mut inner) = self.tab.try_lock() else {
                return Err(vec1_recursion_error(&self.z_name));
            };
            let n_new = Self::streaming_next(&mut inner, ctx, query, *n_cur).map_err(|e| {
                if e.code == ErrorCode::Corrupt {
                    corrupt_vtab()
                } else {
                    e
                }
            })?;
            *i_cur = 0;
            *n_cur = n_new;
            *seeked_row = None;
            if n_new == 0 {
                self.mode = CsrMode::Eof;
            }
            return Ok(());
        }
        self.mode = CsrMode::Eof;
        Ok(())
    }

    fn eof(&self) -> bool {
        matches!(self.mode, CsrMode::Eof)
    }

    fn column(&self, col_idx: usize) -> Result<Value> {
        let i_col = col_idx as i32;
        if i_col == VEC1_COLUMN_DISTANCE {
            match &self.mode {
                CsrMode::Indexed {
                    query,
                    i_cur,
                    b_cos_quantized,
                    ..
                } => {
                    // vec1.c:9711 (trunk fa264d4): quantized squared L2 is 2x cosine distance
                    let mut f_dist = query.heap.a_res[*i_cur].f_dist;
                    if *b_cos_quantized {
                        f_dist /= 2.0;
                    }
                    return Ok(Value::Real(f_dist));
                }
                CsrMode::Rows {
                    rows,
                    pos,
                    b_sql_nn: true,
                } => {
                    return Ok(rows[*pos].last().cloned().unwrap_or(Value::Null));
                }
                _ => return Ok(Value::Null),
            }
        }
        if i_col > VEC1_COLUMN_VECTOR
            && let Some(row) = self.current_base_row()
        {
            return Ok(row.get(col_idx - 2).cloned().unwrap_or(Value::Null));
        }
        Ok(Value::Null)
    }

    fn column_ctx(&mut self, ctx: &mut dyn VTabHostContext, col_idx: usize) -> Result<Value> {
        let i_col = col_idx as i32;
        if i_col == VEC1_COLUMN_DISTANCE {
            match &self.mode {
                CsrMode::Indexed {
                    query,
                    i_cur,
                    b_cos_quantized,
                    ..
                } => {
                    // vec1.c:9711 (trunk fa264d4): quantized squared L2 is 2x cosine distance
                    let mut f_dist = query.heap.a_res[*i_cur].f_dist;
                    if *b_cos_quantized {
                        f_dist /= 2.0;
                    }
                    return Ok(Value::Real(f_dist));
                }
                CsrMode::Rows {
                    rows,
                    pos,
                    b_sql_nn: true,
                } => {
                    return Ok(rows[*pos].last().cloned().unwrap_or(Value::Null));
                }
                _ => match self.distance_stats(ctx)? {
                    Some(s) => return Ok(Value::Text(s)),
                    None => return Ok(Value::Null),
                },
            }
        }
        if i_col == VEC1_COLUMN_VECTOR {
            return Ok(match self.get_vector(ctx)? {
                Some(bytes) => Value::Blob(bytes),
                None => Value::Null,
            });
        }
        if i_col > VEC1_COLUMN_VECTOR {
            self.seek_current_row(ctx)?;
            if let Some(row) = self.current_base_row() {
                return Ok(row.get(col_idx - 2).cloned().unwrap_or(Value::Null));
            }
        }
        Ok(Value::Null)
    }

    fn rowid(&self) -> Result<i64> {
        match &self.mode {
            CsrMode::Indexed { query, i_cur, .. } => Ok(query.heap.a_res[*i_cur].i_rowid),
            CsrMode::Rows { rows, pos, .. } => Ok(rows[*pos].first().map_or(0, value_int64)),
            CsrMode::Eof => Ok(0),
        }
    }
}

// ============================================================================
// `vec1cat` Eponymous Virtual Table (`vec1.c:12735-13008`)
// ============================================================================

const VEC1CAT_SCHEMA: &str = "CREATE TABLE vec1cat(database, name, model, qprofile)";

pub struct Vec1CatModule {
    list: Arc<Mutex<Vec1TabList>>,
}

impl Vec1CatModule {
    pub fn new(list: Arc<Mutex<Vec1TabList>>) -> Self {
        Self { list }
    }
}

impl VirtualTableModule for Vec1CatModule {
    fn name(&self) -> &str {
        "vec1cat"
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
            "CREATE VIRTUAL TABLE is not supported for vec1cat",
        ))
    }

    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        _args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        ctx.declare_vtab(VEC1CAT_SCHEMA)?;
        let _g = charge_bytes(std::mem::size_of::<Vec1CatVtab>())?;
        Ok(Box::new(Vec1CatVtab {
            list: Arc::clone(&self.list),
        }))
    }
}

struct Vec1CatVtab {
    list: Arc<Mutex<Vec1TabList>>,
}

impl VirtualTable for Vec1CatVtab {
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        info.estimated_cost = 10.0;
        info.estimated_rows = 10;
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        let _g = charge_bytes(std::mem::size_of::<Vec1CatCsr>())?;
        Ok(Box::new(Vec1CatCsr {
            list: Arc::clone(&self.list),
            tables: Vec::new(),
            pos: 0,
        }))
    }
}

struct Vec1CatCsr {
    list: Arc<Mutex<Vec1TabList>>,
    tables: Vec<Arc<Mutex<Vec1TabInner>>>,
    pos: usize,
}

impl VirtualCursor for Vec1CatCsr {
    fn set_lazy(&mut self, _lazy: bool) -> bool {
        true
    }

    /// `vec1catFilterMethod` (`vec1.c:12809`).
    fn filter(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        _idx_num: i32,
        _idx_str: Option<&str>,
        _args: &[Value],
    ) -> Result<()> {
        let db_rows = ctx.query_sql("SELECT name FROM pragma_database_list", &[])?;
        for row in db_rows {
            let z_db = row.first().map(Value::to_text_lossy).unwrap_or_default();
            let db_q = sql_q(&z_db);
            let sql2 = format!(
                "WITH tables(name) AS (\
                   SELECT name FROM {db_q}.sqlite_schema \
                   WHERE sql LIKE 'CREATE%VIRTUAL%USING%vec1%'\
                 ) \
                 SELECT * FROM tables CROSS JOIN pragma_table_info(tables.name, {db_q})"
            );
            let _ = ctx.query_sql(&sql2, &[])?;
        }
        let guard = self
            .list
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.tables = guard.tables.iter().map(|(_, t)| Arc::clone(t)).collect();
        self.pos = 0;
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.pos += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.pos >= self.tables.len()
    }

    fn column(&self, col_idx: usize) -> Result<Value> {
        let tab = &self.tables[self.pos];
        let inner = tab
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match col_idx {
            0 => Ok(Value::Text(inner.z_db.clone())),
            1 => Ok(Value::Text(inner.z_name.clone())),
            _ => Ok(Value::Null),
        }
    }

    /// `vec1catColumnMethod` (`vec1.c:12879`).
    fn column_ctx(&mut self, ctx: &mut dyn VTabHostContext, col_idx: usize) -> Result<Value> {
        let tab = Arc::clone(&self.tables[self.pos]);
        match col_idx {
            0 => {
                let inner = tab
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                Ok(Value::Text(inner.z_db.clone()))
            }
            1 => {
                let inner = tab
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                Ok(Value::Text(inner.z_name.clone()))
            }
            2 => {
                let (z_db, z_name) = {
                    let inner = tab
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    (inner.z_db.clone(), inner.z_name.clone())
                };
                ctx.with_table(&z_db, &z_name, &mut |tctx| {
                    let mut inner = tab
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    inner.load_config(tctx)
                })?;
                let inner = tab
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let hdr = &inner.mod_data.hdr;
                let z_dist = if hdr.e_distance == VEC1_DISTANCE_L2 {
                    "l2"
                } else {
                    "cos"
                };
                let json = if hdr.n_codebook == 0 && hdr.n_bucket == 0 {
                    let idx_name = if (hdr.flags & VEC1_MODEL_INDEX) != 0 {
                        "flat"
                    } else {
                        "none"
                    };
                    format!("{{\"index\": \"{idx_name}\", \"distance\": \"{z_dist}\"}}")
                } else {
                    let z_quant = if hdr.n_codebook > 0 {
                        if (hdr.flags & VEC1_MODEL_BITQUANT) != 0 {
                            "bq"
                        } else if (hdr.flags & VEC1_MODEL_ROTATE) != 0 {
                            "opq"
                        } else {
                            "pq"
                        }
                    } else {
                        "none"
                    };
                    let residual = if (hdr.flags & VEC1_MODEL_RESIDUAL) != 0 {
                        "true"
                    } else {
                        "false"
                    };
                    let wht = if (hdr.flags & VEC1_MODEL_WHT) != 0 {
                        "true"
                    } else {
                        "false"
                    };
                    format!(
                        "{{\"index\": \"trained\", \"distance\": \"{z_dist}\", \"nbucket\": {}, \"quantizer\": \"{z_quant}\", \"codesize\": {}, \"residual\": {residual}, \"wht\": {wht}}}",
                        hdr.n_bucket, hdr.n_codebook
                    )
                };
                let _g = charge_bytes(json.len() + 1)?;
                Ok(Value::Text(json))
            }
            _ => {
                const NAMES: [&str; VEC1_QINSTR_NCOUNTER] = [
                    "total",
                    "init",
                    "coarse",
                    "idxread",
                    "metaread",
                    "metascan",
                    "lut",
                    "pqscan",
                    "finalsort",
                ];
                let inner = tab
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut out = String::from("{");
                for (ii, name) in NAMES.iter().enumerate() {
                    if ii > 0 {
                        out.push(',');
                    }
                    out.push_str(&format!(
                        "\n  \"{name}\": {{\"cnt\": {}, \"cycle\": {}}}",
                        inner.a_count[ii], inner.a_cycle[ii]
                    ));
                }
                out.push_str("\n}");
                let _g = charge_bytes(out.len() + 1)?;
                Ok(Value::Text(out))
            }
        }
    }

    fn rowid(&self) -> Result<i64> {
        Ok((self.pos + 1) as i64)
    }
}
