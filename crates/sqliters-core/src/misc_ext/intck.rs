//! ext/intck/sqlite3intck.c: an integrity check of one database that runs in small steps,
//! each a row of an SQL statement, and can give up its read transaction between them.
//!
//! The object follows `struct sqlite3_intck` and its functions; the connection is passed to
//! each call instead of being kept (`sqlite3_intck.db`).

use crate::{Connection, FunctionFlags, Result, RuntimeValue, SqliteError, Statement, StepResult, Value};

const SQLITE_OK: i32 = 0;
const SQLITE_CORRUPT: i32 = 11;
const SQLITE_DONE: i32 = 101;

/// An argument of [`mprintf`].
enum Arg<'a> {
    /// `%s` (NULL prints nothing) and `%z`
    S(Option<&'a str>),
    /// `%Q`: a quoted string literal, or NULL
    Q(Option<&'a str>),
    /// `%d`
    D(i64),
}

/// The part of sqlite3_mprintf() this file uses: `%s`, `%z`, `%Q`, `%d`, `%%`.
fn mprintf(fmt: &str, args: &[Arg<'_>]) -> String {
    let mut out = String::with_capacity(fmt.len() + 64);
    let mut args = args.iter();
    let mut chars = fmt.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('%') => out.push('%'),
            Some('s' | 'z' | 'Q' | 'd') => match args.next() {
                Some(Arg::S(s)) => out.push_str(s.unwrap_or("")),
                Some(Arg::Q(Some(s))) => {
                    out.push('\'');
                    out.push_str(&s.replace('\'', "''"));
                    out.push('\'');
                }
                Some(Arg::Q(None)) => out.push_str("NULL"),
                Some(Arg::D(n)) => out.push_str(&n.to_string()),
                None => {}
            },
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    out
}

/// `sqlite3_stricmp()` with NULLs.
fn stricmp_ne(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (None, None) => false,
        (Some(a), Some(b)) => !a.eq_ignore_ascii_case(b),
        _ => true,
    }
}

/// `intckGetToken()`: the length of the first token of `z` (a quoted string, a run of ASCII
/// letters, or one byte; 0 at the end).
fn get_token(z: &[u8]) -> usize {
    let at = |i: usize| z.get(i).copied().unwrap_or(0);
    let c = at(0);
    let mut i_ret = 1;
    if c == b'\'' || c == b'"' || c == b'`' {
        while at(i_ret) != 0 {
            if at(i_ret) == c {
                i_ret += 1;
                if at(i_ret) != c {
                    break;
                }
            }
            i_ret += 1;
        }
    } else if c == b'[' {
        while at(i_ret) != 0 {
            let x = at(i_ret);
            i_ret += 1;
            if x == b']' {
                break;
            }
        }
    } else if c.is_ascii_alphabetic() {
        while at(i_ret).is_ascii_alphabetic() {
            i_ret += 1;
        }
    } else if c == 0 {
        i_ret = 0;
    }
    i_ret
}

/// `intckIsSpace()`.
fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r')
}

/// `intckParseCreateIndex()`: the text of the `i_col`'th column of a CREATE INDEX statement
/// (without ASC / DESC), or for a negative `i_col` the expression of its WHERE clause.
pub fn parse_create_index(z: &[u8], i_col: i32) -> Option<&[u8]> {
    let at = |i: usize| z.get(i).copied().unwrap_or(0);
    let mut i_off = 0usize;
    // Skip forward until the first "(" token
    while at(i_off) != b'(' {
        i_off += get_token(&z[i_off.min(z.len())..]);
        if at(i_off) == 0 {
            return None;
        }
    }
    let mut n_open = 1;
    i_off += 1;
    let mut i_start = i_off;
    let mut i_this_col = 0;
    let mut i_end_of_col = 0usize;
    let mut ret: Option<(usize, usize)> = None;
    while at(i_off) != 0 {
        if n_open == 1 {
            if at(i_off) == b',' || at(i_off) == b')' {
                if i_col == i_this_col {
                    let i_end = if i_end_of_col != 0 { i_end_of_col } else { i_off };
                    ret = Some((i_start, i_end - i_start));
                    break;
                }
                i_start = i_off + 1;
                while is_space(at(i_start)) {
                    i_start += 1;
                }
                i_this_col += 1;
            }
            if at(i_off) == b')' {
                break;
            }
        }
        if at(i_off) == b'(' {
            n_open += 1;
        }
        if at(i_off) == b')' {
            n_open -= 1;
        }
        let token = &z[i_off..];
        let n_token = get_token(token);
        if (n_token == 3 && token[..3].eq_ignore_ascii_case(b"ASC"))
            || (n_token == 4 && token[..4].eq_ignore_ascii_case(b"DESC"))
        {
            i_end_of_col = i_off;
        } else if !is_space(token[0]) {
            i_end_of_col = 0;
        }
        i_off += n_token;
    }
    // past the final ")": a WHERE clause to return?
    while ret.is_none() && at(i_off) != 0 {
        let n = get_token(&z[i_off..]);
        if n == 5 && z[i_off..i_off + 5].eq_ignore_ascii_case(b"where") {
            let start = i_off + 5;
            ret = Some((start, z.len() - start));
        }
        i_off += n;
    }
    let (mut start, mut n) = ret?;
    while n > 0 && is_space(at(start)) {
        n -= 1;
        start += 1;
    }
    while n > 0 && is_space(z[start + n - 1]) {
        n -= 1;
    }
    Some(&z[start..start + n])
}

/// `sqlite3_intck_register(db, bCreate)`: parse_create_index(SQL, ICOL), registered or
/// removed.
pub fn register(db: &Connection, b_create: bool) -> Result<()> {
    if !b_create {
        let _ = db.remove_scalar_function("parse_create_index", 2);
        return Ok(());
    }
    db.create_scalar_function("parse_create_index", 2, FunctionFlags::NONE, |args| {
        let idx = args[1].value.to_integer_lossy() as i32;
        let z_sql = match &args[0].value {
            Value::Null => return Ok(RuntimeValue::null()),
            v => v.to_text_lossy(),
        };
        Ok(match parse_create_index(z_sql.as_bytes(), idx) {
            Some(r) => RuntimeValue::plain(Value::Text(String::from_utf8_lossy(r).into_owned())),
            None => RuntimeValue::null(),
        })
    })
}

/// `sqlite3_intck`.
pub struct Intck {
    z_db: String,
    z_obj: Option<String>,
    p_check: Option<Statement>,
    /// The column names and the current row of `p_check`.
    check_cols: Vec<String>,
    check_row: Option<Vec<Value>>,
    z_key: Option<String>,
    n_key_val: i32,
    z_message: Option<String>,
    b_corrupt_schema: bool,
    rc: i32,
    z_err: Option<String>,
    z_test_sql: Option<String>,
}

impl Intck {
    /// `sqlite3_intck_open(db, zDb, &p)`.
    pub fn open(db: &Connection, z_db: Option<&str>) -> Result<Self> {
        register(db, true)?;
        Ok(Self {
            z_db: z_db.unwrap_or("main").to_owned(),
            z_obj: None,
            p_check: None,
            check_cols: Vec::new(),
            check_row: None,
            z_key: None,
            n_key_val: 0,
            z_message: None,
            b_corrupt_schema: false,
            rc: SQLITE_OK,
            z_err: None,
            z_test_sql: None,
        })
    }

    /// `sqlite3_intck_close(p)`.
    pub fn close(self, db: &Connection) {
        if let Some(s) = self.p_check {
            let _ = s.finalize();
        }
        let _ = register(db, false);
    }

    /// `intckSaveErrmsg()`: the error becomes the object's (sqlite3_errcode, sqlite3_errmsg).
    fn save_errmsg(&mut self, e: &SqliteError) {
        self.rc = e.code as i32;
        self.z_err = Some(e.message.clone());
    }

    /// `intckPrepare()`.
    fn prepare(&mut self, db: &Connection, z_sql: &str) -> Option<Statement> {
        if self.rc != SQLITE_OK {
            return None;
        }
        match db.prepare(z_sql) {
            Ok(s) => Some(s),
            Err(e) => {
                self.save_errmsg(&e);
                None
            }
        }
    }

    /// `intckFinalize()`, with the error of a failed step as sqlite3_finalize() returns it.
    fn finalize(&mut self, stmt: Option<Statement>, step_err: Option<SqliteError>) {
        let res = match stmt {
            Some(s) => s.finalize(),
            None => Ok(()),
        };
        let err = step_err.or(res.err());
        if self.rc == SQLITE_OK
            && let Some(e) = err
        {
            self.save_errmsg(&e);
        }
    }

    /// One step of `stmt`: the row, or the error to give to [`Self::finalize`].
    fn step_row(stmt: Option<&mut Statement>) -> (Option<Vec<Value>>, Option<SqliteError>) {
        match stmt.map(Statement::step) {
            Some(Ok(StepResult::Row(row))) => (Some(row.into_values()), None),
            Some(Err(e)) => (None, Some(e)),
            _ => (None, None),
        }
    }

    /// `intckExec()`.
    fn exec(&mut self, db: &Connection, z_sql: &str) {
        let mut stmt = self.prepare(db, z_sql);
        let (_, err) = if self.rc == SQLITE_OK { Self::step_row(stmt.as_mut()) } else { (None, None) };
        self.finalize(stmt, err);
    }

    /// `intckMprintf()`: NULL while the object holds an error.
    fn mprintf(&self, fmt: &str, args: &[Arg<'_>]) -> Option<String> {
        (self.rc == SQLITE_OK).then(|| mprintf(fmt, args))
    }

    /// `intckSaveKey()`: the vector key that restarts the current check, in `z_key`.
    fn save_key(&mut self, db: &Connection) {
        let mut p_xinfo = self.prepare(
            db,
            &mprintf(
                // sqlite3intck.c:182 (C 247022b): one '0'/'1' (DESC) per key value: the indexed
                // columns, then the rowid or every column of a WITHOUT ROWID primary key.
                concat!(
                    "WITH x AS (SELECT * FROM pragma_index_xinfo(%Q, %Q)) ",
                    "SELECT group_concat(d, '') FROM (",
                    "  SELECT x.desc AS d, 0 AS g, x.seqno AS o FROM x WHERE x.key",
                    "  UNION ALL",
                    "  SELECT '0', 1, 0 FROM x WHERE x.cid=-1",
                    "  UNION ALL",
                    "  SELECT k.desc, 1, k.seqno",
                    "    FROM %Q.sqlite_schema s, pragma_index_list(s.tbl_name, %Q) l,",
                    "         pragma_index_xinfo(l.name, %Q) k",
                    "   WHERE s.type='table' AND s.name=(SELECT tbl_name FROM",
                    "           %Q.sqlite_schema WHERE type='index' AND name=%Q)",
                    "     AND l.origin='pk' AND k.key",
                    "     AND NOT EXISTS(SELECT 1 FROM x WHERE x.cid=-1)",
                    "  ORDER BY 2, 3",
                    ") WHERE EXISTS(SELECT 1 FROM %Q.sqlite_schema",
                    "               WHERE type='index' AND name=%Q)"
                ),
                &[
                    Arg::Q(self.z_obj.as_deref()),
                    Arg::Q(Some(&self.z_db)),
                    Arg::Q(Some(&self.z_db)),
                    Arg::Q(Some(&self.z_db)),
                    Arg::Q(Some(&self.z_db)),
                    Arg::Q(Some(&self.z_db)),
                    Arg::Q(self.z_obj.as_deref()),
                    Arg::Q(Some(&self.z_db)),
                    Arg::Q(self.z_obj.as_deref()),
                ],
            ),
        );
        let mut z_dir: Option<String> = None;
        let mut xinfo_err = None;
        if self.rc == SQLITE_OK {
            let (row, err) = Self::step_row(p_xinfo.as_mut());
            xinfo_err = err;
            z_dir = row.and_then(|r| match r.into_iter().next() {
                None | Some(Value::Null) => None,
                Some(v) => Some(v.to_text_lossy()),
            });
        }
        let n_key_val = usize::try_from(self.n_key_val).unwrap_or(0);
        let row = self.check_row.clone().unwrap_or_default();
        let col_name = |i: usize| self.check_cols.get(i).cloned().unwrap_or_default();
        let mut z_sql: Option<String> = None;
        match &z_dir {
            None => {
                // (a table: no DESC columns or NULL values in its key)
                let mut z_sep = "SELECT '(' || ";
                for _ in 0..n_key_val {
                    z_sql = self.mprintf("%z%squote(?)", &[Arg::S(z_sql.as_deref()), Arg::S(Some(z_sep))]);
                    z_sep = " || ', ' || ";
                }
                z_sql = self.mprintf("%z || ')'", &[Arg::S(z_sql.as_deref())]);
            }
            Some(z_dir) => {
                let dir = z_dir.as_bytes();
                for ii in (1..=n_key_val).rev() {
                    let b_last_is_desc = dir.get(ii - 1) == Some(&b'1');
                    let b_last_is_null = matches!(row.get(ii), Some(Value::Null) | None);
                    let z_last = col_name(ii);
                    let mut z_where = if b_last_is_null {
                        if b_last_is_desc {
                            continue;
                        }
                        self.mprintf("'%s IS NOT NULL'", &[Arg::S(Some(&z_last))])
                    } else {
                        let z_op = if b_last_is_desc { "<" } else { ">" };
                        self.mprintf(
                            "'%s %s ' || quote(?%d)",
                            &[Arg::S(Some(&z_last)), Arg::S(Some(z_op)), Arg::D(ii as i64)],
                        )
                    };
                    if ii > 1 {
                        let mut z_lhs: Option<String> = None;
                        let mut z_rhs: Option<String> = None;
                        let (mut z_lhs_sep, mut z_rhs_sep) = ("", "");
                        for jj in 0..ii - 1 {
                            let z_alias = col_name(jj + 1);
                            z_lhs = self.mprintf(
                                "%z%s%s",
                                &[Arg::S(z_lhs.as_deref()), Arg::S(Some(z_lhs_sep)), Arg::S(Some(&z_alias))],
                            );
                            z_rhs = self.mprintf(
                                "%z%squote(?%d)",
                                &[Arg::S(z_rhs.as_deref()), Arg::S(Some(z_rhs_sep)), Arg::D(jj as i64 + 1)],
                            );
                            z_lhs_sep = ",";
                            z_rhs_sep = " || ',' || ";
                        }
                        z_where = self.mprintf(
                            "'(%z) IS (' || %z || ') AND ' || %z",
                            &[Arg::S(z_lhs.as_deref()), Arg::S(z_rhs.as_deref()), Arg::S(z_where.as_deref())],
                        );
                    }
                    z_where = self.mprintf("'WHERE ' || %z", &[Arg::S(z_where.as_deref())]);
                    let sep = if z_sql.is_none() { "VALUES" } else { ",\n      " };
                    z_sql = self.mprintf(
                        "%z%s(quote( %z ) )",
                        &[Arg::S(z_sql.as_deref()), Arg::S(Some(sep)), Arg::S(z_where.as_deref())],
                    );
                }
                z_sql = self.mprintf(
                    "WITH wc(q) AS (\n%z\n)SELECT 'VALUES' || group_concat('(' || q || ')', ',\n      ') FROM wc",
                    &[Arg::S(z_sql.as_deref())],
                );
            }
        }
        let mut stmt = z_sql.and_then(|sql| self.prepare(db, &sql));
        if self.rc == SQLITE_OK {
            if let Some(s) = stmt.as_mut() {
                for ii in 0..n_key_val {
                    let _ = s.bind(ii + 1, row.get(ii + 1).cloned().unwrap_or(Value::Null));
                }
            }
            let (r, err) = Self::step_row(stmt.as_mut());
            if let Some(r) = r {
                let key = match r.into_iter().next() {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(v.to_text_lossy()),
                };
                self.z_key = self.mprintf("%s", &[Arg::S(key.as_deref())]);
            }
            self.finalize(stmt, err);
        }
        self.finalize(p_xinfo, xinfo_err);
    }

    /// `intckFindObject()`: the next table or index to check, in `z_obj`.
    fn find_object(&mut self, db: &Connection) {
        let z_prev = self.z_obj.take();
        let sql = mprintf(
            "WITH tables(table_name) AS (  SELECT name  FROM %Q.sqlite_schema WHERE (type='table' OR type='index') AND rootpage  UNION ALL   SELECT 'sqlite_schema')SELECT table_name FROM tables WHERE ?1 IS NULL OR table_name%s?1 ORDER BY 1",
            &[Arg::Q(Some(&self.z_db)), Arg::S(Some(if self.z_key.is_some() { ">=" } else { ">" }))],
        );
        let mut stmt = self.prepare(db, &sql);
        let mut err = None;
        if self.rc == SQLITE_OK {
            if let Some(s) = stmt.as_mut() {
                let _ = s.bind(1, z_prev.clone().map_or(Value::Null, Value::Text));
            }
            let (row, e) = Self::step_row(stmt.as_mut());
            err = e;
            if let Some(r) = row {
                let name = match r.into_iter().next() {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(v.to_text_lossy()),
                };
                self.z_obj = self.mprintf("%s", &[Arg::S(name.as_deref())]);
            }
        }
        self.finalize(stmt, err);
        // (a new object: the previous key value is cleared)
        if stricmp_ne(self.z_obj.as_deref(), z_prev.as_deref()) {
            self.z_key = None;
        }
    }

    /// `intckGetAutoIndex()`.
    fn get_auto_index(&mut self, db: &Connection) -> bool {
        let mut stmt = self.prepare(db, "PRAGMA automatic_index");
        let (row, err) = if self.rc == SQLITE_OK { Self::step_row(stmt.as_mut()) } else { (None, None) };
        let b_ret = row.and_then(|r| r.into_iter().next()).is_some_and(|v| v.to_integer_lossy() as i32 != 0);
        self.finalize(stmt, err);
        b_ret
    }

    /// `intckIsIndex()`.
    fn is_index(&mut self, db: &Connection, z_obj: &str) -> bool {
        let sql = mprintf(
            "SELECT 1 FROM %Q.sqlite_schema WHERE name=%Q AND type='index'",
            &[Arg::Q(Some(&self.z_db)), Arg::Q(Some(z_obj))],
        );
        let mut stmt = self.prepare(db, &sql);
        let (row, err) = if self.rc == SQLITE_OK { Self::step_row(stmt.as_mut()) } else { (None, None) };
        self.finalize(stmt, err);
        row.is_some()
    }

    /// `intckCheckObjectSql()`: the statement that checks `z_obj` from the vector key
    /// `z_prev`, and its number of key values (`None` when no row set *pnKeyVal).
    fn check_object_sql(&mut self, db: &Connection, z_obj: &str, z_prev: Option<&str>) -> (Option<String>, Option<i32>) {
        let b_auto_index = self.get_auto_index(db);
        if b_auto_index {
            self.exec(db, "PRAGMA automatic_index = 0");
        }
        let b_is_index = self.is_index(db, z_obj);
        let sql = if b_is_index {
            mprintf(
                INDEX_CHECK_FMT,
                &[
                    Arg::Q(Some(&self.z_db)),
                    Arg::Q(Some(&self.z_db)),
                    Arg::Q(Some(z_obj)),
                    Arg::Q(Some(z_obj)),
                    Arg::S(Some(z_prev.unwrap_or("VALUES('')"))),
                    Arg::S(Some(Z_COMMON)),
                ],
            )
        } else {
            mprintf(
                TABLE_CHECK_FMT,
                &[Arg::Q(Some(&self.z_db)), Arg::Q(Some(z_obj)), Arg::Q(z_prev), Arg::S(Some(Z_COMMON))],
            )
        };
        let mut stmt = self.prepare(db, &sql);
        let mut z_ret = None;
        let mut n_key_val = None;
        let mut err = None;
        if self.rc == SQLITE_OK {
            loop {
                let (row, e) = Self::step_row(stmt.as_mut());
                err = e;
                let Some(r) = row else { break };
                let text = match r.first() {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(v.to_text_lossy()),
                };
                z_ret = self.mprintf("%s", &[Arg::S(text.as_deref())]);
                n_key_val = Some(r.get(1).map_or(0, |v| v.to_integer_lossy() as i32));
                if err.is_some() {
                    break;
                }
            }
        }
        self.finalize(stmt, err);
        if b_auto_index {
            self.exec(db, "PRAGMA automatic_index = 1");
        }
        (z_ret, n_key_val)
    }

    /// `sqlite3_intck_step(p)`.
    pub fn step(&mut self, db: &Connection) -> i32 {
        if self.rc == SQLITE_OK {
            self.z_message = None;
            if self.b_corrupt_schema {
                self.rc = SQLITE_DONE;
            } else if self.p_check.is_none() {
                self.find_object(db);
                if self.rc == SQLITE_OK {
                    if let Some(z_obj) = self.z_obj.clone() {
                        let z_key = self.z_key.clone();
                        let (z_sql, n_key_val) = self.check_object_sql(db, &z_obj, z_key.as_deref());
                        if let Some(n) = n_key_val {
                            self.n_key_val = n;
                        }
                        self.p_check = z_sql.and_then(|sql| self.prepare(db, &sql));
                        self.check_cols = self.p_check.as_ref().map(|s| s.column_names().to_vec()).unwrap_or_default();
                        self.check_row = None;
                        self.z_key = None;
                    } else {
                        self.rc = SQLITE_DONE;
                    }
                } else if self.rc == SQLITE_CORRUPT {
                    self.rc = SQLITE_OK;
                    self.z_message = Some("corruption found while reading database schema".to_owned());
                    self.b_corrupt_schema = true;
                }
            }
            if self.p_check.is_some() {
                let (row, err) = Self::step_row(self.p_check.as_mut());
                if row.is_some() {
                    self.check_row = row;
                } else {
                    let stmt = self.p_check.take();
                    self.check_row = None;
                    self.finalize(stmt, err);
                    self.n_key_val = 0;
                    if self.rc == SQLITE_CORRUPT {
                        self.rc = SQLITE_OK;
                        self.z_message = Some(format!(
                            "corruption found while scanning database object {}",
                            self.z_obj.as_deref().unwrap_or("")
                        ));
                    }
                }
            }
        }
        self.rc
    }

    /// `sqlite3_intck_message(p)`: what the last step found wrong, if anything.
    pub fn message(&self) -> Option<String> {
        if let Some(m) = &self.z_message {
            return Some(m.clone());
        }
        if self.p_check.is_some() {
            return match self.check_row.as_ref().and_then(|r| r.first()) {
                None | Some(Value::Null) => None,
                Some(v) => Some(v.to_text_lossy()),
            };
        }
        None
    }

    /// `sqlite3_intck_error(p, &zErr)`.
    pub fn error(&self) -> (i32, Option<String>) {
        (if self.rc == SQLITE_DONE { SQLITE_OK } else { self.rc }, self.z_err.clone())
    }

    /// `sqlite3_intck_unlock(p)`: ends the read transaction, keeping the place to restart.
    pub fn unlock(&mut self, db: &Connection) -> i32 {
        if self.rc == SQLITE_OK && self.p_check.is_some() {
            self.save_key(db);
            let stmt = self.p_check.take();
            self.check_row = None;
            self.finalize(stmt, None);
        }
        self.rc
    }

    /// `sqlite3_intck_test_sql(p, zObj)`.
    pub fn test_sql(&mut self, db: &Connection, z_obj: Option<&str>) -> Option<String> {
        self.z_test_sql = None;
        if let Some(z) = z_obj {
            self.z_test_sql = self.check_object_sql(db, z, None).0;
        } else if let Some(z) = self.z_obj.clone() {
            let key = self.z_key.clone();
            self.z_test_sql = self.check_object_sql(db, &z, key.as_deref()).0;
        }
        self.z_test_sql.clone()
    }
}

/// `zCommon` of intckCheckObjectSql().
const Z_COMMON: &str = concat!(
    ", without_rowid(b) AS (",
    "  SELECT EXISTS (",
    "    SELECT 1 FROM tabname, pragma_index_list(tab, db) AS l",
    "      WHERE origin='pk' ",
    "      AND NOT EXISTS (SELECT 1 FROM sqlite_schema WHERE name=l.name)",
    "  )",
    ")",
    "",
    ", idx_cols(idx_name, idx_ispk, col_name, col_expr, col_alias) AS (",
    "  SELECT l.name, (l.origin=='pk' AND w.b), i.name, COALESCE((",
    "    SELECT parse_create_index(sql, i.seqno) FROM ",
    "    sqlite_schema WHERE name = l.name",
    "  ), format('\"%w\"', i.name) || ' COLLATE ' || quote(i.coll)),",
    "  'c' || row_number() OVER ()",
    "  FROM ",
    "      tabname t,",
    "      without_rowid w,",
    "      pragma_index_list(t.tab, t.db) l,",
    "      pragma_index_xinfo(l.name) i",
    "      WHERE i.key",
    "  UNION ALL",
    "  SELECT '', 1, '_rowid_', '_rowid_', 'r1' FROM without_rowid WHERE b=0",
    ")",
    "",
    "",
    ", tabpk(db, tab, idx, o_pk, i_pk, q_pk, eq_pk, ps_pk, pk_pk, n_pk) AS (",
    "    WITH pkfields(f, a) AS (",
    "      SELECT i.col_name, i.col_alias FROM idx_cols i WHERE i.idx_ispk",
    "    )",
    "    SELECT t.db, t.tab, t.idx, ",
    "           group_concat(a, ', '), ",
    "           group_concat('i.'||quote(f), ', '), ",
    "           group_concat('quote(o.'||a||')', ' || '','' || '),  ",
    "           format('(%s)==(%s)',",
    "               group_concat('o.'||a, ', '), ",
    "               group_concat(format('\"%w\"', f), ', ')",
    "           ),",
    "           group_concat('%s', ','),",
    "           group_concat('quote('||a||')', ', '),  ",
    "           count(*)",
    "    FROM tabname t, pkfields",
    ")",
    "",
    ", idx(name, match_expr, partial, partial_alias, idx_ps, idx_idx) AS (",
    "  SELECT idx_name,",
    "    format('(%s,%s) IS (%s,%s)', ",
    "           group_concat(i.col_expr, ', '), i_pk,",
    "           group_concat('o.'||i.col_alias, ', '), o_pk",
    "    ), ",
    "    parse_create_index(",
    "        (SELECT sql FROM sqlite_schema WHERE name=idx_name), -1",
    "    ),",
    "    'cond' || row_number() OVER ()",
    "    , group_concat('%s', ',')",
    "    , group_concat('quote('||i.col_alias||')', ', ')",
    "  FROM tabpk t, ",
    "       without_rowid w,",
    "       idx_cols i",
    "  WHERE i.idx_ispk==0 ",
    "  GROUP BY idx_name",
    ")",
    "",
    ", wrapper_with(s) AS (",
    "  SELECT 'intck_wrapper AS (\n  SELECT\n    ' || (",
    "      WITH f(a, b) AS (",
    "        SELECT col_expr, col_alias FROM idx_cols",
    "          UNION ALL ",
    "        SELECT partial, partial_alias FROM idx WHERE partial IS NOT NULL",
    "      )",
    "      SELECT group_concat(format('%s AS %s', a, b), ',\n    ') FROM f",
    "    )",
    "    || format('\n  FROM %Q.%Q ', t.db, t.tab)",
    "    || CASE WHEN t.idx IS NULL THEN ",
    "        'NOT INDEXED'",
    "       ELSE",
    "        format('INDEXED BY %Q%s', t.idx, ' WHERE '||i.partial)",
    "       END",
    "    || '\n)'",
    "    FROM tabname t LEFT JOIN idx i ON (i.name=t.idx)",
    ")",
    "",
);

/// The statement intckCheckObjectSql() formats for an index.
const INDEX_CHECK_FMT: &str = concat!(
    "WITH tabname(db, tab, idx) AS (",
    "  SELECT %Q, (SELECT tbl_name FROM %Q.sqlite_schema WHERE name=%Q), %Q ",
    ")",
    "",
    ", whereclause(w_c) AS (%s)",
    "",
    "%s",
    "",
    ", case_statement(c) AS (",
    "  SELECT ",
    "    'CASE WHEN (' || group_concat(col_alias, ', ') || ', 1) IS (\n' ",
    "    || '      SELECT ' || group_concat(col_expr, ', ') || ', 1 FROM '",
    "    || format('%%Q.%%Q NOT INDEXED WHERE %%s\n', t.db, t.tab, p.eq_pk)",
    "    || '    )\n  THEN NULL\n    '",
    "    || 'ELSE format(''surplus entry ('",
    "    ||   group_concat('%%s', ',') || ',' || p.ps_pk",
    "    || ') in index ' || t.idx || ''', ' ",
    "    ||   group_concat('quote('||i.col_alias||')', ', ') || ', ' || p.pk_pk",
    "    || ')'",
    "    || '\n  END AS error_message'",
    "  FROM tabname t, tabpk p, idx_cols i WHERE i.idx_name=t.idx",
    ")",
    "",
    ", thiskey(k, n) AS (",
    "    SELECT group_concat(i.col_alias, ', ') || ', ' || p.o_pk, ",
    "           count(*) + p.n_pk ",
    "    FROM tabpk p, idx_cols i WHERE i.idx_name=p.idx",
    ")",
    "",
    ", main_select(m, n) AS (",
    "  SELECT format(",
    "      'WITH %%s\n' ||",
    "      ', idx_checker AS (\n' ||",
    "      '  SELECT %%s,\n' ||",
    "      '  %%s\n' || ",
    "      '  FROM intck_wrapper AS o\n' ||",
    "      ')\n',",
    "      ww.s, c, t.k",
    "  ), t.n",
    "  FROM case_statement, wrapper_with ww, thiskey t",
    ")",
    "SELECT m || ",
    "    group_concat('SELECT * FROM idx_checker ' || w_c, ' UNION ALL '), n",
    " FROM ",
    "main_select, whereclause ",
);

/// The statement intckCheckObjectSql() formats for a table.
const TABLE_CHECK_FMT: &str = concat!(
    "WITH tabname(db, tab, idx, prev) AS (SELECT %Q, %Q, NULL, %Q)",
    "",
    "%s",
    ", expr(e, p) AS (",
    "  SELECT format('CASE WHEN EXISTS \n",
    "    (SELECT 1 FROM %%Q.%%Q AS i INDEXED BY %%Q WHERE %%s%%s)\n",
    "    THEN NULL\n",
    "    ELSE format(''entry (%%s,%%s) missing from index %%s'', %%s, %%s)\n",
    "  END\n'",
    "    , t.db, t.tab, i.name, i.match_expr, ' AND (' || partial || ')',",
    "      i.idx_ps, t.ps_pk, i.name, i.idx_idx, t.pk_pk),",
    "    CASE WHEN partial IS NULL THEN NULL ELSE i.partial_alias END",
    "  FROM tabpk t, idx i",
    ")",
    ", numbered(ii, cond, e) AS (",
    "  SELECT 0, 'n.ii=0', 'NULL'",
    "    UNION ALL ",
    "  SELECT row_number() OVER (),",
    "      '(n.ii='||row_number() OVER ()||COALESCE(' AND '||p||')', ')'), e",
    "  FROM expr",
    ")",
    ", counter_with(w) AS (",
    "    SELECT 'WITH intck_counter(ii) AS (\n  ' || ",
    "       group_concat('SELECT '||ii, ' UNION ALL\n  ') ",
    "    || '\n)' FROM numbered",
    ")",
    "",
    ", case_statement(c) AS (",
    "    SELECT 'CASE ' || ",
    "    group_concat(format('\n  WHEN %%s THEN (%%s)', cond, e), '') ||",
    "    '\nEND AS error_message'",
    "    FROM numbered",
    ")",
    "",
    ", thiskey(k, n) AS (",
    "    SELECT o_pk || ', ii', n_pk+1 FROM tabpk",
    ")",
    "",
    ", whereclause(w_c) AS (",
    "    SELECT CASE WHEN prev!='' THEN ",
    "    '\nWHERE (' || o_pk ||', n.ii) > ' || prev",
    "    ELSE ''",
    "    END",
    "    FROM tabpk, tabname",
    ")",
    "",
    ", main_select(m, n) AS (",
    "  SELECT format(",
    "      '%%s, %%s\nSELECT %%s,\n%%s\nFROM intck_wrapper AS o",
    ", intck_counter AS n%%s\nORDER BY %%s', ",
    "      w, ww.s, c, thiskey.k, whereclause.w_c, t.o_pk",
    "  ), thiskey.n",
    "  FROM case_statement, tabpk t, counter_with, ",
    "       wrapper_with ww, thiskey, whereclause",
    ")",
    "SELECT m, n FROM main_select",
);
