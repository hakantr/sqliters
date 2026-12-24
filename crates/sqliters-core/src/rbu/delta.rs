//! Fossil delta applier, `rbu_target_name()`, and SQL quoting helpers
//! (`sqlite/ext/rbu/sqlite3rbu.c:505-700, 925-962, 1210-1240`).
#![forbid(unsafe_code)]

use sqliters_types::{ErrorCode, Result, SqliteError};

/// Lookup table from Fossil base-64 integer encoding (`rbuDeltaGetInt`, `sqlite3rbu.c:510-544`).
const DELTA_VALUE: [i8; 256] = [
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

/// `rbuDeltaGetInt` (`sqlite3rbu.c:510-544`).
fn rbu_delta_get_int(delta: &[u8], pos: &mut usize) -> u32 {
    let mut v: u32 = 0;
    while *pos < delta.len() {
        let c = DELTA_VALUE[usize::from(delta[*pos])];
        if c < 0 {
            break;
        }
        v = (v << 6).wrapping_add(c as u32);
        *pos += 1;
    }
    v
}

/// `rbuDeltaOutputSize` (`sqlite3rbu.c:653-661`).
fn rbu_delta_output_size(delta: &[u8]) -> Option<usize> {
    let mut pos = 0;
    let size = rbu_delta_get_int(delta, &mut pos);
    if pos >= delta.len() || delta[pos] != b'\n' {
        return None;
    }
    // C treats `int size` as signed and rejects `nOut < 0`.
    let signed = size as i32;
    if signed < 0 {
        return None;
    }
    Some(signed as usize)
}

/// `rbuDeltaApply` + `rbuFossilDeltaFunc` (`sqlite3rbu.c:590-704`).
pub(crate) fn apply_fossil_delta(src: &[u8], delta: &[u8]) -> Result<Vec<u8>> {
    let Some(n_out) = rbu_delta_output_size(delta) else {
        return Err(SqliteError::new(ErrorCode::Error, "corrupt fossil delta"));
    };

    let _mem = sqliters_types::membudget::charge(
        n_out.saturating_add(1),
        sqliters_types::membudget::Kind::Heap,
    )
    .map_err(|_| SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()))?;

    let mut out = Vec::new();
    if out.try_reserve_exact(n_out).is_err() {
        return Err(SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()));
    }

    let mut pos = 0usize;
    let limit = u64::from(rbu_delta_get_int(delta, &mut pos));
    if pos >= delta.len() || delta[pos] != b'\n' {
        return Err(SqliteError::new(ErrorCode::Error, "corrupt fossil delta"));
    }
    pos += 1;

    let mut total: u64 = 0;
    while pos < delta.len() && delta[pos] != 0 {
        let cnt = rbu_delta_get_int(delta, &mut pos);
        if pos >= delta.len() {
            return Err(SqliteError::new(ErrorCode::Error, "corrupt fossil delta"));
        }
        match delta[pos] {
            b'@' => {
                pos += 1;
                let ofst = rbu_delta_get_int(delta, &mut pos);
                if pos < delta.len() && delta[pos] != b',' {
                    return Err(SqliteError::new(ErrorCode::Error, "corrupt fossil delta"));
                }
                if pos < delta.len() {
                    pos += 1;
                }
                total += u64::from(cnt);
                if total > limit {
                    return Err(SqliteError::new(ErrorCode::Error, "corrupt fossil delta"));
                }
                let end = u64::from(ofst) + u64::from(cnt);
                if end > src.len() as u64 {
                    return Err(SqliteError::new(ErrorCode::Error, "corrupt fossil delta"));
                }
                out.extend_from_slice(&src[ofst as usize..end as usize]);
            }
            b':' => {
                pos += 1;
                total += u64::from(cnt);
                if total > limit {
                    return Err(SqliteError::new(ErrorCode::Error, "corrupt fossil delta"));
                }
                let rem = delta.len() - pos;
                if (cnt as usize) > rem {
                    return Err(SqliteError::new(ErrorCode::Error, "corrupt fossil delta"));
                }
                out.extend_from_slice(&delta[pos..pos + cnt as usize]);
                pos += cnt as usize;
            }
            b';' => {
                if total != limit || out.len() != n_out {
                    return Err(SqliteError::new(ErrorCode::Error, "corrupt fossil delta"));
                }
                return Ok(out);
            }
            _ => {
                return Err(SqliteError::new(ErrorCode::Error, "corrupt fossil delta"));
            }
        }
    }
    Err(SqliteError::new(ErrorCode::Error, "corrupt fossil delta"))
}

/// `rbuTargetNameFunc` (`sqlite3rbu.c:925-962`).
pub(crate) fn target_name(is_vacuum: bool, name: &str, is_view: Option<i64>) -> Option<String> {
    if is_vacuum {
        if is_view.unwrap_or(0) == 0 {
            Some(name.to_string())
        } else {
            None
        }
    } else if let Some(rest) = name.strip_prefix("data") {
        let idx = rest
            .bytes()
            .position(|b| !b.is_ascii_digit())
            .unwrap_or(rest.len());
        if rest.as_bytes().get(idx) == Some(&b'_') && idx + 1 < rest.len() {
            Some(rest[idx + 1..].to_string())
        } else {
            None
        }
    } else {
        None
    }
}

/// Escapes double quotes inside `"..."` (`"%w"` in `sqlite3_mprintf`).
pub(crate) fn escape_double_quoted(s: &str) -> String {
    s.replace('"', "\"\"")
}

/// Escapes single quotes inside `'...'` (`'%q'` in `sqlite3_mprintf`).
pub(crate) fn escape_single_quoted(s: &str) -> String {
    s.replace('\'', "''")
}

/// Formats `%Q` (`NULL` or `'...'` with single quotes doubled).
pub(crate) fn quote_sql_literal(s: Option<&str>) -> String {
    match s {
        None => "NULL".to_string(),
        Some(v) => format!("'{}'", escape_single_quoted(v)),
    }
}

/// `rbuQuoteType` (`sqlite3rbu.c:1221-1232`).
pub(crate) fn quote_type(ty: &str) -> String {
    if ty.is_empty() {
        String::new()
    } else {
        format!("\"{}\"", escape_double_quoted(ty))
    }
}
