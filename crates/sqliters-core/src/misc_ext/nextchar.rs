//! Port of `ext/misc/nextchar.c`: the `next_char(A,T,F[,W[,C]])` SQL function, which finds
//! all valid "next" characters for string A given the vocabulary in T.F. testfixture loads
//! it with `load_static_extension db nextchar`.

use crate::{Connection, ScopedScalarSql};
use sqliters_types::{ErrorCode, FunctionFlags, Result, RuntimeValue, SqliteError, Value};

/// `writeUtf8(z, c)`: write a character as UTF8 and return the number of bytes written.
fn write_utf8(z: &mut Vec<u8>, c: u32) -> usize {
    if c < 0x00080 {
        z.push((c & 0xff) as u8);
        1
    } else if c < 0x00800 {
        z.push(0xC0 + ((c >> 6) & 0x1F) as u8);
        z.push(0x80 + (c & 0x3F) as u8);
        2
    } else if c < 0x10000 {
        z.push(0xE0 + ((c >> 12) & 0x0F) as u8);
        z.push(0x80 + ((c >> 6) & 0x3F) as u8);
        z.push(0x80 + (c & 0x3F) as u8);
        3
    } else {
        z.push(0xF0 + ((c >> 18) & 0x07) as u8);
        z.push(0x80 + ((c >> 12) & 0x3F) as u8);
        z.push(0x80 + ((c >> 6) & 0x3F) as u8);
        z.push(0x80 + (c & 0x3F) as u8);
        4
    }
}

/// `readUtf8(z, pOut)`: read a UTF8 character; returns it and the bytes used (`z` is
/// NUL-terminated in C: bytes past its end read as 0).
fn read_utf8(z: &[u8]) -> (u32, usize) {
    const VALID_BITS: [u8; 64] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10,
        0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f, 0x00, 0x01,
        0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x00, 0x01, 0x02,
        0x03, 0x04, 0x05, 0x06, 0x07, 0x00, 0x01, 0x02, 0x03, 0x00, 0x01, 0x00, 0x00,
    ];
    let at = |i: usize| u32::from(z.get(i).copied().unwrap_or(0));
    let mut c = at(0);
    if c < 0xc0 {
        return (c, 1);
    }
    let mut n = 1;
    c = u32::from(VALID_BITS[(c - 0xc0) as usize]);
    while at(n) & 0xc0 == 0x80 {
        c = (c << 6) + (0x3f & at(n));
        n += 1;
    }
    if c < 0x80 || (c & 0xFFFF_F800) == 0xD800 || (c & 0xFFFF_FFFE) == 0xFFFE {
        c = 0xFFFD;
    }
    (c, n)
}

/// `nextCharFunc()`
fn next_char(args: &[RuntimeValue], sql: Option<&mut dyn ScopedScalarSql>) -> Result<RuntimeValue> {
    let vtext = |v: &Value| -> Option<Vec<u8>> {
        match v {
            Value::Null => None,
            Value::Blob(b) => Some(b.clone()),
            o => Some(o.to_text_lossy().into_bytes()),
        }
    };
    let text = |v: &RuntimeValue| vtext(&v.value);
    let (z_table, z_field, prefix) = (text(&args[1]), text(&args[2]), text(&args[0]));
    let (Some(z_table), Some(z_field), Some(prefix)) = (z_table, z_field, prefix) else {
        return Ok(RuntimeValue::null());
    };
    let s = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    let z_where_clause = match args.get(3).and_then(text) {
        Some(w) if args.len() >= 4 && !w.is_empty() => format!("AND ({})", s(&w)),
        _ => String::new(),
    };
    let z_coll = match args.get(4).and_then(text) {
        Some(c) if args.len() >= 5 && !c.is_empty() => format!("collate \"{}\"", s(&c).replace('"', "\"\"")),
        _ => String::new(),
    };
    let (zt, zf) = (s(&z_table), s(&z_field));
    let z_sql = format!(
        "SELECT {zf} FROM {zt} WHERE {zf}>(:p1 || :p2) {z_coll}   AND +{zf}>:p3 {z_coll}   \
         AND {zf}<=(:p1 || char(1114111)) {z_coll}   {z_where_clause} ORDER BY 1 {z_coll} ASC LIMIT 1"
    );
    let Some(sql) = sql else { return Err(SqliteError::misuse("no SQL access here")) };
    // (?1, ?2 and ?3 of C are the named parameters :p1, :p2 and :p3: the scoped SQL binds
    // by name)
    // findNextChars(): each step finds the smallest entry, in collation order, that is
    // greater than both ?1 || ?2 and ?3.
    let mut a_result: Vec<u32> = Vec::new();
    let mut z_prev: Vec<u8> = Vec::new();
    let mut z_last: Option<Vec<u8>> = None;
    let prefix_v = Value::Text(s(&prefix));
    loop {
        let p2 = Value::Text(s(&z_prev));
        let p3 = match &z_last {
            Some(l) => Value::Text(s(l)),
            None => prefix_v.clone(),
        };
        let first = prefix_v.clone();
        let mut bind = |name: &str| match name {
            ":p1" => Some(first.clone()),
            ":p2" => Some(p2.clone()),
            ":p3" => Some(p3.clone()),
            _ => None,
        };
        // (a prepare error is the function's error: sqlite3_result_error(errmsg))
        let (_, res) = sql.execute_one(&z_sql, true, &mut bind).map_err(|e| SqliteError::new(ErrorCode::Error, e.message))?;
        let Some(row) = res.rows.first() else { break };
        let Some(z_out) = row.get(0).and_then(vtext) else { break };
        z_last = Some(z_out.clone());
        if z_out.len() > prefix.len() {
            let (c_next, _) = read_utf8(&z_out[prefix.len()..]);
            // nextCharAppend()
            if !a_result.contains(&c_next) {
                a_result.push(c_next);
            }
            z_prev.clear();
            write_utf8(&mut z_prev, c_next);
            write_utf8(&mut z_prev, 0x10ffff);
        }
    }
    let mut res = Vec::new();
    for c in a_result {
        write_utf8(&mut res, c);
    }
    Ok(RuntimeValue::plain(Value::Text(String::from_utf8_lossy(&res).into_owned())))
}

/// `sqlite3_nextchar_init()`: `next_char` with 3 to 5 arguments.
pub fn register_nextchar(db: &Connection) -> Result<()> {
    for n_arg in 3..=5 {
        db.register_scoped_scalar_function("next_char", n_arg, FunctionFlags::NONE, next_char)?;
    }
    Ok(())
}
