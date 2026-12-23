//! Port of `ext/misc/sqlar.c`: `sqlar_compress(X)` and `sqlar_uncompress(X, SZ)`.
//!
//! Uses the pure safe-Rust RFC 1950 zlib implementation in [`super::deflate`].
#![forbid(unsafe_code)]

use sqliters_types::{ErrorCode, FunctionFlags, Result, RuntimeValue, SqliteError, Value};

use super::deflate::{DeflateError, InflateError, zlib_compress, zlib_uncompress};
use crate::Connection;

fn value_as_bytes(v: &RuntimeValue) -> Vec<u8> {
    match &v.value {
        Value::Null => Vec::new(),
        Value::Blob(b) => b.clone(),
        Value::Text(s) => v.raw_utf8_text().map_or_else(|| s.as_bytes().to_vec(), <[u8]>::to_vec),
        other => other.to_text_lossy().into_bytes(),
    }
}

/// `sqlarCompressFunc` (`sqlite/ext/misc/sqlar.c:38-67`):
/// If `X` is a `BLOB` and RFC 1950 zlib `compress()` yields a strictly smaller blob, returns the
/// compressed blob; otherwise returns `X` unchanged.
fn sqlar_compress_func(args: &[RuntimeValue]) -> Result<RuntimeValue> {
    if let Value::Blob(data) = &args[0].value {
        match zlib_compress(data) {
            Ok(out) if out.len() < data.len() => Ok(RuntimeValue::plain(Value::Blob(out))),
            Ok(_) => Ok(args[0].clone()),
            Err(DeflateError::NoMem) => Err(SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str())),
        }
    } else {
        Ok(args[0].clone())
    }
}

/// `sqlarUncompressFunc` (`sqlite/ext/misc/sqlar.c:78-105`):
/// Interprets `SZ` as an integer. If `SZ <= 0` or `SZ == sqlite3_value_bytes(X)`, returns `X`
/// unchanged; otherwise decompresses `X` as an RFC 1950 zlib stream into at most `SZ` bytes.
fn sqlar_uncompress_func(args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let sz = args[1].value.to_integer_lossy();
    if sz <= 0 {
        return Ok(args[0].clone());
    }
    let data = value_as_bytes(&args[0]);
    if sz == data.len() as i64 {
        return Ok(args[0].clone());
    }
    let Ok(sz_usize) = usize::try_from(sz) else {
        return Err(SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()));
    };
    match zlib_uncompress(&data, sz_usize) {
        Ok(out) => Ok(RuntimeValue::plain(Value::Blob(out))),
        Err(InflateError::NoMem) => Err(SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str())),
        Err(InflateError::Zlib(_)) => Err(SqliteError::new(ErrorCode::Error, "error in uncompress()")),
    }
}

/// `sqlite3_sqlar_init()` (`sqlite/ext/misc/sqlar.c:112-126`): registers `sqlar_compress(1)` and
/// `sqlar_uncompress(2)` with `SQLITE_UTF8 | SQLITE_INNOCUOUS`.
pub fn register_sqlar(conn: &Connection) -> Result<()> {
    let flags = FunctionFlags::INNOCUOUS;
    conn.create_scalar_function("sqlar_compress", 1, flags, sqlar_compress_func)?;
    conn.create_scalar_function("sqlar_uncompress", 2, flags, sqlar_uncompress_func)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlar_compress_uncompress_semantics() {
        let db = Connection::open_in_memory().unwrap();
        register_sqlar(&db).unwrap();

        // Non-BLOB passes through unchanged.
        let r = db.query("SELECT typeof(sqlar_compress('aaaa')), sqlar_compress(42), sqlar_compress(NULL)", &[]).unwrap();
        assert_eq!(r.rows[0].get_str(0), Some("text"));
        assert_eq!(r.rows[0].get_i64(1), Some(42));
        assert!(r.rows[0].values()[2].is_null());

        // Short incompressible blob returns original blob unchanged.
        let r = db.query("SELECT sqlar_compress(x'010203')", &[]).unwrap();
        assert_eq!(r.rows[0].values()[0], Value::Blob(vec![1, 2, 3]));

        // Compressible blob compresses smaller and round-trips through sqlar_uncompress.
        let r = db
            .query(
                "WITH d(b) AS (SELECT CAST(zeroblob(500) AS BLOB))
                 SELECT length(sqlar_compress(b)) < 500,
                        sqlar_uncompress(sqlar_compress(b), 500) = b,
                        sqlar_uncompress(b, 0) = b,
                        sqlar_uncompress(b, 500) = b
                 FROM d",
                &[],
            )
            .unwrap();
        assert_eq!(r.rows[0].get_i64(0), Some(1));
        assert_eq!(r.rows[0].get_i64(1), Some(1));
        assert_eq!(r.rows[0].get_i64(2), Some(1));
        assert_eq!(r.rows[0].get_i64(3), Some(1));

        // Corrupt zlib stream with sz != length(X) reports "error in uncompress()".
        let err = db.query("SELECT sqlar_uncompress(x'deadbeef', 100)", &[]).unwrap_err();
        assert_eq!(err.message, "error in uncompress()");
    }
}
