//! FTS3 and FTS4 (`ext/fts3/`): the virtual table modules `fts3` and `fts4`.
//!
//! The port follows the C files: `fts3.c` is this file, `eval.rs` and `util.rs`;
//! `fts3_write.c` is `table.rs` and `segment.rs`; `fts3_expr.c` is `expr.rs`;
//! `fts3_tokenizer*.c` is `tokenizer.rs`. The shadow tables (`%_content`, `%_segments`,
//! `%_segdir`, `%_docsize`, `%_stat`) are read and written through SQL run on the host.
#![forbid(unsafe_code)]

mod aux;
mod auxtab;
mod eval;
mod expr;
mod incrmerge;
mod porter;
mod unicode;
mod test;
mod segment;
mod special;
mod table;
mod tokterm;
mod tokenizer;
mod util;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use sqliters_types::{
    ErrorCode, Result, SqliteError, VTabConfigOption, VTabConstraintOp,
    VTabHostContext, VTabIndexInfo, VTabRiskFlags, VTabUpdateOperation, Value, VirtualCursor,
    VirtualTable, VirtualTableModule, RuntimeValue, VTabScalarFunction, SQLITE_INDEX_SCAN_UNIQUE,
};

use self::eval::{Eval, eval_restart_incr, eval_start};
use self::expr::{ExprTree, expr_parse};
use self::table::*;
use self::tokenizer::{TokenizerRegistry, dequote, init_tokenizer, is_id_char, next_token};

pub use self::expr::ENABLE_PARENTHESES as FTS3_ENABLE_PARENTHESES;
pub use self::tokenizer::TokenizerRegistry as Fts3TokenizerRegistry;
pub use self::auxtab::Fts4AuxModule;
pub use self::tokterm::{Fts3TokModule, Fts4TermModule};
pub use self::test::{fts3_test_tokenizer_blob, NearPhrase, fts3_exprtest, fts3_near_match_counts, fts3_test_varint, fts3_tokenizer_test_tokens};

const FTS3_FULLSCAN_SEARCH: i32 = 0;
const FTS3_DOCID_SEARCH: i32 = 1;
const FTS3_FULLTEXT_SEARCH: i32 = 2;
const FTS3_HAVE_LANGID: i32 = 0x00010000;
const FTS3_HAVE_DOCID_GE: i32 = 0x00020000;
const FTS3_HAVE_DOCID_LE: i32 = 0x00040000;

fn err(msg: impl Into<String>) -> SqliteError {
    SqliteError::new(ErrorCode::Error, msg)
}

/// The modules `fts3` and `fts4` of a connection share a tokenizer registry
/// (`Fts3HashWrapper`).
pub struct Fts3Module {
    fts4: bool,
    registry: Arc<TokenizerRegistry>,
}

impl Fts3Module {
    /// `sqlite3Fts3Init`: the `fts3` and `fts4` modules of one connection.
    pub fn pair() -> (Self, Self) {
        Self::pair_with(Arc::new(TokenizerRegistry::new()))
    }

    /// [`Self::pair`] over the tokenizer registry of the connection.
    pub fn pair_with(registry: Arc<TokenizerRegistry>) -> (Self, Self) {
        (
            Self { fts4: false, registry: Arc::clone(&registry) },
            Self { fts4: true, registry },
        )
    }
}

/// The lock of a table entered from the callback of the same table (a statement of the
/// content table running inside xFilter, xNext, xUpdate): C finds `bLock` set and returns
/// SQLITE_ERROR; here the guard is held by that callback.
fn lock_unless_locked(st: &Mutex<Fts3Table>) -> Result<MutexGuard<'_, Fts3Table>> {
    match st.try_lock() {
        Ok(g) => Ok(g),
        Err(std::sync::TryLockError::Poisoned(e)) => Ok(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => Err(err("SQL logic error")),
    }
}

fn lock(st: &Mutex<Fts3Table>) -> MutexGuard<'_, Fts3Table> {
    st.lock().unwrap_or_else(|e| e.into_inner())
}

/// `fts3IsSpecialColumn` (fts3.c:321): `(nKey, value)` for `key=value`.
fn is_special_column(z: &str) -> Option<(usize, String)> {
    let i = z.find('=')?;
    let v = dequote(z[i + 1..].as_bytes());
    Some((i, String::from_utf8_lossy(&v).into_owned()))
}

/// `fts3PrefixParameter` (fts3.c:462)
fn prefix_parameter(param: Option<&str>) -> std::result::Result<Vec<Fts3Index>, ()> {
    let mut n_index = 1usize;
    if let Some(p) = param {
        if !p.is_empty() {
            n_index += 1 + p.bytes().filter(|&c| c == b',').count();
        }
    }
    let mut idx: Vec<Fts3Index> = (0..n_index).map(|_| Fts3Index::default()).collect();
    if let Some(p) = param {
        let pb = p.as_bytes();
        let mut pos = 0usize;
        let mut n = n_index;
        let mut i = 1;
        while i < n {
            // fts3GobbleInt (fts3.c:1006): sqlite3Fts3ReadInt returns -1 for a value above
            // 0x7FFFFFFF; nInt stays 0 and `*pp += nByte` steps back one byte
            let mut v: u64 = 0;
            let mut nbyte: i64 = 0;
            let mut overflow = false;
            while pos as i64 + nbyte < pb.len() as i64 && pb[(pos as i64 + nbyte) as usize].is_ascii_digit() {
                v = v * 10 + (pb[(pos as i64 + nbyte) as usize] - b'0') as u64;
                if v > 0x7FFFFFFF {
                    overflow = true;
                    break;
                }
                nbyte += 1;
            }
            if overflow {
                nbyte = -1;
                v = 0;
            }
            let step = if nbyte < 0 { 0 } else { nbyte as usize + 1 };
            if nbyte == 0 {
                return Err(());
            }
            let mut n_prefix = v as i32;
            if n_prefix > 10_000_000 {
                n_prefix = 0;
            }
            if n_prefix == 0 {
                n -= 1;
                i -= 1;
            } else {
                idx[i].n_prefix = n_prefix;
            }
            pos += step; // `*pp += nByte` then `p++`
            i += 1;
        }
        idx.truncate(n);
    }
    Ok(idx)
}

impl Fts3Module {
    /// `fts3InitVtab` (fts3.c:555)
    fn init_vtab(
        &self,
        is_create: bool,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        let is_fts4 = self.fts4;
        let mut tokenizer = None;
        let mut b_no_docsize = false;
        let mut b_desc_idx = false;
        let mut z_prefix: Option<String> = None;
        let mut z_compress: Option<String> = None;
        let mut z_uncompress: Option<String> = None;
        let mut z_content: Option<String> = None;
        let mut z_languageid: Option<String> = None;
        let mut az_notindexed: Vec<Option<String>> = Vec::new();
        let mut a_col: Vec<String> = Vec::new();
        for z in args {
            let zb = z.as_bytes();
            if tokenizer.is_none()
                && zb.len() > 8
                && zb[..8].eq_ignore_ascii_case(b"tokenize")
                && !is_id_char(zb[8])
            {
                tokenizer = Some(init_tokenizer(&self.registry, &z[9..])?);
            } else if let Some((n_key, val)) = is_special_column(z).filter(|_| is_fts4) {
                const OPTS: [&str; 8] =
                    ["matchinfo", "prefix", "compress", "uncompress", "order", "content", "languageid", "notindexed"];
                let key = &z[..n_key];
                let i_opt = OPTS.iter().position(|o| o.len() == n_key && key.eq_ignore_ascii_case(o));
                match i_opt {
                    Some(0) => {
                        if !val.eq_ignore_ascii_case("fts3") {
                            return Err(err(format!("unrecognized matchinfo: {val}")));
                        }
                        b_no_docsize = true;
                    }
                    Some(1) => z_prefix = Some(val),
                    Some(2) => z_compress = Some(val),
                    Some(3) => z_uncompress = Some(val),
                    Some(4) => {
                        if !val.eq_ignore_ascii_case("asc") && !val.eq_ignore_ascii_case("desc") {
                            return Err(err(format!("unrecognized order: {val}")));
                        }
                        b_desc_idx = val.starts_with('d') || val.starts_with('D');
                    }
                    Some(5) => z_content = Some(val),
                    Some(6) => z_languageid = Some(val),
                    Some(7) => az_notindexed.push(Some(val)),
                    _ => return Err(err(format!("unrecognized parameter: {z}"))),
                }
            } else {
                a_col.push(z.clone());
            }
        }
        if z_content.is_some() {
            z_compress = None;
            z_uncompress = None;
            if a_col.is_empty() {
                // fts3ContentColumns (fts3.c:1125, trunk 5f02040): prepare with
                // SQLITE_PREPARE_FROM_DDL (0x20) so content= obeys schema safety rules.
                const SQLITE_PREPARE_FROM_DDL: u32 = 0x20;
                let db = ctx.db_name().to_owned();
                let zc = z_content.as_deref().unwrap();
                let sel = format!("SELECT * FROM {}.{} LIMIT 0", sq(&db), sq(zc));
                ctx.prepare_check_flags(&sel, SQLITE_PREPARE_FROM_DDL)?;
                let info = ctx.query_sql(&format!("PRAGMA {}.table_info({})", sq(&db), sq(zc)), &[])?;
                for row in info {
                    if let Some(Value::Text(name)) = row.get(1) {
                        a_col.push(name.clone());
                    }
                }
                if let Some(lang) = &z_languageid {
                    if let Some(j) = a_col.iter().position(|c| c.eq_ignore_ascii_case(lang)) {
                        a_col.remove(j);
                    }
                }
            }
        }
        if a_col.is_empty() {
            a_col.push("content".to_owned());
        }
        let tokenizer = match tokenizer {
            Some(t) => t,
            None => init_tokenizer(&self.registry, "simple")?,
        };
        let mut indexes = prefix_parameter(z_prefix.as_deref())
            .map_err(|_| err(format!("error parsing prefix parameter: {}", z_prefix.as_deref().unwrap_or(""))))?;
        let _ = &mut indexes;
        let db = ctx.db_name().to_owned();
        let name = ctx.table_name().to_owned();
        // column names: the first token of each declaration, dequoted
        let mut az_column: Vec<String> = Vec::new();
        for c in &a_col {
            let cb = c.as_bytes();
            let n = match next_token(cb, 0) {
                Some((s, n)) => &cb[s..s + n],
                None => &cb[0..0],
            };
            az_column.push(String::from_utf8_lossy(&dequote(n)).into_owned());
        }
        let n_col = az_column.len();
        let mut ab_notindexed = vec![false; n_col];
        for (i_col, col) in az_column.iter().enumerate() {
            for nz in &mut az_notindexed {
                if let Some(z) = nz {
                    if z.len() == col.len() && z.eq_ignore_ascii_case(col) {
                        ab_notindexed[i_col] = true;
                        *nz = None;
                    }
                }
            }
        }
        let mut rc_err: Option<SqliteError> = None;
        for nz in az_notindexed.iter().flatten() {
            rc_err = Some(err(format!("no such column: {nz}")));
        }
        if rc_err.is_none() && z_compress.is_none() != z_uncompress.is_none() {
            let miss = if z_compress.is_none() { "compress" } else { "uncompress" };
            rc_err = Some(err(format!("missing {miss} parameter in fts4 constructor")));
        }
        if let Some(e) = rc_err {
            return Err(e);
        }
        let mut t = Fts3Table {
            db: db.clone(),
            name: name.clone(),
            az_column,
            ab_notindexed,
            tokenizer,
            content_tbl: z_content,
            languageid: z_languageid,
            n_autoincrmerge: 0xff,
            n_leaf_add: 0,
            b_lock: 0,
            n_write: 0,
            z_read_exprlist: String::new(),
            z_write_exprlist: String::new(),
            n_node_size: 0,
            b_fts4: is_fts4,
            b_has_stat: is_fts4 as u8,
            b_has_docsize: is_fts4 && !b_no_docsize,
            b_desc_idx,
            b_ignore_savepoint: false,
            n_pgsz: 0,
            i_savepoint: 0,
            indexes,
            n_max_pending_data: FTS3_MAX_PENDING_DATA,
            n_pending_data: 0,
            i_prev_docid: 0,
            i_prev_langid: 0,
            b_prev_delete: false,
            b_no_incr_doclist: false,
            n_merge_count: FTS3_MERGE_COUNT,
        };
        t.z_read_exprlist = read_expr_list(&t, z_uncompress.as_deref());
        t.z_write_exprlist = write_expr_list(&t, z_compress.as_deref());
        if is_create {
            create_tables(&t, ctx)?;
        }
        if !is_fts4 && !is_create {
            t.b_has_stat = 2;
        }
        // fts3DatabasePageSize (fts3.c:297)
        let rows = ctx.query_sql(&format!("PRAGMA {}.page_size", sq(&db)), &[])?;
        t.n_pgsz = rows.first().and_then(|r| r.first()).map(value_int64).unwrap_or(0) as i32;
        t.n_node_size = t.n_pgsz - 35;
        // fts3DeclareVtab (fts3.c:211)
        let _ = ctx.set_vtab_config(VTabConfigOption::ConstraintSupport);
        let _ = ctx.set_vtab_config(VTabConfigOption::Innocuous);
        let _ = ctx.set_vtab_config(VTabConfigOption::FindFunction);
        let mut z_cols = String::new();
        for c in &t.az_column {
            z_cols.push_str(&sq(c));
            z_cols.push_str(", ");
        }
        let langid_col = t.languageid.clone().unwrap_or_else(|| "__langid".to_owned());
        ctx.declare_vtab(&format!(
            "CREATE TABLE x({z_cols} {} HIDDEN, docid HIDDEN, {} HIDDEN)",
            sq(&name),
            sq(&langid_col)
        ))?;
        let tab_id = self.registry.tab_connected(&db, &name, b_desc_idx);
        Ok(Box::new(Fts3Vtab { st: Arc::new(Mutex::new(t)), registry: Arc::clone(&self.registry), tab_id }))
    }
}

/// `fts3ReadExprList` (fts3.c:380)
fn read_expr_list(p: &Fts3Table, func: Option<&str>) -> String {
    let mut r = String::new();
    if p.content_tbl.is_none() {
        let f = func.map(|f| format!("\"{}\"", f.replace('"', "\"\""))).unwrap_or_default();
        r.push_str("docid");
        for (i, c) in p.az_column.iter().enumerate() {
            r.push_str(&format!(",{f}(x.'c{i}{}')", c.replace('\'', "''")));
        }
        if p.languageid.is_some() {
            r.push_str(", x.'langid'");
        }
    } else {
        r.push_str("rowid");
        for c in &p.az_column {
            r.push_str(&format!(", x.'{}'", c.replace('\'', "''")));
        }
        if let Some(l) = &p.languageid {
            r.push_str(&format!(", x.{}", sq(l)));
        }
    }
    r.push_str(&format!(
        " FROM '{}'.'{}{}' AS x",
        p.db.replace('\'', "''"),
        p.content_tbl.as_deref().unwrap_or(&p.name).replace('\'', "''"),
        if p.content_tbl.is_some() { "" } else { "_content" }
    ));
    r
}

/// `fts3WriteExprList` (fts3.c:416)
fn write_expr_list(p: &Fts3Table, func: Option<&str>) -> String {
    let f = func.map(|f| format!("\"{}\"", f.replace('"', "\"\""))).unwrap_or_default();
    let mut r = String::from("?");
    for _ in 0..p.az_column.len() {
        r.push_str(&format!(",{f}(?)"));
    }
    if p.languageid.is_some() {
        r.push_str(", ?");
    }
    r
}

/// `fts3CreateTables` (fts3.c:247)
fn create_tables(p: &Fts3Table, ctx: &mut dyn VTabHostContext) -> Result<()> {
    let db = sq(&p.db);
    if p.content_tbl.is_none() {
        let mut cols = String::from("docid INTEGER PRIMARY KEY");
        for (i, c) in p.az_column.iter().enumerate() {
            cols.push_str(&format!(", 'c{i}{}'", c.replace('\'', "''")));
        }
        if p.languageid.is_some() {
            cols.push_str(", langid");
        }
        ctx.execute_sql(&format!("CREATE TABLE {db}.{}({cols})", sq(&format!("{}_content", p.name))), &[])?;
    }
    ctx.execute_sql(
        &format!("CREATE TABLE {db}.{}(blockid INTEGER PRIMARY KEY, block BLOB);", sq(&format!("{}_segments", p.name))),
        &[],
    )?;
    ctx.execute_sql(
        &format!(
            "CREATE TABLE {db}.{}(level INTEGER,idx INTEGER,start_block INTEGER,leaves_end_block INTEGER,end_block INTEGER,root BLOB,PRIMARY KEY(level, idx));",
            sq(&format!("{}_segdir", p.name))
        ),
        &[],
    )?;
    if p.b_has_docsize {
        ctx.execute_sql(
            &format!("CREATE TABLE {db}.{}(docid INTEGER PRIMARY KEY, size BLOB);", sq(&format!("{}_docsize", p.name))),
            &[],
        )?;
    }
    if p.b_has_stat != 0 {
        ctx.execute_sql(
            &format!(
                "CREATE TABLE IF NOT EXISTS {db}.{}(id INTEGER PRIMARY KEY, value BLOB);",
                sq(&format!("{}_stat", p.name))
            ),
            &[],
        )?;
    }
    Ok(())
}

impl VirtualTableModule for Fts3Module {
    fn name(&self) -> &str {
        if self.fts4 { "fts4" } else { "fts3" }
    }

    fn risk_flags(&self) -> VTabRiskFlags {
        VTabRiskFlags::Innocuous
    }

    fn create(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        self.init_vtab(true, ctx, args)
    }

    fn connect(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        self.init_vtab(false, ctx, args)
    }

    fn shadow_table_suffixes(&self) -> &[&str] {
        &["content", "docsize", "segdir", "segments", "stat"]
    }
}

/// `Fts3Table` as the host holds it.
struct Fts3Vtab {
    st: Arc<Mutex<Fts3Table>>,
    registry: Arc<TokenizerRegistry>,
    tab_id: u64,
}

impl Drop for Fts3Vtab {
    fn drop(&mut self) {
        self.registry.tab_disconnected(self.tab_id);
    }
}

impl Fts3Vtab {
    /// `fts3IsEmpty` (fts3_write.c:~1790)
    fn is_empty(p: &Fts3Table, ctx: &mut dyn VTabHostContext, rowid: &Value) -> Result<bool> {
        if p.content_tbl.is_some() {
            return Ok(false);
        }
        let rows = p.query(
            ctx,
            &format!("SELECT NOT EXISTS(SELECT docid FROM {} WHERE rowid!=?)", p.tbl("content")),
            &[rowid.clone()],
        )?;
        Ok(rows.first().map(|r| value_int64(&r[0]) != 0).unwrap_or(false))
    }

    /// `fts3DeleteAll` (fts3_write.c:~590)
    fn delete_all(p: &mut Fts3Table, ctx: &mut dyn VTabHostContext, b_content: bool) -> Result<()> {
        p.pending_terms_clear();
        if b_content {
            p.exec(ctx, &format!("DELETE FROM {}", p.tbl("content")), &[])?;
        }
        p.exec(ctx, &format!("DELETE FROM {}", p.tbl("segments")), &[])?;
        p.exec(ctx, &format!("DELETE FROM {}", p.tbl("segdir")), &[])?;
        if p.b_has_docsize {
            p.exec(ctx, &format!("DELETE FROM {}", p.tbl("docsize")), &[])?;
        }
        if p.b_has_stat != 0 {
            p.exec(ctx, &format!("DELETE FROM {}", p.tbl("stat")), &[])?;
        }
        Ok(())
    }

    /// `fts3DeleteTerms` (fts3_write.c:~620). Returns whether the row was found.
    fn delete_terms(
        p: &mut Fts3Table,
        ctx: &mut dyn VTabHostContext,
        rowid: &Value,
        a_sz: &mut [u32],
    ) -> Result<bool> {
        let rows = p.query_allow_vtab(ctx, &format!("SELECT {} WHERE rowid=?", p.z_read_exprlist), &[rowid.clone()])?;
        let Some(row) = rows.first() else { return Ok(false) };
        let langid = if p.languageid.is_some() { value_int64(row.get(p.az_column.len() + 1).unwrap_or(&Value::Null)) as i32 } else { 0 };
        let docid = value_int64(&row[0]);
        p.pending_terms_docid(ctx, true, langid, docid)?;
        let n_col = p.az_column.len();
        for i in 1..=n_col {
            let i_col = i - 1;
            if !p.ab_notindexed[i_col] {
                let text = value_text_bytes(&row[i]);
                p.pending_terms_add(langid, text.as_deref(), -1, &mut a_sz[i_col])?;
                a_sz[n_col] += text.map(|t| t.len() as u32).unwrap_or(0);
            }
        }
        Ok(true)
    }

    /// `fts3DeleteByRowid` (fts3_write.c:3792)
    fn delete_by_rowid(
        p: &mut Fts3Table,
        ctx: &mut dyn VTabHostContext,
        rowid: &Value,
        n_chng: &mut i32,
        a_sz_del: &mut [u32],
    ) -> Result<()> {
        let found = Self::delete_terms(p, ctx, rowid, a_sz_del)?;
        if found {
            if Self::is_empty(p, ctx, rowid)? {
                Self::delete_all(p, ctx, true)?;
                *n_chng = 0;
                a_sz_del.iter_mut().for_each(|x| *x = 0);
            } else {
                *n_chng -= 1;
                if p.content_tbl.is_none() {
                    p.exec(ctx, &format!("DELETE FROM {} WHERE rowid = ?", p.tbl("content")), &[rowid.clone()])?;
                }
                if p.b_has_docsize {
                    p.exec(ctx, &format!("DELETE FROM {} WHERE docid = ?", p.tbl("docsize")), &[rowid.clone()])?;
                }
            }
        }
        Ok(())
    }

    /// `fts3InsertData` (fts3_write.c:~560)
    fn insert_data(p: &mut Fts3Table, ctx: &mut dyn VTabHostContext, ap_val: &[Value]) -> Result<i64> {
        let n = p.az_column.len();
        if p.content_tbl.is_some() {
            let mut rowid = &ap_val[n + 3];
            if matches!(rowid, Value::Null) {
                rowid = &ap_val[1];
            }
            let Value::Integer(i) = rowid else {
                return Err(SqliteError::new(ErrorCode::Constraint, "constraint failed"));
            };
            return Ok(*i);
        }
        // parameters 1..: apVal[1], the columns, then the language id
        let mut params: Vec<Value> = ap_val[1..2 + n].to_vec();
        if p.languageid.is_some() {
            params.push(Value::Integer(value_int64(&ap_val[n + 4])));
        }
        if !matches!(ap_val[3 + n], Value::Null) {
            if matches!(ap_val[0], Value::Null) && !matches!(ap_val[1], Value::Null) {
                return Err(err("SQL logic error"));
            }
            params[0] = ap_val[3 + n].clone();
        }
        let sql = format!("INSERT INTO {} VALUES({})", p.tbl("content"), p.z_write_exprlist);
        // fts3SqlStmt/sqlite3_reset: only the result code is handed on, the message of the
        // inner statement is not (the outer statement reports sqlite3ErrStr(rc))
        // SQL_CONTENT_INSERT: sqlite3Fts3PrepareStmt(FROM_DDL|NO_VTAB), fts3_write.c:419-432
        p.exec(ctx, &sql, &params)?;
        Ok(ctx.last_insert_rowid())
    }

    /// `fts3InsertTerms` (fts3_write.c:~550)
    fn insert_terms(p: &mut Fts3Table, langid: i32, ap_val: &[Value], a_sz: &mut [u32]) -> Result<()> {
        let n = p.az_column.len();
        for i in 2..n + 2 {
            let i_col = i - 2;
            if !p.ab_notindexed[i_col] {
                let text = value_text_bytes(&ap_val[i]);
                p.pending_terms_add(langid, text.as_deref(), i_col as i64, &mut a_sz[i_col])?;
                a_sz[n] += text.map(|t| t.len() as u32).unwrap_or(0);
            }
        }
        Ok(())
    }

    /// `fts3InsertDocsize` (fts3_write.c:~2260)
    fn insert_docsize(p: &Fts3Table, ctx: &mut dyn VTabHostContext, a_sz: &[u32]) -> Result<()> {
        let mut blob = Vec::new();
        for &x in &a_sz[..p.az_column.len()] {
            util::put_varint(&mut blob, x as i64);
        }
        p.exec(
            ctx,
            &format!("REPLACE INTO {} VALUES(?,?)", p.tbl("docsize")),
            &[Value::Integer(p.i_prev_docid), Value::Blob(blob)],
        )
    }

    /// `fts3UpdateDocTotals` (fts3_write.c:~2290)
    fn update_doc_totals(
        p: &Fts3Table,
        ctx: &mut dyn VTabHostContext,
        a_sz_ins: &[u32],
        a_sz_del: &[u32],
        n_chng: i32,
    ) -> Result<()> {
        let n_stat = p.az_column.len() + 2;
        let mut a = vec![0u32; n_stat];
        let rows = p.query(ctx, &format!("SELECT value FROM {} WHERE id=?", p.tbl("stat")), &[Value::Integer(FTS_STAT_DOCTOTAL)])?;
        if let Some(r) = rows.first() {
            if let Value::Blob(b) | Value::RawText(b) = &r[0] {
                // fts3DecodeIntArray
                let mut i = 0;
                if let Some(&last) = b.last() {
                    if last & 0x80 == 0 {
                        let mut j = 0;
                        while i < n_stat && j < b.len() {
                            let (x, n) = util::get_varint(b, j);
                            j += n;
                            a[i] = (x & 0xffffffff) as u32;
                            i += 1;
                        }
                    }
                }
            }
        }
        if n_chng < 0 && a[0] < (-n_chng) as u32 {
            a[0] = 0;
        } else {
            a[0] = a[0].wrapping_add(n_chng as u32);
        }
        for i in 0..p.az_column.len() + 1 {
            let x = a[i + 1];
            a[i + 1] = if x.wrapping_add(a_sz_ins[i]) < a_sz_del[i] { 0 } else { x.wrapping_add(a_sz_ins[i]).wrapping_sub(a_sz_del[i]) };
        }
        let mut blob = Vec::new();
        for &x in &a {
            util::put_varint(&mut blob, x as i64);
        }
        p.exec(
            ctx,
            &format!("REPLACE INTO {} VALUES(?,?)", p.tbl("stat")),
            &[Value::Integer(FTS_STAT_DOCTOTAL), Value::Blob(blob)],
        )
    }

    /// `fts3SpecialInsert` (fts3_write.c:3646)
    fn special_insert(p: &mut Fts3Table, ctx: &mut dyn VTabHostContext, val: &Value) -> Result<()> {
        // zVal is a C string (ends at the first NUL); nVal is the byte count
        // including any embedded NULs (fts3_write.c:5488-5489).
        let raw = value_text_bytes(val).unwrap_or_default();
        let n_val = raw.len();
        let z: &[u8] = &raw[..raw.iter().position(|&c| c == 0).unwrap_or(n_val)];
        // sqlite3_strnicmp(zVal, lit, lit.len()) == 0
        let is = |lit: &str| z.len() >= lit.len() && z[..lit.len()].eq_ignore_ascii_case(lit.as_bytes());
        if n_val == 8 && is("optimize") {
            // fts3DoOptimize(p, 0): no SAVEPOINT (only sqlite3Fts3Optimize, behind optimize(), opens one)
            segment::do_optimize(p, ctx).map(|_| ())
        } else if n_val == 7 && is("rebuild") {
            special::do_rebuild(p, ctx)
        } else if n_val == 15 && is("integrity-check") {
            special::do_integrity_check(p, ctx)
        } else if n_val > 6 && is("merge=") {
            incrmerge::do_incrmerge(p, ctx, &z[6..])
        } else if n_val > 10 && is("automerge=") {
            incrmerge::do_autoincrmerge(p, ctx, &z[10..])
        } else if n_val == 5 && is("flush") {
            p.pending_terms_flush(ctx)
        } else {
            // test-only commands (SQLITE_DEBUG || SQLITE_TEST)
            let num = |off: usize| atoi(&String::from_utf8_lossy(&z[off.min(z.len())..]));
            if n_val > 9 && is("nodesize=") {
                let v = num(9);
                if v >= 24 && v <= p.n_pgsz - 35 {
                    p.n_node_size = v;
                }
                return Ok(());
            }
            if n_val > 11 && is("maxpending=") {
                let v = num(11) as i64;
                if (64..=FTS3_MAX_PENDING_DATA).contains(&v) {
                    p.n_max_pending_data = v;
                }
                return Ok(());
            }
            if n_val > 21 && is("test-no-incr-doclist=") {
                p.b_no_incr_doclist = num(21) != 0;
                return Ok(());
            }
            if n_val > 11 && is("mergecount=") {
                let v = num(11);
                if (4..=FTS3_MERGE_COUNT).contains(&v) && v & 1 == 0 {
                    p.n_merge_count = v;
                }
                return Ok(());
            }
            Err(err("SQL logic error"))
        }
    }
}

fn atoi(s: &str) -> i32 {
    let b = s.as_bytes();
    let mut i = 0;
    let mut neg = false;
    if i < b.len() && (b[i] == b'-' || b[i] == b'+') {
        neg = b[i] == b'-';
        i += 1;
    }
    let mut v: i64 = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        v = (v * 10 + (b[i] - b'0') as i64).min(i64::MAX / 20);
        i += 1;
    }
    (if neg { -v } else { v }) as i32
}

impl VirtualTable for Fts3Vtab {
    /// `fts3BestIndexMethod` (fts3.c:900)
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        let p = lock_unless_locked(&self.st)?;
        let n_col = p.az_column.len() as i32;
        let mut i_cons: Option<usize> = None;
        let mut i_langid_cons: Option<usize> = None;
        let mut i_docid_ge: Option<usize> = None;
        let mut i_docid_le: Option<usize> = None;
        if p.b_lock != 0 {
            return Err(err("SQL logic error"));
        }
        info.idx_num = FTS3_FULLSCAN_SEARCH;
        info.estimated_cost = 5_000_000.0;
        for i in 0..info.constraints.len() {
            let c = info.constraints[i].clone();
            if !c.usable {
                if c.op == VTabConstraintOp::Match {
                    info.idx_num = FTS3_FULLSCAN_SEARCH;
                    info.estimated_cost = 1e50;
                    info.estimated_rows = 1i64 << 50;
                    return Ok(());
                }
                continue;
            }
            let b_docid = c.i_column < 0 || c.i_column == n_col + 1;
            if i_cons.is_none() && c.op == VTabConstraintOp::Eq && b_docid {
                info.idx_num = FTS3_DOCID_SEARCH;
                info.estimated_cost = 1.0;
                i_cons = Some(i);
            }
            if c.op == VTabConstraintOp::Match && c.i_column >= 0 && c.i_column <= n_col {
                info.idx_num = FTS3_FULLTEXT_SEARCH + c.i_column;
                info.estimated_cost = 2.0;
                i_cons = Some(i);
            }
            if c.op == VTabConstraintOp::Eq && c.i_column == n_col + 2 {
                i_langid_cons = Some(i);
            }
            if b_docid {
                match c.op {
                    VTabConstraintOp::Ge | VTabConstraintOp::Gt => i_docid_ge = Some(i),
                    VTabConstraintOp::Le | VTabConstraintOp::Lt => i_docid_le = Some(i),
                    _ => {}
                }
            }
        }
        if info.idx_num == FTS3_DOCID_SEARCH {
            info.idx_flags |= SQLITE_INDEX_SCAN_UNIQUE;
        }
        let mut i_idx = 1;
        if let Some(i) = i_cons {
            info.constraint_usage[i].argv_index = i_idx;
            info.constraint_usage[i].omit = true;
            i_idx += 1;
        }
        if let Some(i) = i_langid_cons {
            info.idx_num |= FTS3_HAVE_LANGID;
            info.constraint_usage[i].argv_index = i_idx;
            i_idx += 1;
        }
        if let Some(i) = i_docid_ge {
            info.idx_num |= FTS3_HAVE_DOCID_GE;
            info.constraint_usage[i].argv_index = i_idx;
            i_idx += 1;
        }
        if let Some(i) = i_docid_le {
            info.idx_num |= FTS3_HAVE_DOCID_LE;
            info.constraint_usage[i].argv_index = i_idx;
        }
        if info.order_by.len() == 1 {
            let o = info.order_by[0];
            if o.i_column < 0 || o.i_column == n_col + 1 {
                info.idx_str = Some(if o.desc { "DESC" } else { "ASC" }.to_owned());
                info.order_by_consumed = true;
            }
        }
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        let n_col = lock(&self.st).az_column.len();
        Ok(Box::new(Fts3CsrHandle { n_col, csr: Arc::new(Mutex::new(Fts3Csr {
            st: Arc::clone(&self.st),
            e_search: 0,
            is_eof: false,
            tree: ExprTree::default(),
            lang: 0,
            b_desc: false,
            i_prev_id: 0,
            i_min_docid: i64::MIN,
            i_max_docid: i64::MAX,
            n_write: 0,
            rows: VecDeque::new(),
            cur_row: None,
            require_seek: false,
            has_expr: false,
            mi_format: None,
            mi_global: Vec::new(),
            n_phrase: 0,
        })) }))
    }

    /// `fts3FindFunctionMethod` (fts3.c:3907)
    fn has_scalar_overloads(&self) -> bool {
        true
    }

    fn find_function(&self, name: &str, _n_arg: usize) -> Option<VTabScalarFunction> {
        aux::find_function(&self.st, name)
    }

    /// `sqlite3Fts3UpdateMethod` (fts3_write.c:3822)
    fn update(&mut self, ctx: &mut dyn VTabHostContext, op: VTabUpdateOperation) -> Result<Option<i64>> {
        let mut p = lock_unless_locked(&self.st)?;
        let n = p.az_column.len();
        // apVal[]
        let (ap_val, n_arg_gt1): (Vec<Value>, bool) = match op {
            VTabUpdateOperation::Delete { old_rowid } => (vec![old_rowid], false),
            VTabUpdateOperation::Insert { new_rowid, values } => {
                let mut v = vec![Value::Null, new_rowid.unwrap_or(Value::Null)];
                v.extend(values);
                (v, true)
            }
            VTabUpdateOperation::Update { old_rowid, new_rowid, values } => {
                let mut v = vec![old_rowid, new_rowid];
                v.extend(values);
                (v, true)
            }
        };
        if p.b_lock != 0 {
            return Err(err("SQL logic error"));
        }
        p.n_write += 1;
        if n_arg_gt1 && ap_val.len() < n + 5 {
            return Err(err("SQL logic error"));
        }
        if n_arg_gt1 && matches!(ap_val[0], Value::Null) && !matches!(ap_val[n + 2], Value::Null) {
            Self::special_insert(&mut p, ctx, &ap_val[n + 2])?;
            return Ok(Some(0));
        }
        if n_arg_gt1 && value_int64(&ap_val[n + 4]) < 0 {
            return Err(SqliteError::new(ErrorCode::Constraint, "constraint failed"));
        }
        let mut a_sz_del = vec![0u32; n + 1];
        let mut a_sz_ins = vec![0u32; n + 1];
        let mut n_chng = 0i32;
        let mut b_insert_done = false;
        let mut rowid_out = 0i64;
        p.writelock(ctx)?;
        if n_arg_gt1 && p.content_tbl.is_none() {
            let mut new_rowid = ap_val[3 + n].clone();
            if matches!(new_rowid, Value::Null) {
                new_rowid = ap_val[1].clone();
            }
            if !matches!(new_rowid, Value::Null)
                && (matches!(ap_val[0], Value::Null) || value_int64(&ap_val[0]) != value_int64(&new_rowid))
            {
                if ctx.vtab_on_conflict() == sqliters_types::VTabConflictMode::Replace {
                    Self::delete_by_rowid(&mut p, ctx, &new_rowid, &mut n_chng, &mut a_sz_del)?;
                } else {
                    rowid_out = Self::insert_data(&mut p, ctx, &ap_val)?;
                    b_insert_done = true;
                }
            }
        }
        if !matches!(ap_val[0], Value::Null) {
            Self::delete_by_rowid(&mut p, ctx, &ap_val[0], &mut n_chng, &mut a_sz_del)?;
        }
        if n_arg_gt1 {
            let langid = value_int64(&ap_val[n + 4]) as i32;
            if !b_insert_done {
                rowid_out = match Self::insert_data(&mut p, ctx, &ap_val) {
                    Ok(r) => r,
                    Err(e) if e.code == ErrorCode::Constraint && p.content_tbl.is_none() => return Err(corrupt()),
                    Err(e) => return Err(e),
                };
            }
            p.pending_terms_docid(ctx, false, langid, rowid_out)?;
            Self::insert_terms(&mut p, langid, &ap_val, &mut a_sz_ins)?;
            if p.b_has_docsize {
                Self::insert_docsize(&p, ctx, &a_sz_ins)?;
            }
            n_chng += 1;
        }
        if p.b_fts4 {
            Self::update_doc_totals(&p, ctx, &a_sz_ins, &a_sz_del, n_chng)?;
        }
        Ok(if n_arg_gt1 { Some(rowid_out) } else { None })
    }

    /// `fts3BeginMethod` (fts3.c:2163)
    fn begin(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        let mut p = lock(&self.st);
        p.n_leaf_add = 0;
        set_has_stat(&mut p, ctx)
    }

    /// `fts3SyncMethod` (fts3.c:2127)
    fn sync(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        let mut p = lock(&self.st);
        let last = ctx.last_insert_rowid();
        let rc = p.pending_terms_flush(ctx).and_then(|_| incrmerge::sync_automerge(&mut p, ctx));
        ctx.set_last_insert_rowid(last);
        rc
    }

    fn commit(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        Ok(())
    }

    /// `fts3RollbackMethod` (fts3.c:2190)
    fn rollback(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        lock(&self.st).pending_terms_clear();
        Ok(())
    }

    /// `fts3SavepointMethod` (fts3.c:2395)
    fn savepoint(&mut self, ctx: &mut dyn VTabHostContext, idx: usize) -> Result<()> {
        let mut p = lock(&self.st);
        if !p.b_ignore_savepoint {
            if !p.indexes[0].pending.is_empty() {
                p.b_ignore_savepoint = true;
                p.n_write += 1;
                let rc = p.pending_terms_flush(ctx);
                p.b_ignore_savepoint = false;
                rc?;
            }
            p.i_savepoint = idx as i32 + 1;
        }
        Ok(())
    }

    /// `fts3ReleaseMethod` (fts3.c:2421)
    fn release(&mut self, _ctx: &mut dyn VTabHostContext, idx: usize) -> Result<()> {
        lock(&self.st).i_savepoint = idx as i32;
        Ok(())
    }

    /// `fts3RollbackToMethod` (fts3.c:2429)
    fn rollback_to(&mut self, _ctx: &mut dyn VTabHostContext, idx: usize) -> Result<()> {
        let mut p = lock(&self.st);
        if (idx as i32 + 1) <= p.i_savepoint {
            p.pending_terms_clear();
        }
        Ok(())
    }

    fn has_rename(&self) -> bool {
        true
    }

    /// `fts3RenameMethod` (fts3.c:2353)
    fn rename(&mut self, ctx: &mut dyn VTabHostContext, new_name: &str) -> Result<()> {
        let mut p = lock(&self.st);
        set_has_stat(&mut p, ctx)?;
        p.pending_terms_flush(ctx)?;
        p.b_ignore_savepoint = true;
        let db = sq(&p.db);
        let mut r = Ok(());
        let mut parts: Vec<&str> = Vec::new();
        if p.content_tbl.is_none() {
            parts.push("content");
        }
        if p.b_has_docsize {
            parts.push("docsize");
        }
        if p.b_has_stat != 0 {
            parts.push("stat");
        }
        parts.push("segments");
        parts.push("segdir");
        for s in parts {
            let sql = format!(
                "ALTER TABLE {db}.{} RENAME TO {};",
                sq(&format!("{}_{s}", p.name)),
                sq(&format!("{new_name}_{s}"))
            );
            if let Err(e) = ctx.execute_sql(&sql, &[]) {
                // fts3DbExec returns the bare result code (fts3.c:3969)
                r = Err(table::bare_rc(e));
                break;
            }
        }
        p.b_ignore_savepoint = false;
        r
    }

    /// `fts3DestroyMethod` (fts3.c:192)
    fn destroy(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        let p = lock(&self.st);
        let db = sq(&p.db);
        let mut sqls: Vec<String> = ["segments", "segdir", "docsize", "stat"]
            .iter()
            .map(|s| format!("DROP TABLE IF EXISTS {db}.{}", sq(&format!("{}_{s}", p.name))))
            .collect();
        if p.content_tbl.is_none() {
            sqls.push(format!("DROP TABLE IF EXISTS {db}.{}", sq(&format!("{}_content", p.name))));
        }
        for s in sqls {
            ctx.execute_sql(&s, &[])?;
        }
        Ok(())
    }

    /// `fts3IntegrityMethod` (fts3.c:4082)
    fn integrity(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        schema: &str,
        table: &str,
        _is_quick: bool,
    ) -> Result<Option<String>> {
        let mut p = lock(&self.st);
        let n = if p.b_fts4 { 4 } else { 3 };
        match special::integrity_check(&mut p, ctx) {
            Ok(true) => Ok(None),
            Ok(false) => Ok(Some(format!("malformed inverted index for FTS{n} table {schema}.{table}"))),
            Err(e) if e.code == ErrorCode::Error || e.code == ErrorCode::Corrupt => Ok(Some(format!(
                "unable to validate the inverted index for FTS{n} table {schema}.{table}: {}",
                e.code.as_str()
            ))),
            Err(e) => Err(e),
        }
    }

    fn disconnect(&mut self) -> Result<()> {
        Ok(())
    }
}

/// `fts3SetHasStat` (fts3.c:2149)
fn set_has_stat(p: &mut Fts3Table, ctx: &mut dyn VTabHostContext) -> Result<()> {
    if p.b_has_stat == 2 {
        let rows = ctx.query_sql(
            &format!("SELECT 1 FROM sqlite_master WHERE type='table' AND name={}", sq(&format!("{}_stat", p.name))),
            &[],
        );
        let _ = rows;
        let db = sq(&p.db);
        let r = ctx.query_sql(&format!("SELECT 1 FROM {db}.{} LIMIT 0", sq(&format!("{}_stat", p.name))), &[]);
        p.b_has_stat = r.is_ok() as u8;
    }
    Ok(())
}

/// `Fts3Cursor`
struct Fts3Csr {
    st: Arc<Mutex<Fts3Table>>,
    e_search: i32,
    is_eof: bool,
    tree: ExprTree,
    lang: i32,
    b_desc: bool,
    i_prev_id: i64,
    i_min_docid: i64,
    i_max_docid: i64,
    n_write: u64,
    /// the rows of `pStmt` of a full scan or docid lookup
    rows: VecDeque<Vec<Value>>,
    /// the row `pStmt` is on
    cur_row: Option<Vec<Value>>,
    /// `isRequireSeek`
    require_seek: bool,
    has_expr: bool,
    /// `pMIBuffer->zMatchinfo`, the global values (`aMI`) and `nPhrase` of matchinfo()
    mi_format: Option<Vec<u8>>,
    mi_global: Vec<u32>,
    n_phrase: usize,
}

/// The cursor SQL sees: the state is shared with the `"fts3cursor"` pointer of the hidden
/// column, which the auxiliary functions take back.
struct Fts3CsrHandle {
    n_col: usize,
    csr: Arc<Mutex<Fts3Csr>>,
}

impl Fts3CsrHandle {
    fn g(&self) -> MutexGuard<'_, Fts3Csr> {
        self.csr.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl VirtualCursor for Fts3CsrHandle {
    fn filter(&mut self, ctx: &mut dyn VTabHostContext, idx_num: i32, idx_str: Option<&str>, args: &[Value]) -> Result<()> {
        self.g().filter(ctx, idx_num, idx_str, args)
    }
    fn next(&mut self) -> Result<()> {
        self.g().next(None)
    }
    fn next_ctx(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        self.g().next(Some(ctx))
    }
    fn eof(&self) -> bool {
        self.g().eof()
    }
    fn rowid(&self) -> Result<i64> {
        self.g().rowid()
    }
    fn column(&self, col_idx: usize) -> Result<Value> {
        self.g().column(col_idx)
    }
    fn column_ctx(&mut self, ctx: &mut dyn VTabHostContext, col_idx: usize) -> Result<Value> {
        self.g().column_ctx(ctx, col_idx)
    }
    /// `sqlite3_result_pointer(pCtx, pCsr, "fts3cursor", 0)` (fts3.c:3535)
    fn column_pointer(&self, col_idx: usize) -> Option<sqliters_types::RuntimePointer> {
        if col_idx == self.n_col {
            RuntimeValue::with_pointer(aux::CURSOR_TAG, Arc::clone(&self.csr)).pointer().cloned()
        } else {
            None
        }
    }
}

impl Fts3Csr {
    /// `fts3CursorSeek` (fts3.c:1046)
    fn cursor_seek(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        if self.require_seek {
            let mut p = lock(&self.st);
            // fts3CursorSeekStmt / fts3CursorSeek: bLock++ around the content statement
            p.b_lock += 1;
            let rows = p.query_allow_vtab(ctx, &format!("SELECT {} WHERE rowid = ?", p.z_read_exprlist), &[Value::Integer(self.i_prev_id)]);
            p.b_lock -= 1;
            let rows = rows?;
            self.require_seek = false;
            if let Some(r) = rows.into_iter().next() {
                self.cur_row = Some(r);
                return Ok(());
            }
            self.cur_row = None;
            if p.content_tbl.is_none() && self.n_write == p.n_write {
                self.is_eof = true;
                return Err(corrupt());
            }
        }
        Ok(())
    }
}

impl Fts3Csr {
    /// `fts3FilterMethod` (fts3.c:1975)
    fn filter(&mut self, ctx: &mut dyn VTabHostContext, idx_num: i32, idx_str: Option<&str>, args: &[Value]) -> Result<()> {
        let mut p = lock_unless_locked(&self.st)?;
        if p.b_lock != 0 {
            return Err(err("SQL logic error"));
        }
        let e_search = idx_num & 0xFFFF;
        let mut i_idx = 0;
        let mut p_cons: Option<&Value> = None;
        let mut p_langid = None;
        let mut p_docid_ge = None;
        let mut p_docid_le = None;
        if e_search != FTS3_FULLSCAN_SEARCH {
            p_cons = args.get(i_idx);
            i_idx += 1;
        }
        if idx_num & FTS3_HAVE_LANGID != 0 {
            p_langid = args.get(i_idx);
            i_idx += 1;
        }
        if idx_num & FTS3_HAVE_DOCID_GE != 0 {
            p_docid_ge = args.get(i_idx);
            i_idx += 1;
        }
        if idx_num & FTS3_HAVE_DOCID_LE != 0 {
            p_docid_le = args.get(i_idx);
        }
        // fts3ClearCursor
        self.tree = ExprTree::default();
        self.rows.clear();
        self.cur_row = None;
        self.is_eof = false;
        self.require_seek = false;
        self.has_expr = false;
        self.lang = 0;
        self.n_write = p.n_write;
        // fts3ClearCursor: sqlite3Fts3MIBufferFree(pCsr->pMIBuffer)
        self.mi_format = None;
        self.mi_global.clear();
        self.n_phrase = 0;
        fn docid_range(v: Option<&Value>, default: i64) -> i64 {
            match v {
                Some(Value::Integer(i)) => *i,
                Some(Value::Real(f)) if f.fract() == 0.0 && f.abs() < 9.2e18 => *f as i64,
                Some(Value::Text(s)) => match s.trim().parse::<i64>() {
                    Ok(i) => i,
                    Err(_) => default,
                },
                _ => default,
            }
        }
        self.i_min_docid = docid_range(p_docid_ge, i64::MIN);
        self.i_max_docid = docid_range(p_docid_le, i64::MAX);
        self.b_desc = match idx_str {
            Some(s) => s.starts_with('D'),
            None => p.b_desc_idx,
        };
        self.e_search = e_search;
        if e_search != FTS3_DOCID_SEARCH && e_search != FTS3_FULLSCAN_SEARCH {
            let i_col = e_search - FTS3_FULLTEXT_SEARCH;
            // sqlite3_value_text() then a length of -1: the query ends at the first NUL
            let q = value_text_bytes(p_cons.unwrap_or(&Value::Null)).map(|mut q| {
                if let Some(i) = q.iter().position(|&c| c == 0) {
                    q.truncate(i);
                }
                q
            });
            self.lang = p_langid.map(|v| value_int64(v) as i32).unwrap_or(0);
            let tok = Arc::clone(&p.tokenizer);
            let n_col = p.az_column.len();
            let az = p.az_column.clone();
            let b_fts4 = p.b_fts4;
            let tree = match q {
                None => ExprTree::default(),
                Some(q) => expr_parse(&*tok, self.lang, &az, b_fts4, n_col, i_col, &q).map_err(err)?,
            };
            self.tree = tree;
            if self.tree.root.is_some() {
                p.b_lock += 1;
                let langid = self.lang;
                let r = eval_start(&mut p, ctx, langid, self.b_desc, &mut self.tree);
                p.b_lock -= 1;
                r?;
                self.has_expr = true;
            }
            self.i_prev_id = 0;
        }
        // the content statement runs with bLock set (fts3NextMethod, fts3CursorSeekStmt)
        p.b_lock += 1;
        let loaded: Result<()> = (|| {
            if e_search == FTS3_FULLSCAN_SEARCH {
                let order = if self.b_desc { "DESC" } else { "ASC" };
                let rows = if p_docid_ge.is_some() || p_docid_le.is_some() {
                    p.query_allow_vtab(ctx,
                        &format!(
                            "SELECT {} WHERE rowid BETWEEN {} AND {} ORDER BY rowid {}",
                            p.z_read_exprlist, self.i_min_docid, self.i_max_docid, order
                        ),
                        &[],
                    )?
                } else {
                    p.query_allow_vtab(ctx, &format!("SELECT {} ORDER BY rowid {}", p.z_read_exprlist, order), &[])?
                };
                self.rows = rows.into();
            } else if e_search == FTS3_DOCID_SEARCH {
                let rows = p.query_allow_vtab(ctx,
                    &format!("SELECT {} WHERE rowid = ?", p.z_read_exprlist),
                    &[p_cons.cloned().unwrap_or(Value::Null)],
                )?;
                self.rows = rows.into();
            }
            Ok(())
        })();
        p.b_lock -= 1;
        loaded?;
        drop(p);
        self.next(Some(ctx))
    }

    /// `sqlite3Fts3CacheDeferredDoclists` (fts3_write.c:5566): the doclist of every deferred
    /// token for the row the cursor points to.
    fn cache_deferred_doclists(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        if self.tree.deferred.is_empty() {
            return Ok(());
        }
        let (tokenizer, n_col, not_indexed) = {
            let p = lock(&self.st);
            (Arc::clone(&p.tokenizer), p.az_column.len(), p.ab_notindexed.clone())
        };
        let docid = self.i_prev_id;
        let row = self.cur_row.clone();
        for i in 0..n_col {
            if not_indexed.get(i).copied().unwrap_or(false) {
                continue;
            }
            let text = row.as_ref().and_then(|r| r.get(i + 1)).and_then(value_text_bytes);
            let Some(text) = text else { continue };
            // sqlite3Fts3OpenTokenizer(pT, iLangid, zText, -1, &pTC): strlen
            let prefix = text.split_once(|&c| c == 0).map_or(text.as_slice(), |(h, _)| h);
            let mut cur = tokenizer.open(prefix)?;
            if tokenizer.version() >= 1 {
                cur.set_languageid(self.lang)?;
            }
            while let Some(tok) = cur.next()? {
                for d in 0..self.tree.deferred.len() {
                    let (node, ti, i_col) = {
                        let dt = &self.tree.deferred[d];
                        (dt.node, dt.tok, dt.i_col)
                    };
                    let pt = &self.tree.nodes[node].phrase.as_ref().unwrap().tokens[ti];
                    if (i_col as usize >= n_col || i_col as usize == i)
                        && (!pt.b_first || tok.position == 0)
                        && (pt.z.len() == tok.text.len() || (pt.is_prefix && pt.z.len() < tok.text.len()))
                        && tok.text[..pt.z.len()] == pt.z[..]
                    {
                        Fts3Table::pending_list_append(
                            &mut self.tree.deferred[d].list,
                            docid,
                            i as i64,
                            tok.position as i64,
                        );
                    }
                }
            }
        }
        for d in self.tree.deferred.iter_mut() {
            if let Some(l) = d.list.as_mut() {
                l.data.push(0);
            }
        }
        Ok(())
    }

    /// `fts3EvalTestDeferred` (`fts3.c:5933`, trunk `b0034c7`): test deferred tokens and NEAR
    /// constraints on sub-expression `expr_root`; returns `true` when the row is a miss (`bMiss`).
    pub(crate) fn eval_test_deferred_expr(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        expr_root: usize,
    ) -> Result<bool> {
        let b_desc_idx = lock(&self.st).b_desc_idx;
        let ev = Eval { b_desc: self.b_desc, b_desc_idx };
        if !self.tree.deferred.is_empty() {
            self.cursor_seek(ctx)?;
            self.cache_deferred_doclists(ctx)?;
        }
        let id = self.i_prev_id;
        let hit = ev.test_expr(&mut self.tree, expr_root, id)?;
        for d in self.tree.deferred.iter_mut() {
            d.list = None;
        }
        Ok(!hit)
    }

    /// `sqlite3Fts3EvalTestDeferred` (`fts3.c:5962`): test the entire cursor expression.
    pub(crate) fn eval_test_deferred(&mut self, ctx: &mut dyn VTabHostContext) -> Result<bool> {
        let root = self.tree.root.unwrap();
        self.eval_test_deferred_expr(ctx, root)
    }

    /// `fts3NextMethod` (fts3.c:1946). `ctx` is needed only for deferred tokens.
    fn next(&mut self, ctx: Option<&mut dyn VTabHostContext>) -> Result<()> {
        if self.e_search == FTS3_DOCID_SEARCH || self.e_search == FTS3_FULLSCAN_SEARCH {
            match self.rows.pop_front() {
                None => {
                    self.is_eof = true;
                    self.cur_row = None;
                }
                Some(r) => {
                    self.i_prev_id = value_int64(&r[0]);
                    self.cur_row = Some(r);
                }
            }
        } else if !self.has_expr {
            self.is_eof = true;
        } else {
            let (b_desc_idx, desc) = {
                let p = lock(&self.st);
                (p.b_desc_idx, self.b_desc)
            };
            let ev = Eval { b_desc: desc, b_desc_idx };
            let root = self.tree.root.unwrap();
            let mut ctx = ctx;
            // fts3EvalNext (fts3.c:5834)
            loop {
                ev.next_row(&mut self.tree, root)?;
                self.is_eof = self.tree.nodes[root].b_eof;
                self.require_seek = true;
                self.i_prev_id = self.tree.nodes[root].i_docid;
                if self.is_eof {
                    break;
                }
                let Some(c) = ctx.as_deref_mut() else {
                    if !self.tree.deferred.is_empty() {
                        return Err(err("SQL logic error"));
                    }
                    let id = self.i_prev_id;
                    if ev.test_expr(&mut self.tree, root, id)? {
                        break;
                    }
                    continue;
                };
                let hit = !self.eval_test_deferred(c)?;
                if hit {
                    break;
                }
            }
            if (!self.b_desc && self.i_prev_id > self.i_max_docid)
                || (self.b_desc && self.i_prev_id < self.i_min_docid)
            {
                self.is_eof = true;
            }
        }
        Ok(())
    }

    fn eof(&self) -> bool {
        self.is_eof
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.i_prev_id)
    }

    fn column(&self, _col_idx: usize) -> Result<Value> {
        Ok(Value::Null)
    }

    /// `fts3ColumnMethod` (fts3.c:2082)
    fn column_ctx(&mut self, ctx: &mut dyn VTabHostContext, col_idx: usize) -> Result<Value> {
        let (n_col, has_lang) = {
            let p = lock(&self.st);
            (p.az_column.len(), p.languageid.is_some())
        };
        let mut i_col = col_idx;
        if col_idx == n_col {
            // sqlite3_result_pointer(pCtx, pCsr, "fts3cursor", 0)
            return Ok(Value::Null);
        } else if col_idx == n_col + 1 {
            return Ok(Value::Integer(self.i_prev_id));
        } else if col_idx == n_col + 2 {
            if self.has_expr {
                return Ok(Value::Integer(self.lang as i64));
            } else if !has_lang {
                return Ok(Value::Integer(0));
            } else {
                i_col = n_col;
            }
        }
        if self.e_search >= FTS3_FULLTEXT_SEARCH {
            self.cursor_seek(ctx)?;
        }
        if let Some(r) = &self.cur_row {
            if r.len() - 1 > i_col {
                return Ok(r[i_col + 1].clone());
            }
        }
        Ok(Value::Null)
    }
}
