//! Varints, position lists and doclists of `ext/fts3/fts3.c` (lines 19-130, 1190-1650).
//!
//! FTS3 doclists are byte strings. A C `char *` into such a string is a `(buffer, offset)`
//! pair here; reading past the end of a buffer yields 0, as the zero padding of the C
//! buffers (`FTS3_BUFFER_PADDING`, `FTS3_NODE_PADDING`) does.
#![forbid(unsafe_code)]

pub(crate) const FTS3_VARINT_MAX: usize = 10;
pub(crate) const POS_COLUMN: u8 = 1;
pub(crate) const POS_END: u8 = 0;
pub(crate) const POSITION_LIST_END: i64 = i64::MAX;

/// `a[i]`, 0 past the end.
#[inline]
pub(crate) fn b(a: &[u8], i: usize) -> u8 {
    a.get(i).copied().unwrap_or(0)
}

/// `sqlite3Fts3PutVarint` (fts3.c:19): appends the varint, returns its length.
pub(crate) fn put_varint(out: &mut Vec<u8>, v: i64) -> usize {
    let mut vu = v as u64;
    let mut n = 0;
    loop {
        let byte = ((vu & 0x7f) as u8) | 0x80;
        vu >>= 7;
        n += 1;
        if vu == 0 {
            out.push(byte & 0x7f);
            break;
        }
        out.push(byte);
    }
    n
}

/// `sqlite3Fts3GetVarintU` (fts3.c:36): the value and the number of bytes read.
pub(crate) fn get_varint_u(a: &[u8], pos: usize) -> (u64, usize) {
    let mut v: u64 = 0;
    let mut i = 0usize;
    let mut shift = 0u32;
    loop {
        let c = b(a, pos + i) as u64;
        i += 1;
        // the C reader stops after 9 bytes of payload at shift 63
        v = v.wrapping_add((c & 0x7f).wrapping_shl(shift));
        if c & 0x80 == 0 || shift >= 63 {
            break;
        }
        shift += 7;
    }
    (v, i)
}

/// `sqlite3Fts3GetVarint`.
pub(crate) fn get_varint(a: &[u8], pos: usize) -> (i64, usize) {
    let (v, n) = get_varint_u(a, pos);
    (v as i64, n)
}

/// `sqlite3Fts3GetVarint32` (fts3.c:77): at most 5 bytes.
pub(crate) fn get_varint32(a: &[u8], pos: usize) -> (i32, usize) {
    let mut v: u32 = 0;
    for i in 0..4 {
        let c = b(a, pos + i) as u32;
        v |= (c & 0x7f) << (7 * i);
        if c & 0x80 == 0 {
            return (v as i32, i + 1);
        }
    }
    let c = b(a, pos + 4) as u32;
    v |= (c & 0x07) << 28;
    (v as i32, 5)
}

/// `sqlite3Fts3VarintLen` (fts3.c:95).
pub(crate) fn varint_len(mut v: u64) -> usize {
    let mut i = 0;
    loop {
        i += 1;
        v >>= 7;
        if v == 0 {
            return i;
        }
    }
}

/// `fts3GetDeltaVarint` (fts3.c:122).
pub(crate) fn get_delta_varint(a: &[u8], p: &mut usize, val: &mut i64) {
    let (v, n) = get_varint(a, *p);
    *p += n;
    *val = (*val as u64).wrapping_add(v as u64) as i64;
}

/// `fts3PutDeltaVarint` (fts3.c:2097, trunk d829805): returns `Err(())` (`FTS_CORRUPT_VTAB`)
/// if the varint would exceed `max_end`.
pub(crate) fn put_delta_varint(out: &mut Vec<u8>, max_end: usize, prev: &mut i64, val: i64) -> Result<(), ()> {
    let diff = val.wrapping_sub(*prev);
    if diff >= 0 {
        if varint_len(diff as u64) > max_end.saturating_sub(out.len()) {
            return Err(());
        }
        put_varint(out, diff);
        *prev = val;
    }
    Ok(())
}

/// `fts3PoslistCopy` (fts3.c:1204): copies the list (with its 0x00 terminator) and
/// advances `*p` past it.
pub(crate) fn poslist_copy(out: Option<&mut Vec<u8>>, a: &[u8], p: &mut usize) {
    let mut end = *p;
    let mut c = 0u8;
    while b(a, end) | c != 0 {
        c = b(a, end) & 0x80;
        end += 1;
        if end > a.len() + FTS3_VARINT_MAX * 4 {
            break;
        }
    }
    end += 1;
    if let Some(out) = out {
        let lo = (*p).min(a.len());
        let hi = end.min(a.len());
        out.extend_from_slice(&a[lo..hi]);
        for _ in hi..end {
            out.push(0);
        }
    }
    *p = end;
}

/// `fts3ColumnlistCopy` (fts3.c:2184, trunk d829805).
pub(crate) fn columnlist_copy(out: Option<&mut Vec<u8>>, max_end: usize, a: &[u8], p: &mut usize) -> Result<(), ()> {
    let mut end = *p;
    let mut c = 0u8;
    while 0xFE & (b(a, end) | c) != 0 {
        c = b(a, end) & 0x80;
        end += 1;
        if end > a.len() + FTS3_VARINT_MAX * 4 {
            break;
        }
    }
    if let Some(out) = out {
        let n = end - *p;
        if n > max_end.saturating_sub(out.len()) {
            return Err(());
        }
        let lo = (*p).min(a.len());
        let hi = end.min(a.len());
        out.extend_from_slice(&a[lo..hi]);
        for _ in hi..end {
            out.push(0);
        }
    }
    *p = end;
    Ok(())
}

/// `fts3ReadNextPos` (fts3.c:1238).
fn read_next_pos(a: &[u8], p: &mut usize, i: &mut i64) {
    if b(a, *p) & 0xFE != 0 {
        let (v, n) = get_varint32(a, *p);
        *p += n;
        *i += v as i64;
        *i -= 2;
    } else {
        *i = POSITION_LIST_END;
    }
}

/// `fts3PutColNumber` (fts3.c:2259, trunk d829805).
fn put_col_number(out: &mut Vec<u8>, max_end: usize, i_col: i32) -> Result<usize, ()> {
    if i_col != 0 {
        let need = 1 + varint_len(i_col as u64);
        if need > max_end.saturating_sub(out.len()) {
            return Err(());
        }
        out.push(0x01);
        Ok(1 + put_varint(out, i_col as i64))
    } else {
        Ok(0)
    }
}

/// `fts3PoslistMerge` (fts3.c:2285, trunk d829805): `Err(())` is `FTS_CORRUPT_VTAB`.
pub(crate) fn poslist_merge(
    out: &mut Vec<u8>,
    max_end: usize,
    a1: &[u8],
    pp1: &mut usize,
    a2: &[u8],
    pp2: &mut usize,
) -> Result<(), ()> {
    let mut p1 = *pp1;
    let mut p2 = *pp2;
    let mut prev_col1 = 0i32;
    let mut prev_col2 = 0i32;
    while b(a1, p1) != 0 || b(a2, p2) != 0 {
        let col1: i32;
        let col2: i32;
        if b(a1, p1) == POS_COLUMN {
            let (c, _) = get_varint32(a1, p1 + 1);
            col1 = c;
            if col1 <= prev_col1 || col1 == 0x7fffffff {
                return Err(());
            }
        } else if b(a1, p1) == POS_END {
            col1 = 0x7fffffff;
        } else {
            col1 = 0;
        }
        if b(a2, p2) == POS_COLUMN {
            let (c, _) = get_varint32(a2, p2 + 1);
            col2 = c;
            if col2 <= prev_col2 || col2 == 0x7fffffff {
                return Err(());
            }
        } else if b(a2, p2) == POS_END {
            col2 = 0x7fffffff;
        } else {
            col2 = 0;
        }
        if col1 == col2 {
            let mut i1 = 0i64;
            let mut i2 = 0i64;
            let mut prev = 0i64;
            let n = put_col_number(out, max_end, col1)?;
            p1 += n;
            p2 += n;
            prev_col1 = col1;
            prev_col2 = col1;
            get_delta_varint(a1, &mut p1, &mut i1);
            get_delta_varint(a2, &mut p2, &mut i2);
            if i1 < 2 || i2 < 2 {
                break;
            }
            loop {
                let old1 = i1;
                let old2 = i2;
                put_delta_varint(out, max_end, &mut prev, if i1 < i2 { i1 } else { i2 })?;
                prev -= 2;
                if i1 == i2 {
                    read_next_pos(a1, &mut p1, &mut i1);
                    read_next_pos(a2, &mut p2, &mut i2);
                    if i1 <= old1 || i2 <= old2 {
                        return Err(());
                    }
                } else if i1 < i2 {
                    read_next_pos(a1, &mut p1, &mut i1);
                    if i1 <= old1 {
                        return Err(());
                    }
                } else {
                    read_next_pos(a2, &mut p2, &mut i2);
                    if i2 <= old2 {
                        return Err(());
                    }
                }
                if i1 == POSITION_LIST_END && i2 == POSITION_LIST_END {
                    break;
                }
            }
        } else if col1 < col2 {
            prev_col1 = col1;
            p1 += put_col_number(out, max_end, col1)?;
            columnlist_copy(Some(out), max_end, a1, &mut p1)?;
        } else {
            prev_col2 = col2;
            p2 += put_col_number(out, max_end, col2)?;
            columnlist_copy(Some(out), max_end, a2, &mut p2)?;
        }
    }
    if out.len() >= max_end {
        return Err(());
    }
    out.push(POS_END);
    *pp1 = p1 + 1;
    *pp2 = p2 + 1;
    Ok(())
}

#[inline]
fn posval_ok(x: i64) -> bool {
    (2..=0x7fffffffi64 + 2).contains(&x)
}

/// `fts3PoslistPhraseMerge` (fts3.c:2427, trunk d829805). Returns `Ok(true)` when something was
/// written, `Ok(false)` when empty, or `Err(())` (`FTS_CORRUPT_VTAB`) on output overflow.
#[allow(clippy::too_many_arguments)]
pub(crate) fn poslist_phrase_merge(
    out: &mut Vec<u8>,
    max_end: usize,
    n_token: i32,
    is_save_left: bool,
    is_exact: bool,
    a1: &[u8],
    pp1: &mut usize,
    a2: &[u8],
    pp2: &mut usize,
) -> Result<bool, ()> {
    let start_len = out.len();
    let mut p1 = *pp1;
    let mut p2 = *pp2;
    let mut col1 = 0i32;
    let mut col2 = 0i32;
    let n_token = n_token as i64;
    {
        if b(a1, p1) == POS_COLUMN {
            p1 += 1;
            let (c, n) = get_varint32(a1, p1);
            col1 = c;
            p1 += n;
            if col1 == 0 {
                return Ok(false);
            }
        }
        if b(a2, p2) == POS_COLUMN {
            p2 += 1;
            let (c, n) = get_varint32(a2, p2);
            col2 = c;
            p2 += n;
            if col2 == 0 {
                return Ok(false);
            }
        }
        loop {
            if col1 == col2 {
                let save_len = out.len();
                let mut save_valid = true;
                let mut prev = 0i64;
                let mut pos1 = 0i64;
                let mut pos2 = 0i64;
                if col1 != 0 {
                    if 1 + varint_len(col1 as u64) > max_end.saturating_sub(out.len()) {
                        return Err(());
                    }
                    out.push(POS_COLUMN);
                    put_varint(out, col1 as i64);
                }
                get_delta_varint(a1, &mut p1, &mut pos1);
                get_delta_varint(a2, &mut p2, &mut pos2);
                // fts3.c:2482 (trunk f06e0df): report FTS_CORRUPT_VTAB on out-of-range position
                if !posval_ok(pos1) || !posval_ok(pos2) {
                    return Err(());
                }
                pos1 -= 2;
                pos2 -= 2;
                loop {
                    if pos2 == pos1 + n_token
                        || (!is_exact && pos2 > pos1 && pos2 <= pos1 + n_token)
                    {
                        let save = if is_save_left { pos1 } else { pos2 };
                        put_delta_varint(out, max_end, &mut prev, save + 2)?;
                        prev -= 2;
                        save_valid = false;
                    }
                    if (!is_save_left && pos2 <= pos1 + n_token) || pos2 <= pos1 {
                        if b(a2, p2) & 0xFE == 0 {
                            break;
                        }
                        get_delta_varint(a2, &mut p2, &mut pos2);
                        if !posval_ok(pos2) {
                            return Err(());
                        }
                        pos2 -= 2;
                    } else {
                        if b(a1, p1) & 0xFE == 0 {
                            break;
                        }
                        get_delta_varint(a1, &mut p1, &mut pos1);
                        if !posval_ok(pos1) {
                            return Err(());
                        }
                        pos1 -= 2;
                    }
                }
                if save_valid {
                    out.truncate(save_len);
                }
                let _ = columnlist_copy(None, 0, a1, &mut p1);
                let _ = columnlist_copy(None, 0, a2, &mut p2);
                if b(a1, p1) == 0 || b(a2, p2) == 0 {
                    break;
                }
                p1 += 1;
                let (c, n) = get_varint32(a1, p1);
                col1 = c;
                p1 += n;
                p2 += 1;
                let (c, n) = get_varint32(a2, p2);
                col2 = c;
                p2 += n;
            } else if col1 < col2 {
                let _ = columnlist_copy(None, 0, a1, &mut p1);
                if b(a1, p1) == 0 {
                    break;
                }
                p1 += 1;
                let (c, n) = get_varint32(a1, p1);
                col1 = c;
                p1 += n;
            } else {
                let _ = columnlist_copy(None, 0, a2, &mut p2);
                if b(a2, p2) == 0 {
                    break;
                }
                p2 += 1;
                let (c, n) = get_varint32(a2, p2);
                col2 = c;
                p2 += n;
            }
        }
    }
    if out.len() != start_len && out.len() >= max_end {
        return Err(());
    }
    poslist_copy(None, a2, &mut p2);
    poslist_copy(None, a1, &mut p1);
    *pp1 = p1;
    *pp2 = p2;
    if out.len() == start_len {
        return Ok(false);
    }
    out.push(0x00);
    Ok(true)
}

/// `fts3PoslistNearMerge` (fts3.c:2587, trunk d829805).
#[allow(clippy::too_many_arguments)]
pub(crate) fn poslist_near_merge(
    out: &mut Vec<u8>,
    max_tmp: usize,
    n_right: i32,
    n_left: i32,
    a1: &[u8],
    pp1: &mut usize,
    a2: &[u8],
    pp2: &mut usize,
) -> Result<bool, ()> {
    let p1 = *pp1;
    let p2 = *pp2;
    let mut tmp1: Vec<u8> = Vec::new();
    poslist_phrase_merge(&mut tmp1, max_tmp, n_right, false, false, a1, pp1, a2, pp2)?;
    let p_end = out.len() + (*pp2 - p2);
    *pp1 = p1;
    *pp2 = p2;
    let rem_tmp = max_tmp.saturating_sub(tmp1.len());
    let mut tmp2: Vec<u8> = Vec::new();
    poslist_phrase_merge(&mut tmp2, rem_tmp, n_left, true, false, a2, pp2, a1, pp1)?;
    if !tmp1.is_empty() && !tmp2.is_empty() {
        let (mut x, mut y) = (0usize, 0usize);
        poslist_merge(out, p_end, &tmp1, &mut x, &tmp2, &mut y)?;
        Ok(true)
    } else if !tmp1.is_empty() || !tmp2.is_empty() {
        let a_copy = if !tmp1.is_empty() { &tmp1 } else { &tmp2 };
        if a_copy.len() > p_end.saturating_sub(out.len()) {
            return Err(());
        }
        out.extend_from_slice(a_copy);
        Ok(true)
    } else {
        Ok(false)
    }
}

/// `fts3GetDeltaVarint3` (fts3.c:1466): `None` at the end of the list.
pub(crate) fn get_delta_varint3(a: &[u8], p: &mut Option<usize>, end: usize, desc: bool, val: &mut i64) {
    match *p {
        Some(pos) if pos < end => {
            let (v, n) = get_varint_u(a, pos);
            *p = Some(pos + n);
            *val = if desc {
                (*val as u64).wrapping_sub(v) as i64
            } else {
                (*val as u64).wrapping_add(v) as i64
            };
        }
        _ => *p = None,
    }
}

/// `fts3PutDeltaVarint3` (fts3.c:1484).
pub(crate) fn put_delta_varint3(out: &mut Vec<u8>, desc: bool, prev: &mut i64, first: &mut bool, val: i64) {
    let w = if !desc || !*first {
        (val as u64).wrapping_sub(*prev as u64)
    } else {
        (*prev as u64).wrapping_sub(val as u64)
    };
    put_varint(out, w as i64);
    *prev = val;
    *first = true;
}

fn docid_cmp(desc: bool, i1: i64, i2: i64) -> i32 {
    let c = if i1 > i2 { 1 } else if i1 == i2 { 0 } else { -1 };
    if desc { -c } else { c }
}

/// `fts3DoclistOrMerge` (fts3.c:1506).
pub(crate) fn doclist_or_merge(desc: bool, a1: &[u8], a2: &[u8]) -> Result<Vec<u8>, ()> {
    let mut i1 = 0i64;
    let mut i2 = 0i64;
    let mut prev = 0i64;
    let mut first = false;
    let mut out: Vec<u8> = Vec::with_capacity(a1.len() + a2.len() + 16);
    let mut p1 = Some(0usize);
    let mut p2 = Some(0usize);
    get_delta_varint3(a1, &mut p1, a1.len(), false, &mut i1);
    get_delta_varint3(a2, &mut p2, a2.len(), false, &mut i2);
    while p1.is_some() || p2.is_some() {
        let diff = docid_cmp(desc, i1, i2);
        if p1.is_some() && p2.is_some() && diff == 0 {
            put_delta_varint3(&mut out, desc, &mut prev, &mut first, i1);
            let (mut x, mut y) = (p1.unwrap(), p2.unwrap());
            let max_end = a1.len() + a2.len() + FTS3_VARINT_MAX - 1;
            poslist_merge(&mut out, max_end, a1, &mut x, a2, &mut y)?;
            p1 = Some(x);
            p2 = Some(y);
            get_delta_varint3(a1, &mut p1, a1.len(), desc, &mut i1);
            get_delta_varint3(a2, &mut p2, a2.len(), desc, &mut i2);
        } else if p2.is_none() || (p1.is_some() && diff < 0) {
            put_delta_varint3(&mut out, desc, &mut prev, &mut first, i1);
            let mut x = p1.unwrap();
            poslist_copy(Some(&mut out), a1, &mut x);
            p1 = Some(x);
            get_delta_varint3(a1, &mut p1, a1.len(), desc, &mut i1);
        } else {
            put_delta_varint3(&mut out, desc, &mut prev, &mut first, i2);
            let mut y = p2.unwrap();
            poslist_copy(Some(&mut out), a2, &mut y);
            p2 = Some(y);
            get_delta_varint3(a2, &mut p2, a2.len(), desc, &mut i2);
        }
    }
    Ok(out)
}

/// `fts3DoclistPhraseMerge` (fts3.c:2865, trunk d829805): `right` is replaced by the merged list.
pub(crate) fn doclist_phrase_merge(desc: bool, n_dist: i32, left: &[u8], right: &mut Vec<u8>) -> Result<(), ()> {
    let a_right = std::mem::take(right);
    let max_end = if desc { a_right.len() + FTS3_VARINT_MAX } else { a_right.len() };
    let mut i1 = 0i64;
    let mut i2 = 0i64;
    let mut prev = 0i64;
    let mut first = false;
    let mut out: Vec<u8> = Vec::with_capacity(a_right.len() + FTS3_VARINT_MAX);
    let mut p1 = Some(0usize);
    let mut p2 = Some(0usize);
    get_delta_varint3(left, &mut p1, left.len(), false, &mut i1);
    get_delta_varint3(&a_right, &mut p2, a_right.len(), false, &mut i2);
    while p1.is_some() && p2.is_some() {
        let diff = docid_cmp(desc, i1, i2);
        if diff == 0 {
            let save_len = out.len();
            let prev_save = prev;
            let first_save = first;
            put_delta_varint3(&mut out, desc, &mut prev, &mut first, i1);
            let (mut x, mut y) = (p1.unwrap(), p2.unwrap());
            let ok = poslist_phrase_merge(&mut out, max_end, n_dist, false, true, left, &mut x, &a_right, &mut y)?;
            p1 = Some(x);
            p2 = Some(y);
            if !ok {
                out.truncate(save_len);
                prev = prev_save;
                first = first_save;
            }
            get_delta_varint3(left, &mut p1, left.len(), desc, &mut i1);
            get_delta_varint3(&a_right, &mut p2, a_right.len(), desc, &mut i2);
        } else if diff < 0 {
            let mut x = p1.unwrap();
            poslist_copy(None, left, &mut x);
            p1 = Some(x);
            get_delta_varint3(left, &mut p1, left.len(), desc, &mut i1);
        } else {
            let mut y = p2.unwrap();
            poslist_copy(None, &a_right, &mut y);
            p2 = Some(y);
            get_delta_varint3(&a_right, &mut p2, a_right.len(), desc, &mut i2);
        }
    }
    *right = out;
    Ok(())
}

/// `sqlite3Fts3FirstFilter` (fts3.c:2830). `list` starts at `pList` and holds the bytes after
/// the `n_list` bytes of the position list too: C's `pEnd` only bounds the loop, and a malformed
/// list is read on into whatever follows it.
pub(crate) fn first_filter(delta: i64, list: &[u8], n_list: usize, out: &mut Vec<u8>) -> usize {
    let start = out.len();
    let mut written = false;
    let mut p = 0usize;
    if b(list, 0) != 0x01 {
        if b(list, 0) == 0x02 {
            put_varint(out, delta);
            out.push(0x02);
            written = true;
        }
        let _ = columnlist_copy(None, 0, list, &mut p);
    }
    while p < n_list {
        p += 1;
        let (col, n) = get_varint(list, p);
        p += n;
        if b(list, p) == 0x02 {
            if !written {
                put_varint(out, delta);
                written = true;
            }
            out.push(0x01);
            put_varint(out, col);
            out.push(0x02);
        }
        let _ = columnlist_copy(None, 0, list, &mut p);
    }
    if written {
        out.push(0x00);
    }
    out.len() - start
}

/// `fts3ColumnFilter` (fts3_write.c:1805): returns the sub-range `(start, len)` of the
/// list for column `i_col`; with `zero` the rest is cleared in `list`.
pub(crate) fn column_filter(i_col: i32, zero: bool, list: &mut [u8], start: usize, n_list: usize) -> (usize, usize) {
    let mut p_list = start;
    let mut n_list = n_list as i64;
    let p_end = start + n_list as usize;
    let mut i_current = 0i32;
    let mut p = p_list;
    loop {
        let mut c = 0u8;
        while p < p_end && ((c | b(list, p)) & 0xFE) != 0 {
            c = b(list, p) & 0x80;
            p += 1;
        }
        if i_col == i_current {
            n_list = (p - p_list) as i64;
            break;
        }
        n_list -= (p - p_list) as i64;
        p_list = p;
        if n_list <= 0 {
            break;
        }
        p = p_list + 1;
        let (v, n) = get_varint32(list, p);
        i_current = v;
        p += n;
    }
    let n_list = n_list.max(0) as usize;
    if zero && p_end > p_list + n_list {
        for x in &mut list[p_list + n_list..p_end] {
            *x = 0;
        }
    }
    (p_list, n_list)
}
