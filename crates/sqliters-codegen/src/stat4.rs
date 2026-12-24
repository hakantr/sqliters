//! `SQLITE_ENABLE_STAT4` query planner support:
//! - Probe extraction & constant scalar function evaluation (`sqlite/src/vdbemem.c:1688-2287`)
//! - `whereKeyStats`, `whereRangeSkipScanEst`, `whereRangeScanEst`, `whereEqualScanEst`,
//!   `whereInScanEst` (`sqlite/src/where.c:1810-2460`)

use std::cmp::Ordering;

use sqliters_types::record::serial_type_len;
use sqliters_types::varint::get_varint;
use sqliters_types::{Collation, TextEncoding, Value};

use crate::build_tab::apply_affinity;
use crate::consts::*;
use crate::expr::{sqlite3_expr_skip_collate, sqlite3_expr_vector_size, sqlite3_vector_field_subexpr};
use crate::schema::sqlite3_index_column_affinity;
use crate::select::sqlite3_log_est;
use crate::sqliteint::*;
use crate::tk::*;
use crate::vtab::SQLITE_NOTFOUND;
use crate::where_::sqlite3_log_est_to_int;
use crate::whereint::*;

/// Unpacked probe vector for comparing against `Index.a_sample[]` (`UnpackedRecord` in
/// `vdbemem.c:1691`, `where.c:1814`).
#[derive(Debug, Clone)]
pub struct Stat4Probe {
    /// Values for each index column (`0..n_col`); slots `0..n_field` are valid.
    pub a_mem: Vec<Value>,
    /// Number of active prefix fields (`pRec->nField`).
    pub n_field: usize,
}

fn db_text_encoding(enc: u8) -> TextEncoding {
    match enc {
        2 => TextEncoding::Utf16Le,
        3 => TextEncoding::Utf16Be,
        _ => TextEncoding::Utf8,
    }
}

/// Decode a single field of a SQLite record given its serial type and raw payload slice.
fn decode_serial_field(data: &[u8], serial_type: u64, enc: TextEncoding) -> Value {
    match serial_type {
        0 | 10 | 11 => Value::Null,
        1..=6 => {
            let len = serial_type_len(serial_type).unwrap_or(0);
            if data.len() < len {
                return Value::Null;
            }
            let mut v: i64 = if data[0] & 0x80 != 0 { -1 } else { 0 };
            for &b in &data[..len] {
                v = (v << 8) | i64::from(b);
            }
            Value::Integer(v)
        }
        7 => {
            if data.len() < 8 {
                return Value::Null;
            }
            let bits = u64::from_be_bytes([
                data[0], data[1], data[2], data[3], data[4], data[5], data[6], data[7],
            ]);
            let f = f64::from_bits(bits);
            if f.is_nan() {
                Value::Null
            } else {
                Value::Real(f)
            }
        }
        8 => Value::Integer(0),
        9 => Value::Integer(1),
        t if t >= 12 => {
            let len = ((t - 12) / 2) as usize;
            let slice = &data[..len.min(data.len())];
            if t & 1 == 0 {
                Value::Blob(slice.to_vec())
            } else {
                match enc {
                    TextEncoding::Utf8 => match std::str::from_utf8(slice) {
                        Ok(s) => Value::Text(s.to_owned()),
                        Err(_) => Value::RawText(slice.to_vec()),
                    },
                    TextEncoding::Utf16Le => {
                        let units: Vec<u16> = slice
                            .chunks_exact(2)
                            .map(|c| u16::from_le_bytes([c[0], c[1]]))
                            .collect();
                        Value::Text(String::from_utf16_lossy(&units))
                    }
                    TextEncoding::Utf16Be => {
                        let units: Vec<u16> = slice
                            .chunks_exact(2)
                            .map(|c| u16::from_be_bytes([c[0], c[1]]))
                            .collect();
                        Value::Text(String::from_utf16_lossy(&units))
                    }
                }
            }
        }
        _ => Value::Null,
    }
}

/// `sqlite3Stat4Column(db, pRec, nRec, iCol, ppVal)` (`sqlite/src/vdbemem.c:2229-2268`):
/// extract column `i_col` from raw SQLite record `rec`. Returns `Err(SQLITE_CORRUPT)` if the
/// record is malformed/truncated.
pub fn sqlite3_stat4_column(rec: &[u8], i_col: usize, enc: u8) -> Result<Value, i32> {
    let Ok((n_hdr_u64, mut i_hdr)) = get_varint(rec) else {
        return Err(SQLITE_CORRUPT);
    };
    let n_hdr = n_hdr_u64 as usize;
    if n_hdr > rec.len() || i_hdr >= n_hdr {
        return Err(SQLITE_CORRUPT);
    }
    let mut i_field = n_hdr;
    let mut t: u64 = 0;
    let mut sz_field: usize = 0;
    for _ in 0..=i_col {
        let Ok((st, n)) = get_varint(&rec[i_hdr..]) else {
            return Err(SQLITE_CORRUPT);
        };
        t = st;
        i_hdr += n;
        if i_hdr > n_hdr {
            return Err(SQLITE_CORRUPT);
        }
        sz_field = serial_type_len(t).map_err(|_| SQLITE_CORRUPT)?;
        i_field = match i_field.checked_add(sz_field) {
            Some(v) => v,
            None => return Err(SQLITE_CORRUPT),
        };
    }
    if i_field > rec.len() {
        return Err(SQLITE_CORRUPT);
    }
    let field_slice = &rec[i_field - sz_field..i_field];
    Ok(decode_serial_field(field_slice, t, db_text_encoding(enc)))
}

/// SQLite `sqlite3MemCompare(a, b, pColl)` semantics for STAT4 sample/probe comparison.
pub fn stat4_mem_compare(p: &Parse, a: &Value, b: &Value, coll_name: &str) -> i32 {
    fn rank(v: &Value) -> u8 {
        match v {
            Value::Null => 0,
            Value::Integer(_) | Value::Real(_) => 1,
            Value::Text(_) | Value::RawText(_) => 2,
            Value::Blob(_) => 3,
        }
    }
    let ra = rank(a);
    let rb = rank(b);
    if ra != rb {
        return if ra < rb { -1 } else { 1 };
    }
    match (a, b) {
        (Value::Null, Value::Null) => 0,
        (Value::Integer(_) | Value::Real(_), Value::Integer(_) | Value::Real(_)) => {
            match a.cmp_sqlite_with_encoding(b, Collation::Binary, db_text_encoding(p.db.enc)) {
                Ordering::Less => -1,
                Ordering::Equal => 0,
                Ordering::Greater => 1,
            }
        }
        (Value::Text(_) | Value::RawText(_), Value::Text(_) | Value::RawText(_)) => {
            let ab = match a {
                Value::Text(s) => s.as_bytes(),
                Value::RawText(b) => b.as_slice(),
                _ => &[],
            };
            let bb = match b {
                Value::Text(s) => s.as_bytes(),
                Value::RawText(b) => b.as_slice(),
                _ => &[],
            };
            p.db.host.stat4_compare_coll(coll_name, ab, bb)
        }
        (Value::Blob(ab), Value::Blob(bb)) => match ab.cmp(bb) {
            Ordering::Less => -1,
            Ordering::Equal => 0,
            Ordering::Greater => 1,
        },
        _ => 0,
    }
}

/// `sqlite3VdbeRecordCompare(nKey1, pKey1, pPKey2)` for comparing a STAT4 sample record
/// against a `Stat4Probe` prefix of `n_field` columns (`default_rc == 0`).
fn stat4_record_compare(
    p: &Parse,
    idx: IndexId,
    sample_rec: &[u8],
    probe: &Stat4Probe,
    n_field: usize,
) -> i32 {
    let Ok((n_hdr_u64, mut i_hdr)) = get_varint(sample_rec) else {
        return 0;
    };
    let n_hdr = (n_hdr_u64 as usize).min(sample_rec.len());
    if i_hdr >= n_hdr {
        return 0;
    }
    let mut i_field = n_hdr;
    let enc = db_text_encoding(p.db.enc);
    let ix = p.idx(idx);

    for i in 0..n_field {
        let sample_val = if i_hdr < n_hdr {
            if let Ok((st, n)) = get_varint(&sample_rec[i_hdr..n_hdr]) {
                i_hdr += n;
                let sz = serial_type_len(st).unwrap_or(0);
                let end = i_field.saturating_add(sz);
                let val = if end <= sample_rec.len() {
                    decode_serial_field(&sample_rec[i_field..end], st, enc)
                } else {
                    Value::Null
                };
                i_field = end;
                val
            } else {
                Value::Null
            }
        } else {
            Value::Null
        };

        let probe_val = probe.a_mem.get(i).unwrap_or(&Value::Null);
        let coll = ix.az_coll.get(i).map_or("BINARY", String::as_str);
        let mut cmp = stat4_mem_compare(p, &sample_val, probe_val, coll);
        if cmp != 0 {
            if ix.a_sort_order.get(i).copied().unwrap_or(0) != 0 {
                cmp = -cmp;
            }
            return cmp;
        }
    }
    0
}

/// `valueFromFunction(db, p, enc, aff, ppVal, pCtx)` (`sqlite/src/vdbemem.c:1750-1837`).
fn value_from_function(p: &mut Parse, e: ExprId, aff: u8) -> Result<Option<Value>, i32> {
    let list = p.e(e).x_list();
    let n_val = if list.nn() { p.l(list).n_expr() } else { 0 };
    let z_name = p.e(e).tok().to_owned();
    let Some(func) = crate::callback::sqlite3_find_function(p, &z_name, n_val, 0) else {
        return Ok(None);
    };
    if func.x_finalize {
        return Ok(None);
    }
    if (func.func_flags & (SQLITE_FUNC_CONSTANT | SQLITE_FUNC_SLOCHNG)) == 0
        || (func.func_flags & (SQLITE_FUNC_NEEDCOLL | SQLITE_FUNC_RUNONLY)) != 0
    {
        return Ok(None);
    }
    let mut args = Vec::with_capacity(n_val as usize);
    if list.nn() {
        for i in 0..n_val as usize {
            let arg_e = p.l(list).a[i].p_expr;
            match sqlite3_stat4_value_from_expr(p, arg_e, aff)? {
                Some(v) => args.push(v),
                None => return Ok(None),
            }
        }
    }
    match p.db.host.stat4_eval_function(&z_name, &args) {
        Ok(Some(v)) => {
            let v = apply_affinity(v, aff);
            let limit = p.db.a_limit[SQLITE_LIMIT_LENGTH as usize] as usize;
            let too_big = match &v {
                Value::Text(s) => s.len() > limit,
                Value::RawText(b) | Value::Blob(b) => b.len() > limit,
                _ => false,
            };
            if too_big {
                p.n_err += 1;
                p.rc = SQLITE_TOOBIG;
                return Err(SQLITE_TOOBIG);
            }
            Ok(Some(v))
        }
        Ok(None) => Ok(None),
        Err((rc, msg)) => {
            p.error_msgf("%s", &sqliters_vdbe::pf![msg]);
            p.rc = rc;
            Err(rc)
        }
    }
}

/// `valueFromExpr` with STAT4 `pCtx != 0` support (`vdbemem.c:1853-2016`), including
/// `TK_FUNCTION` evaluation and `TK_CAST` / `TK_UMINUS` / literals.
fn stat4_value_from_expr_inner(p: &mut Parse, mut e: ExprId, affinity: u8) -> Result<Option<Value>, i32> {
    let mut op = p.e(e).op;
    while op == TK_UPLUS || op == TK_SPAN {
        e = p.e(e).p_left;
        op = p.e(e).op;
    }
    if op == TK_REGISTER {
        op = p.e(e).op2;
    }

    if op == TK_CAST {
        let z_type = p.e(e).tok().to_owned();
        let left = p.e(e).p_left;
        let Some(v) = stat4_value_from_expr_inner(p, left, SQLITE_AFF_BLOB)? else {
            return Ok(None);
        };
        let enc = db_text_encoding(p.db.enc);
        let v = sqliters_vdbe::eval_cast_with_encoding(v, &z_type, enc);
        return Ok(Some(apply_affinity(v, affinity)));
    }

    if op == TK_FUNCTION {
        return value_from_function(p, e, affinity);
    }

    if op == TK_UMINUS {
        let left = p.e(e).p_left;
        let lop = p.e(left).op;
        let is_lit = (lop == TK_INTEGER || lop == TK_FLOAT)
            && (p.e(left).has(EP_IntValue) || {
                let t = p.e(left).tok().as_bytes();
                !(t.len() >= 2 && t[0] == b'0' && (t[1] & !0x20) == b'X')
            });
        if !is_lit {
            let Some(v) = stat4_value_from_expr_inner(p, left, affinity)? else {
                return Ok(None);
            };
            let v = match sqliters_vdbe::eval_cast(v, "NUMERIC") {
                Value::Real(r) => Value::real(-r),
                Value::Integer(i) if i == i64::MIN => Value::real(-(i64::MIN as f64)),
                Value::Integer(i) => Value::Integer(-i),
                other => other,
            };
            return Ok(Some(apply_affinity(v, affinity)));
        }
    }

    // Literals (`TK_STRING`, `TK_FLOAT`, `TK_INTEGER`, `TK_NULL`, `TK_BLOB`, `TK_TRUEFALSE`)
    Ok(crate::build_tab::sqlite3_value_from_expr(p, e, affinity))
}

/// `stat4ValueFromExpr` / `sqlite3Stat4ValueFromExpr` (`sqlite/src/vdbemem.c:2089-2126`).
pub fn sqlite3_stat4_value_from_expr(
    p: &mut Parse,
    expr: ExprId,
    affinity: u8,
) -> Result<Option<Value>, i32> {
    let e = if expr.nn() { sqlite3_expr_skip_collate(p, expr) } else { ExprId::NULL };
    if e.is_null() {
        return Ok(Some(Value::Null));
    }
    if p.e(e).op == TK_VARIABLE && (p.db.flags & SQLITE_EnableQPSG) == 0 {
        let i_bind_var = p.e(e).i_column as i32;
        p.reprepare_on_bind(i_bind_var, 0);
        if i_bind_var >= 1 {
            if let Some(v) = p.db.host.stat4_bound_value(i_bind_var as usize) {
                return Ok(Some(apply_affinity(v, affinity)));
            }
        }
        return Ok(None);
    }
    stat4_value_from_expr_inner(p, e, affinity)
}

/// `sqlite3Stat4ProbeSetValue` (`sqlite/src/vdbemem.c:2169-2201`): populate up to `n_elem`
/// fields of `*probe` starting at `i_val` from `expr` (or SQL `NULL` when `expr.is_null()`).
/// Returns `(rc, n_extract)`.
pub fn sqlite3_stat4_probe_set_value(
    p: &mut Parse,
    idx: IndexId,
    probe: &mut Option<Stat4Probe>,
    expr: ExprId,
    n_elem: i32,
    i_val: usize,
) -> (i32, i32) {
    let mut n_extract = 0i32;
    if expr.is_null() || p.e(expr).op != TK_SELECT {
        let n_col = p.idx(idx).n_column as usize;
        for i in 0..n_elem {
            let elem = if expr.nn() { sqlite3_vector_field_subexpr(p, expr, i) } else { ExprId::NULL };
            let col_pos = i_val + i as usize;
            if col_pos >= n_col {
                break;
            }
            let aff = sqlite3_index_column_affinity(p, idx, col_pos as i32);
            match sqlite3_stat4_value_from_expr(p, elem, aff) {
                Ok(Some(val)) => {
                    // Verify collations for index as C's sqlite3KeyInfoOfIndex does in valueNew
                    if probe.is_none() {
                        if crate::schema::sqlite3_key_info_of_index(p, idx).is_none() {
                            return (if p.rc != 0 { p.rc } else { SQLITE_ERROR }, n_extract);
                        }
                        *probe = Some(Stat4Probe {
                            a_mem: vec![Value::Null; n_col],
                            n_field: 0,
                        });
                    }
                    if let Some(rec) = probe.as_mut() {
                        rec.n_field = col_pos + 1;
                        rec.a_mem[col_pos] = val;
                    }
                    n_extract += 1;
                }
                Ok(None) => break,
                Err(rc) => return (rc, n_extract),
            }
        }
    }
    (SQLITE_OK, n_extract)
}

/// `whereKeyStats(pParse, pIdx, pRec, roundUp, aStat)` (`sqlite/src/where.c:1810-1995`).
/// Writes `[nLt, nEq]` into `a_stat` and returns the sample index `i`.
pub fn where_key_stats(
    p: &Parse,
    idx: IndexId,
    probe: &mut Stat4Probe,
    round_up: bool,
    a_stat: &mut [u64; 2],
) -> usize {
    let ix = p.idx(idx);
    let tab = ix.p_table;
    let a_sample = &ix.a_sample;
    let n_sample = a_sample.len();
    debug_assert!(n_sample > 0 && probe.n_field > 0);

    let max_field = if !p.tab(tab).has_rowid() && ix.is_primary_key() {
        ix.n_key_col as usize
    } else {
        ix.n_column as usize
    };
    let n_field = probe.n_field.min(max_field);
    let mut i_col = 0usize;
    let mut i_sample = n_sample * n_field;
    let mut i_min = 0usize;
    let mut res: i32;
    let mut i_lower: u64 = 0;

    loop {
        let i_test = (i_min + i_sample) / 2;
        let i_samp = i_test / n_field;
        let n = if i_samp > 0 {
            let mut n = (i_test % n_field) + 1;
            while n < n_field {
                if a_sample[i_samp - 1].an_lt[n - 1] != a_sample[i_samp].an_lt[n - 1] {
                    break;
                }
                n += 1;
            }
            n
        } else {
            i_test + 1
        };

        probe.n_field = n;
        res = stat4_record_compare(p, idx, &a_sample[i_samp].p, probe, n);
        if res < 0 {
            i_lower = a_sample[i_samp].an_lt[n - 1].wrapping_add(a_sample[i_samp].an_eq[n - 1]);
            i_min = i_test + 1;
        } else if res == 0 && n < n_field {
            i_lower = a_sample[i_samp].an_lt[n - 1];
            i_min = i_test + 1;
            res = -1;
        } else {
            i_sample = i_test;
            i_col = n - 1;
        }
        if res == 0 || i_min >= i_sample {
            break;
        }
    }

    let i = i_sample / n_field;
    if res == 0 {
        a_stat[0] = a_sample[i].an_lt[i_col];
        a_stat[1] = a_sample[i].an_eq[i_col];
    } else {
        let i_upper = if i >= n_sample {
            ix.n_row_est0
        } else {
            a_sample[i].an_lt[i_col]
        };
        let mut i_gap = i_upper.saturating_sub(i_lower);
        i_gap = if round_up {
            (i_gap.saturating_mul(2)) / 3
        } else {
            i_gap / 3
        };
        a_stat[0] = i_lower.wrapping_add(i_gap);
        a_stat[1] = ix.a_avg_eq.get(n_field - 1).copied().unwrap_or(1);
    }

    probe.n_field = n_field;
    i
}

/// `whereRangeSkipScanEst(pParse, pLower, pUpper, pLoop, pbDone)` (`sqlite/src/where.c:2071-2142`).
fn where_range_skip_scan_est(
    p: &mut Parse,
    lower: Option<&WhereTerm>,
    upper: Option<&WhereTerm>,
    l: &mut WhereLoop,
) -> (i32, bool) {
    let idx = l.p_index;
    let n_eq = l.n_eq as usize;
    let n_sample = p.idx(idx).a_sample.len() as i32;
    let mut n_lower: i32 = -1;
    let mut n_upper: i32 = n_sample + 1;
    let aff = sqlite3_index_column_affinity(p, idx, n_eq as i32);
    let coll_name = p.idx(idx).az_coll[n_eq].clone();
    // Ensure collation sequence is located (may set error if missing)
    let _ = crate::callback::sqlite3_locate_coll_seq(p, &coll_name);

    let mut p1: Option<Value> = None;
    let mut p2: Option<Value> = None;
    if let Some(lo) = lower {
        let rhs = p.e(lo.p_expr).p_right;
        match sqlite3_stat4_value_from_expr(p, rhs, aff) {
            Ok(v) => p1 = v,
            Err(rc) => return (rc, false),
        }
        n_lower = 0;
    }
    if let Some(up) = upper {
        let rhs = p.e(up.p_expr).p_right;
        match sqlite3_stat4_value_from_expr(p, rhs, aff) {
            Ok(v) => p2 = v,
            Err(rc) => return (rc, false),
        }
        n_upper = if p2.is_some() { 0 } else { n_sample };
    }

    if p1.is_some() || p2.is_some() {
        let enc = p.db.enc;
        for i in 0..(n_sample as usize) {
            let val = match sqlite3_stat4_column(&p.idx(idx).a_sample[i].p, n_eq, enc) {
                Ok(v) => v,
                Err(rc) => return (rc, false),
            };
            if let Some(ref v1) = p1 {
                if stat4_mem_compare(p, v1, &val, &coll_name) >= 0 {
                    n_lower += 1;
                }
            }
            if let Some(ref v2) = p2 {
                if stat4_mem_compare(p, v2, &val, &coll_name) >= 0 {
                    n_upper += 1;
                }
            }
        }
        let mut n_diff = n_upper - n_lower;
        if n_diff <= 0 {
            n_diff = 1;
        }
        if n_diff != 1 || upper.is_none() || lower.is_none() {
            let n_adjust = sqlite3_log_est(n_sample as u64) - sqlite3_log_est(n_diff as u64);
            l.n_out -= n_adjust;
            return (SQLITE_OK, true);
        }
    }
    (SQLITE_OK, false)
}

/// STAT4 portion of `whereRangeScanEst` (`sqlite/src/where.c:2192-2315`).
/// Returns `(rc, done, updated_n_out, remaining_lower, remaining_upper)`.
#[allow(clippy::too_many_arguments)]
pub fn where_range_scan_est_stat4<'a>(
    p: &mut Parse,
    b: &mut WhereLoopBuilder,
    mut lower: Option<&'a WhereTerm>,
    mut upper: Option<&'a WhereTerm>,
    l: &mut WhereLoop,
) -> (i32, bool, i32, Option<&'a WhereTerm>, Option<&'a WhereTerm>) {
    let mut rc = SQLITE_OK;
    let mut n_out = l.n_out as i32;
    let idx = l.p_index;
    let n_eq = l.n_eq as usize;

    if !p.idx(idx).a_sample.is_empty()
        && n_eq < p.idx(idx).n_sample_col
        && p.db.optimization_enabled(SQLITE_Stat4)
    {
        if n_eq == b.n_rec_valid {
            let mut p_rec = b.p_rec.take();
            let mut a = [0u64; 2];
            let mut n_btm = l.n_btm as i32;
            let mut n_top = l.n_top as i32;

            let mut i_lwr_idx: isize = -2;
            let mut i_upr_idx: isize = -1;

            if let Some(rec) = p_rec.as_mut() {
                rec.n_field = b.n_rec_valid;
            }
            let (mut i_lower, mut i_upper) = if n_eq == 0 {
                (0u64, p.idx(idx).n_row_est0)
            } else if let Some(rec) = p_rec.as_mut() {
                where_key_stats(p, idx, rec, false, &mut a);
                (a[0], a[0].wrapping_add(a[1]))
            } else {
                (0u64, p.idx(idx).n_row_est0)
            };

            if p.idx(idx).a_sort_order[n_eq] != 0 {
                std::mem::swap(&mut lower, &mut upper);
                std::mem::swap(&mut n_btm, &mut n_top);
            }

            if let Some(lo) = lower {
                let expr = p.e(lo.p_expr).p_right;
                let (sub_rc, n) = sqlite3_stat4_probe_set_value(p, idx, &mut p_rec, expr, n_btm, n_eq);
                rc = sub_rc;
                if rc == SQLITE_OK && n > 0 {
                    let mask = if sqlite3_expr_vector_size(p, expr) > n {
                        WO_LE | WO_LT
                    } else {
                        WO_GT | WO_LE
                    };
                    if let Some(rec) = p_rec.as_mut() {
                        i_lwr_idx = where_key_stats(p, idx, rec, false, &mut a) as isize;
                        let i_new = a[0].wrapping_add(if (lo.e_operator & mask) != 0 { a[1] } else { 0 });
                        if i_new > i_lower {
                            i_lower = i_new;
                        }
                        n_out -= 1;
                        lower = None;
                    }
                }
            }

            if rc == SQLITE_OK
                && let Some(up) = upper
            {
                let expr = p.e(up.p_expr).p_right;
                let (sub_rc, n) = sqlite3_stat4_probe_set_value(p, idx, &mut p_rec, expr, n_top, n_eq);
                rc = sub_rc;
                if rc == SQLITE_OK && n > 0 {
                    let mask = if sqlite3_expr_vector_size(p, expr) > n {
                        WO_LE | WO_LT
                    } else {
                        WO_GT | WO_LE
                    };
                    if let Some(rec) = p_rec.as_mut() {
                        i_upr_idx = where_key_stats(p, idx, rec, true, &mut a) as isize;
                        let i_new = a[0].wrapping_add(if (up.e_operator & mask) != 0 { a[1] } else { 0 });
                        if i_new < i_upper {
                            i_upper = i_new;
                        }
                        n_out -= 1;
                        upper = None;
                    }
                }
            }

            b.p_rec = p_rec;
            if rc == SQLITE_OK {
                let n_new = if i_upper > i_lower {
                    let mut nn = sqlite3_log_est(i_upper - i_lower) as i32;
                    if i_lwr_idx == i_upr_idx {
                        nn -= sqliters_types::tuning(20, 2);
                    }
                    nn
                } else {
                    10
                };
                if n_new < n_out {
                    n_out = n_new;
                }
            }
        } else {
            let (sub_rc, b_done) = where_range_skip_scan_est(p, lower, upper, l);
            return (sub_rc, b_done, l.n_out as i32, lower, upper);
        }
    }
    (rc, false, n_out, lower, upper)
}

/// `whereEqualScanEst(pParse, pBuilder, pExpr, pnRow)` (`sqlite/src/where.c:2365-2411`).
/// Returns `(rc, n_row)`.
pub fn where_equal_scan_est(p: &mut Parse, b: &mut WhereLoopBuilder, expr: ExprId) -> (i32, u64) {
    let idx = b.p_new.p_index;
    let n_eq = b.p_new.n_eq as usize;
    debug_assert!(n_eq >= 1);

    if b.n_rec_valid < n_eq - 1 {
        return (SQLITE_NOTFOUND, 0);
    }
    if n_eq >= p.idx(idx).n_column as usize {
        return (SQLITE_OK, 1);
    }

    let mut p_rec = b.p_rec.take();
    let (rc, b_ok) = sqlite3_stat4_probe_set_value(p, idx, &mut p_rec, expr, 1, n_eq - 1);
    b.p_rec = p_rec;
    if rc != SQLITE_OK {
        return (rc, 0);
    }
    if b_ok == 0 {
        return (SQLITE_NOTFOUND, 0);
    }
    b.n_rec_valid = n_eq;

    let mut a = [0u64; 2];
    if let Some(rec) = b.p_rec.as_mut() {
        where_key_stats(p, idx, rec, false, &mut a);
    }
    (SQLITE_OK, a[1])
}

/// `whereInScanEst(pParse, pBuilder, pList, pnRow)` (`sqlite/src/where.c:2427-2460`).
/// Returns `(rc, n_row)`.
pub fn where_in_scan_est(p: &mut Parse, b: &mut WhereLoopBuilder, list: ExprListId) -> (i32, u64) {
    let idx = b.p_new.p_index;
    let n_row0 = sqlite3_log_est_to_int(p.idx(idx).ai_row_log_est[0]) as u64;
    let saved_n_rec_valid = b.n_rec_valid;
    let mut n_row_est: u64 = 0;
    let n_expr = p.l(list).a.len();

    for i in 0..n_expr {
        let item_expr = p.l(list).a[i].p_expr;
        let (rc, n_est) = where_equal_scan_est(p, b, item_expr);
        b.n_rec_valid = saved_n_rec_valid;
        if rc != SQLITE_OK {
            return (rc, 0);
        }
        n_row_est = n_row_est.saturating_add(n_est);
    }
    if n_row_est > n_row0 {
        n_row_est = n_row0;
    }
    (SQLITE_OK, n_row_est)
}
