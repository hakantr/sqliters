//! Ports of `ext/misc/sha1.c` and `ext/misc/shathree.c` (SQLite 3.54.1): `sha1(X)`,
//! `sha1b(X)`, `sha3(X[,SIZE])` and the `sha3_agg(Y[,SIZE])` aggregate, which the SQLite shell
//! registers on every connection (`sqlite3_sha_init` / `sqlite3_shathree_init` in `open_db()`).
//! `sha1_query()` / `sha3_query()` run SQL on the calling connection from inside a function:
//! [`register_sha_query`] registers them where the core can lend the connection.

use sqliters_types::{ErrorCode, FunctionFlags, Result, RuntimeValue, SqliteError, Value};

use crate::Connection;
use crate::execution_context::WindowAggregateInstance;

/// FIPS 180-1 SHA-1 (`hash_init` / `hash_step` / `hash_finish`).
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        for (hv, v) in h.iter_mut().zip([a, b, c, d, e]) {
            *hv = hv.wrapping_add(v);
        }
    }
    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

const KECCAK_RC: [u64; 24] = [
    0x0000_0000_0000_0001, 0x0000_0000_0000_8082, 0x8000_0000_0000_808A, 0x8000_0000_8000_8000,
    0x0000_0000_0000_808B, 0x0000_0000_8000_0001, 0x8000_0000_8000_8081, 0x8000_0000_0000_8009,
    0x0000_0000_0000_008A, 0x0000_0000_0000_0088, 0x0000_0000_8000_8009, 0x0000_0000_8000_000A,
    0x0000_0000_8000_808B, 0x8000_0000_0000_008B, 0x8000_0000_0000_8089, 0x8000_0000_0000_8003,
    0x8000_0000_0000_8002, 0x8000_0000_0000_0080, 0x0000_0000_0000_800A, 0x8000_0000_8000_000A,
    0x8000_0000_8000_8081, 0x8000_0000_0000_8080, 0x0000_0000_8000_0001, 0x8000_0000_8000_8008,
];
const KECCAK_ROT: [u32; 25] = [0, 1, 62, 28, 27, 36, 44, 6, 55, 20, 3, 10, 43, 25, 39, 41, 45, 15, 21, 8, 18, 2, 61, 56, 14];

/// `KeccakF1600Step()`
fn keccak_f1600(a: &mut [u64; 25]) {
    for rc in KECCAK_RC {
        let mut c = [0u64; 5];
        for x in 0..5 {
            c[x] = a[x] ^ a[x + 5] ^ a[x + 10] ^ a[x + 15] ^ a[x + 20];
        }
        for x in 0..5 {
            let d = c[(x + 4) % 5] ^ c[(x + 1) % 5].rotate_left(1);
            for y in 0..5 {
                a[x + 5 * y] ^= d;
            }
        }
        let mut b = [0u64; 25];
        for x in 0..5 {
            for y in 0..5 {
                b[y + 5 * ((2 * x + 3 * y) % 5)] = a[x + 5 * y].rotate_left(KECCAK_ROT[x + 5 * y]);
            }
        }
        for x in 0..5 {
            for y in 0..5 {
                a[x + 5 * y] = b[x + 5 * y] ^ (!b[(x + 1) % 5 + 5 * y] & b[(x + 2) % 5 + 5 * y]);
            }
        }
        a[0] ^= rc;
    }
}

/// `SHA3Context`: FIPS 202 SHA3-224/256/384/512.
#[derive(Clone)]
struct Sha3 {
    state: [u64; 25],
    n_rate: usize,
    n_loaded: usize,
    i_size: u32,
}

impl Sha3 {
    /// `SHA3Init()`: sizes other than 224, 384 and 512 are 256.
    fn new(i_size: i32) -> Self {
        let i_size: u32 = if matches!(i_size, 224 | 384 | 512) { i_size as u32 } else { 256 };
        Sha3 { state: [0; 25], n_rate: (1600 - 2 * i_size as usize) / 8, n_loaded: 0, i_size }
    }

    fn xor_byte(&mut self, i: usize, b: u8) {
        self.state[i / 8] ^= u64::from(b) << (8 * (i % 8));
    }

    /// `SHA3Update()`
    fn update(&mut self, data: &[u8]) {
        for &b in data {
            self.xor_byte(self.n_loaded, b);
            self.n_loaded += 1;
            if self.n_loaded == self.n_rate {
                keccak_f1600(&mut self.state);
                self.n_loaded = 0;
            }
        }
    }

    /// `SHA3Final()`
    fn finish(mut self) -> Vec<u8> {
        if self.n_loaded == self.n_rate - 1 {
            self.update(&[0x86]);
        } else {
            self.update(&[0x06]);
            self.n_loaded = self.n_rate - 1;
            self.update(&[0x80]);
        }
        let mut out = Vec::with_capacity(self.n_rate);
        for i in 0..self.n_rate {
            out.push((self.state[i / 8] >> (8 * (i % 8))) as u8);
        }
        out.truncate(self.i_size as usize / 8);
        out
    }
}

/// The bytes `sqlite3_value_text()` / `sqlite3_value_blob()` give, and their count.
pub(super) fn value_bytes(v: &RuntimeValue) -> Vec<u8> {
    match &v.value {
        Value::Blob(b) | Value::RawText(b) => b.clone(),
        Value::Text(s) => v.raw_utf8_text().map_or_else(|| s.as_bytes().to_vec(), <[u8]>::to_vec),
        Value::Null => Vec::new(),
        other => other.to_text_lossy().into_bytes(),
    }
}

/// `sha3UpdateFromValue()`: type-tagged encoding of one value.
fn sha3_update_from_value(p: &mut Sha3, v: &RuntimeValue) {
    match &v.value {
        Value::Null => p.update(b"N"),
        Value::Integer(i) => {
            p.update(b"I");
            p.update(&i.to_be_bytes());
        }
        Value::Real(r) => {
            p.update(b"F");
            p.update(&r.to_bits().to_be_bytes());
        }
        Value::Text(_) | Value::RawText(_) => {
            let z = value_bytes(v);
            p.update(format!("T{}:", z.len()).as_bytes());
            p.update(&z);
        }
        Value::Blob(b) => {
            p.update(format!("B{}:", b.len()).as_bytes());
            p.update(b);
        }
    }
}

thread_local! {
    /// `sqlite3_get_clientdata(db, "sha1_query()")` / `"sha3_query()"`: set while the rows of
    /// a query are stepped; a nested call marks it and returns NULL.
    static SHA1_QUERY_ACTIVE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    static SHA3_QUERY_ACTIVE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// The body of sha1QueryFunc() / sha3QueryFunc(): runs each statement of `z_sql` through the
/// session `sql` and hands the statement texts and type-tagged rows to `feed`. `Ok(false)`
/// for a NULL result (a nested call), `Ok(true)` when hashed, an error message otherwise.
fn hash_query(
    sql: Option<&mut dyn crate::ScopedScalarSql>,
    z_sql: &str,
    name: &str,
    active: &'static std::thread::LocalKey<std::cell::Cell<Option<bool>>>,
    hash_empty_statement: bool,
    feed: &mut dyn FnMut(&[u8]),
) -> std::result::Result<bool, SqliteError> {
    let err = |msg: String| SqliteError::new(ErrorCode::Error, msg);
    if active.with(std::cell::Cell::get).is_some() {
        active.with(|a| a.set(Some(true)));
        return Ok(false);
    }
    let Some(sql) = sql else {
        return Err(err(format!("{name} cannot run SQL from here")));
    };
    let mut rest = z_sql;
    let mut recursive = false;
    while !rest.is_empty() {
        // (the rows are stepped inside query_one: the mark is set around it)
        active.with(|a| a.set(Some(false)));
        let q = sql.query_one(rest);
        if active.with(std::cell::Cell::get) == Some(true) {
            recursive = true;
        }
        active.with(|a| a.set(None));
        let q = match q {
            Ok(q) => q,
            Err(e) => {
                // (trunk eb14d27) "error SQL statement [%.*s]", (int)(zSql-zStart), zStart: the
                // text of the statement that failed to prepare, up to its tail
                let end = e.tail.unwrap_or_else(|| sqliters_syntax::first_statement_end_offset(rest)).min(rest.len());
                return Err(err(format!("error SQL statement [{}]: {}", &rest[..end], e.message)));
            }
        };
        rest = &rest[q.consumed.min(rest.len())..];
        if !q.has_statement {
            if hash_empty_statement {
                feed(b"S0:");
            }
            if q.consumed == 0 {
                break;
            }
            continue;
        }
        if !q.readonly {
            return Err(err(format!("non-query: [{}]", q.sql)));
        }
        feed(format!("S{}:", q.sql.len()).as_bytes());
        feed(q.sql.as_bytes());
        for row in q.rows {
            feed(b"R");
            for v in row.into_values() {
                feed_value(&RuntimeValue::plain(v), feed);
            }
        }
        // (trunk eb14d27) "rc = sqlite3_finalize(pStmt); if( rc ){ ... Do not return a hash for a
        // query that failed: sqlite3_result_error(context, sqlite3_errmsg(db), -1);
        // sqlite3_result_error_code(context, rc); return; }"
        if let Some(e) = q.step_error {
            return Err(e);
        }
    }
    if recursive {
        return Err(err(format!("recursive use of {name}")));
    }
    Ok(true)
}

/// The type-tagged encoding of a value (sha3UpdateFromValue() and sha1QueryFunc()'s).
fn feed_value(v: &RuntimeValue, feed: &mut dyn FnMut(&[u8])) {
    match &v.value {
        Value::Null => feed(b"N"),
        Value::Integer(i) => {
            feed(b"I");
            feed(&i.to_be_bytes());
        }
        Value::Real(r) => {
            feed(b"F");
            feed(&r.to_bits().to_be_bytes());
        }
        Value::Text(_) | Value::RawText(_) => {
            let z = value_bytes(v);
            feed(format!("T{}:", z.len()).as_bytes());
            feed(&z);
        }
        Value::Blob(b) => {
            feed(format!("B{}:", b.len()).as_bytes());
            feed(b);
        }
    }
}

/// sha1_query(SQL) and sha3_query(SQL[,SIZE]) (`sqlite3_sha_init` / `sqlite3_shathree_init`):
/// they run the SQL on the calling connection, which works where the core can lend the
/// connection to a function (a statement that reads no table).
pub fn register_sha_query(conn: &Connection) -> Result<()> {
    conn.register_scoped_scalar_function("sha1_query", 1, FunctionFlags::DIRECTONLY, |args, sql| {
        let z_sql = match &args[0].value {
            Value::Null => return Ok(RuntimeValue::null()),
            v => v.to_text_lossy(),
        };
        let mut buf = Vec::new();
        match hash_query(sql, &z_sql, "sha1_query()", &SHA1_QUERY_ACTIVE, true, &mut |b| buf.extend_from_slice(b)) {
            Ok(false) => Ok(RuntimeValue::null()),
            Ok(true) => Ok(RuntimeValue::plain(Value::Text(sha1(&buf).iter().map(|b| format!("{b:02x}")).collect()))),
            Err(e) => Err(e),
        }
    })?;
    for n_arg in [1, 2] {
        conn.register_scoped_scalar_function("sha3_query", n_arg, FunctionFlags::DIRECTONLY, |args, sql| {
            let i_size = if args.len() == 2 { args[1].value.to_integer_lossy() as i32 } else { 256 };
            if !matches!(i_size, 224 | 256 | 384 | 512) {
                return Err(size_error());
            }
            let z_sql = match &args[0].value {
                Value::Null => return Ok(RuntimeValue::null()),
                v => v.to_text_lossy(),
            };
            let mut cx = Sha3::new(i_size);
            match hash_query(sql, &z_sql, "sha3_query()", &SHA3_QUERY_ACTIVE, false, &mut |b| cx.update(b)) {
                Ok(false) => Ok(RuntimeValue::null()),
                Ok(true) => Ok(RuntimeValue::plain(Value::Blob(cx.finish()))),
                Err(e) => Err(e),
            }
        })?;
    }
    Ok(())
}

/// `sha3QueryFunc()` run outside a function call: the digest of the statements in `sql` (each
/// statement's text, then its rows), or the error message the function would give. Used by
/// the shell's `.sha3sum`, which runs its queries itself.
pub fn sha3_query_digest(conn: &Connection, sql: &str, i_size: i32) -> std::result::Result<Vec<u8>, String> {
    if !matches!(i_size, 224 | 256 | 384 | 512) {
        return Err(size_error().message);
    }
    let mut cx = Sha3::new(i_size);
    let mut rest = sql;
    while !rest.is_empty() {
        let mut stmt = match conn.prepare(rest) {
            Ok(s) => s,
            Err(e) => {
                // (trunk eb14d27) the text of the statement that failed, not what follows it
                let end = e.tail.unwrap_or_else(|| sqliters_syntax::first_statement_end_offset(rest)).min(rest.len());
                return Err(format!("error SQL statement [{}]: {}", &rest[..end], e.message));
            }
        };
        let consumed = rest.len() - stmt.tail().len();
        if consumed == 0 {
            break;
        }
        rest = &rest[consumed..];
        if stmt.sql().trim().is_empty() {
            continue;
        }
        if !stmt.c_stmt_readonly() {
            return Err(format!("non-query: [{}]", stmt.sql()));
        }
        let z = stmt.sql().to_owned();
        cx.update(format!("S{}:", z.len()).as_bytes());
        cx.update(z.as_bytes());
        let mut failed = None;
        loop {
            match stmt.step() {
                Ok(crate::StepResult::Row(row)) => {
                    cx.update(b"R");
                    for v in row.into_values() {
                        sha3_update_from_value(&mut cx, &RuntimeValue::plain(v));
                    }
                }
                Ok(_) => break,
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        let _ = stmt.finalize();
        // (trunk eb14d27) do not return a hash for a query that failed
        if let Some(e) = failed {
            return Err(e.message);
        }
    }
    Ok(cx.finish())
}

fn size_error() -> SqliteError {
    SqliteError::new(ErrorCode::Error, "SHA3 size should be one of: 224 256 384 512")
}

/// `sha3_agg` accumulator.
#[derive(Default)]
struct Sha3Agg {
    p: Option<Sha3>,
}

impl WindowAggregateInstance for Sha3Agg {
    fn step(&mut self, args: &[RuntimeValue]) -> Result<()> {
        let p = self.p.get_or_insert_with(|| {
            let sz = if args.len() == 2 { args[1].value.to_integer_lossy() as i32 } else { 256 };
            Sha3::new(sz)
        });
        sha3_update_from_value(p, &args[0]);
        Ok(())
    }

    fn finalize(&mut self) -> Result<RuntimeValue> {
        Ok(match self.p.take() {
            Some(p) => RuntimeValue::plain(Value::Blob(p.finish())),
            None => RuntimeValue::null(),
        })
    }
}

/// `sqlite3_sha_init()` (without sha1_query) and `sqlite3_shathree_init()` (without sha3_query)
pub fn register_sha(conn: &Connection) -> Result<()> {
    let flags = FunctionFlags::INNOCUOUS | FunctionFlags::DETERMINISTIC;
    for (name, binary) in [("sha1", false), ("sha1b", true)] {
        conn.create_scalar_function(name, 1, flags, move |args| {
            if args[0].value.is_null() {
                return Ok(RuntimeValue::null());
            }
            let digest = sha1(&value_bytes(&args[0]));
            Ok(RuntimeValue::plain(if binary {
                Value::Blob(digest.to_vec())
            } else {
                Value::Text(digest.iter().map(|b| format!("{b:02x}")).collect())
            }))
        })?;
    }
    for n_arg in [1, 2] {
        conn.create_scalar_function("sha3", n_arg, flags, |args| {
            let i_size = if args.len() == 1 { 256 } else { args[1].value.to_integer_lossy() as i32 };
            if !matches!(i_size, 224 | 256 | 384 | 512) {
                return Err(size_error());
            }
            if args[0].value.is_null() {
                return Ok(RuntimeValue::null());
            }
            let mut cx = Sha3::new(i_size);
            cx.update(&value_bytes(&args[0]));
            Ok(RuntimeValue::plain(Value::Blob(cx.finish())))
        })?;
        conn.register_window_function("sha3_agg", n_arg, flags, false, false, || Box::new(Sha3Agg::default()))?;
    }
    Ok(())
}
