//! Port of the `unionvtab` half of `ext/misc/unionvtab.c`: read-only access to several rowid
//! tables, possibly in attached databases, as one table. testfixture loads it with
//! `load_static_extension db unionvtab`.
//!
//! Names follow unionvtab.c; the C function each item ports is named in its comment. The C
//! cursor keeps a prepared `sqlite3_stmt` it steps one row at a time; a module here reads
//! through the host context, which returns the rows of a statement at once, so a cursor
//! reads the whole union when it is filtered.

use sqliters_types::{
    ErrorCode, Result, SqliteError, VTabConstraintOp, VTabHostContext, VTabIndexInfo, Value,
    VirtualCursor, VirtualTable, VirtualTableModule, SQLITE_INDEX_SCAN_UNIQUE,
};

/// `UnionSrc`: a source table (a row of the initialization query).
#[derive(Debug, Clone)]
struct UnionSrc {
    /// `zDb`: database containing the source table (`None`: search them all).
    db: Option<String>,
    /// `zTab`
    tab: String,
    /// `iMin`, `iMax`
    min: i64,
    max: i64,
}

/// The `unionvtab` module (`createUnionVtab`: `sqlite3_create_module(db, "unionvtab", ..)`).
#[derive(Debug, Clone, Copy, Default)]
pub struct UnionvtabModule;

/// `sqlite3_unionvtab_init()`: registers `unionvtab` with `db`.
pub fn register_unionvtab(db: &crate::Connection) -> Result<()> {
    db.register_module(std::sync::Arc::new(UnionvtabModule))
}

/// `sqlite3_mprintf("%q")`: the text with every `'` doubled.
fn fmt_q(s: &str) -> String {
    s.replace('\'', "''")
}

/// `sqlite3_mprintf("%Q")`: a quoted SQL literal (`NULL` for no text).
fn fmt_big_q(s: Option<&str>) -> String {
    match s {
        Some(s) => format!("'{}'", fmt_q(s)),
        None => "NULL".to_owned(),
    }
}

/// `unionDequote(z)`: dequote the argument when it starts with one of the four SQL quote
/// characters.
fn union_dequote(z: &str) -> String {
    let b = z.as_bytes();
    let Some(&first) = b.first() else {
        return z.to_owned();
    };
    if !matches!(first, b'[' | b'\'' | b'"' | b'`') {
        return z.to_owned();
    }
    let q = if first == b'[' { b']' } else { first };
    let mut out = Vec::new();
    let mut i = 1;
    while i < b.len() {
        if b[i] == q {
            if b.get(i + 1) != Some(&q) {
                break;
            }
            i += 2;
            out.push(q);
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `unionPrepare()`'s message for a statement that failed.
fn sql_error(e: SqliteError) -> SqliteError {
    SqliteError::with_extended(e.extended_code, format!("sql error: {}", e.message))
}

fn text_of(v: &Value) -> Option<String> {
    (!v.is_null()).then(|| v.to_text_lossy())
}

impl UnionvtabModule {
    /// `unionConnect()` (unionvtab, not swarmvtab)
    fn connect_impl(ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        let err = |m: String| SqliteError::new(ErrorCode::Error, m);
        if !ctx.db_name().eq_ignore_ascii_case("temp") {
            // unionvtab tables may only be created in the temp schema
            return Err(err("unionvtab tables must be created in TEMP schema".to_owned()));
        }
        if args.len() != 1 {
            return Err(err("wrong number of arguments for unionvtab".to_owned()));
        }
        // Instead of executing the statement directly, sort the results by the "minimum
        // rowid" field: it makes it easier to check that there are no rowid range overlaps
        // between source tables and that the aSrc[] array is always sorted by rowid.
        let sql = format!("SELECT * FROM ({}) ORDER BY 3", union_dequote(&args[0]));
        let rows = ctx.query_sql(&sql, &[]).map_err(sql_error)?;
        let mut src: Vec<UnionSrc> = Vec::new();
        for row in &rows {
            let db = row.first().and_then(text_of);
            let tab = row.get(1).and_then(text_of);
            let min = row.get(2).map_or(0, Value::to_integer_lossy);
            let max = row.get(3).map_or(0, Value::to_integer_lossy);
            // Check for problems with the specified range of rowids
            if max < min || src.last().is_some_and(|l| min <= l.max) {
                return Err(err("rowid range mismatch error".to_owned()));
            }
            src.push(UnionSrc { db, tab: tab.unwrap_or_default(), min, max });
        }
        // It is an error if the SELECT statement returned zero rows. If only because there
        // is no way to determine the schema of the virtual table in this case.
        if src.is_empty() {
            return Err(err("no source tables configured".to_owned()));
        }
        // Verify that all source tables exist and have compatible schemas
        Self::source_check(ctx, &src)?;
        // Compose a CREATE TABLE statement and pass it to declare_vtab()
        let first = &src[0];
        let decl_sql = format!(
            "SELECT 'CREATE TABLE xyz('|| group_concat(quote(name) || ' ' || type, ', ')|| ')',\
             max((cid+1) * (type='INTEGER' COLLATE nocase AND pk=1))-1 \
             FROM pragma_table_info({}, ?)",
            fmt_big_q(Some(&first.tab))
        );
        let rows = ctx
            .query_sql(&decl_sql, &[first.db.clone().map_or(Value::Null, Value::Text)])
            .map_err(sql_error)?;
        let mut i_pk = 0i64;
        if let Some(row) = rows.first() {
            if let Some(decl) = row.first().and_then(text_of) {
                ctx.declare_vtab(&decl)?;
            } else {
                // sqlite3_declare_vtab(db, NULL)
                ctx.declare_vtab("")?;
            }
            i_pk = row.get(1).map_or(0, Value::to_integer_lossy);
        }
        Ok(Box::new(UnionTable { i_pk: i_pk as i32, src }))
    }

    /// `unionIsIntkeyTable()`
    fn is_intkey_table(ctx: &mut dyn VTabHostContext, src: &UnionSrc) -> Result<()> {
        let bad = match ctx.table_column_metadata(src.db.as_deref(), &src.tab, "_rowid_") {
            Err(e) if e.code == ErrorCode::Error => true,
            Err(e) => return Err(e),
            Ok((ty, pk)) => !pk || !ty.as_deref().unwrap_or("").eq_ignore_ascii_case("integer"),
        };
        if bad {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!(
                    "no such rowid table: {}{}{}",
                    src.db.as_deref().unwrap_or(""),
                    if src.db.is_some() { "." } else { "" },
                    src.tab
                ),
            ));
        }
        Ok(())
    }

    /// `unionSourceToStr()`: the column names and types of a source table, after checking
    /// that it is a rowid table.
    fn source_to_str(ctx: &mut dyn VTabHostContext, src: &UnionSrc) -> Result<Option<String>> {
        Self::is_intkey_table(ctx, src)?;
        let rows = ctx
            .query_sql(
                "SELECT group_concat(quote(name) || '.' || quote(type)) FROM pragma_table_info(?, ?)",
                &[Value::Text(src.tab.clone()), src.db.clone().map_or(Value::Null, Value::Text)],
            )
            .map_err(sql_error)?;
        Ok(rows.first().and_then(|r| r.first()).and_then(text_of))
    }

    /// `unionSourceCheck()`: all source tables exist and have the same column names and
    /// datatypes.
    fn source_check(ctx: &mut dyn VTabHostContext, src: &[UnionSrc]) -> Result<()> {
        let z0 = Self::source_to_str(ctx, &src[0])?;
        for s in &src[1..] {
            let z = Self::source_to_str(ctx, s)?;
            // sqlite3_stricmp(): NULL sorts before every string
            let same = match (&z, &z0) {
                (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                (None, None) => true,
                _ => false,
            };
            if !same {
                return Err(SqliteError::new(ErrorCode::Error, "source table schema mismatch"));
            }
        }
        Ok(())
    }
}

impl VirtualTableModule for UnionvtabModule {
    fn name(&self) -> &str {
        "unionvtab"
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn create(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        Self::connect_impl(ctx, args)
    }

    fn connect(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        Self::connect_impl(ctx, args)
    }
}

/// `UnionTab`
struct UnionTable {
    /// `iPK`: INTEGER PRIMARY KEY column, or -1
    i_pk: i32,
    /// `aSrc`: source tables, sorted by rowid
    src: Vec<UnionSrc>,
}

impl VirtualTable for UnionTable {
    /// `unionBestIndex()`
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        let (mut i_eq, mut i_lt, mut i_gt) = (None, None, None);
        for (i, p) in info.constraints.iter().enumerate() {
            if p.usable && (p.i_column < 0 || p.i_column == self.i_pk) {
                match p.op {
                    VTabConstraintOp::Eq => i_eq = Some(i),
                    VTabConstraintOp::Le | VTabConstraintOp::Lt => i_lt = Some(i),
                    VTabConstraintOp::Ge | VTabConstraintOp::Gt => i_gt = Some(i),
                    _ => {}
                }
            }
        }
        if let Some(i) = i_eq {
            info.estimated_rows = 1;
            info.idx_flags = SQLITE_INDEX_SCAN_UNIQUE;
            info.estimated_cost = 3.0;
            info.idx_num = i32::from(VTabConstraintOp::Eq.c_code());
            info.constraint_usage[i].argv_index = 1;
            info.constraint_usage[i].omit = true;
        } else {
            let mut i_cons = 1;
            let mut idx_num = 0i32;
            let mut n_row: i64 = 1_000_000;
            if let Some(i) = i_lt {
                n_row /= 2;
                info.constraint_usage[i].argv_index = i_cons;
                i_cons += 1;
                info.constraint_usage[i].omit = true;
                idx_num |= i32::from(info.constraints[i].op.c_code());
            }
            if let Some(i) = i_gt {
                n_row /= 2;
                info.constraint_usage[i].argv_index = i_cons;
                info.constraint_usage[i].omit = true;
                idx_num |= i32::from(info.constraints[i].op.c_code());
            }
            info.estimated_rows = n_row;
            info.estimated_cost = 3.0 * n_row as f64;
            info.idx_num = idx_num;
        }
        Ok(())
    }

    /// `unionOpen()`
    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(UnionCursor { src: self.src.clone(), rows: Vec::new(), pos: 0, active: false }))
    }
}

/// `UnionCsr`
struct UnionCursor {
    src: Vec<UnionSrc>,
    /// The rows of the union (`rowid, *`) and the one the cursor is on.
    rows: Vec<Vec<Value>>,
    pos: usize,
    /// `pStmt!=0`
    active: bool,
}

impl VirtualCursor for UnionCursor {
    /// `unionFilter()`
    fn filter(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        let (eq, le, lt, ge, gt) = (
            i32::from(VTabConstraintOp::Eq.c_code()),
            i32::from(VTabConstraintOp::Le.c_code()),
            i32::from(VTabConstraintOp::Lt.c_code()),
            i32::from(VTabConstraintOp::Ge.c_code()),
            i32::from(VTabConstraintOp::Gt.c_code()),
        );
        let mut i_min = i64::MIN;
        let mut i_max = i64::MAX;
        let mut b_zero = false;
        if idx_num == eq {
            i_min = args.first().map_or(0, Value::to_integer_lossy);
            i_max = i_min;
        } else {
            if idx_num & (le | lt) != 0 {
                i_max = args.first().map_or(0, Value::to_integer_lossy);
                if idx_num & lt != 0 {
                    if i_max == i64::MIN {
                        b_zero = true;
                    } else {
                        i_max -= 1;
                    }
                }
            }
            if idx_num & (ge | gt) != 0 {
                i_min = args.last().map_or(0, Value::to_integer_lossy);
                if idx_num & gt != 0 {
                    if i_min == i64::MAX {
                        b_zero = true;
                    } else {
                        i_min += 1;
                    }
                }
            }
        }
        // unionFinalizeCsrStmt()
        self.rows.clear();
        self.pos = 0;
        self.active = false;
        if b_zero {
            return Ok(());
        }
        let mut sql = String::new();
        for s in &self.src {
            if i_min > s.max || i_max < s.min {
                continue;
            }
            if !sql.is_empty() {
                sql.push_str(" UNION ALL ");
            }
            sql.push_str("SELECT rowid, * FROM ");
            if let Some(db) = &s.db {
                sql.push_str(&format!("'{}'.", fmt_q(db)));
            }
            sql.push_str(&fmt_big_q(Some(&s.tab)));
            if i_min == i_max {
                sql.push_str(&format!(" WHERE rowid={i_min}"));
            } else {
                let mut where_ = "WHERE";
                if i_min != i64::MIN && i_min > s.min {
                    sql.push_str(&format!(" WHERE rowid>={i_min}"));
                    where_ = "AND";
                }
                if i_max != i64::MAX && i_max < s.max {
                    sql.push_str(&format!(" {where_} rowid<={i_max}"));
                }
            }
        }
        if sql.is_empty() {
            return Ok(());
        }
        self.rows = ctx.query_sql(&sql, &[]).map_err(sql_error)?;
        self.active = !self.rows.is_empty();
        Ok(())
    }

    /// `unionNext()`
    fn next(&mut self) -> Result<()> {
        self.pos += 1;
        if self.pos >= self.rows.len() {
            self.rows.clear();
            self.active = false;
        }
        Ok(())
    }

    /// `unionEof()`
    fn eof(&self) -> bool {
        !self.active
    }

    /// `unionColumn()`
    fn column(&self, col_idx: usize) -> Result<Value> {
        Ok(self.rows[self.pos].get(col_idx + 1).cloned().unwrap_or(Value::Null))
    }

    /// `unionRowid()`
    fn rowid(&self) -> Result<i64> {
        Ok(self.rows[self.pos][0].to_integer_lossy())
    }
}
