//! `Fts3Table` (fts3Int.h) with the pending-terms hash and the statements of
//! `ext/fts3/fts3_write.c` (`fts3SqlStmt`): the shadow tables are read and written through
//! SQL run on the host.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::Arc;

use sqliters_types::{
    ErrorCode, Result, SqliteError, VTabHostContext, Value, extended,
};

use super::tokenizer::Tokenizer;
use super::util::*;

pub(crate) const FTS3_MERGE_COUNT: i32 = 16;
pub(crate) const FTS3_MAX_PENDING_DATA: i64 = 1024 * 1024;
pub(crate) const FTS3_SEGDIR_MAXLEVEL: i64 = 1024;
pub(crate) const FTS3_SEGCURSOR_PENDING: i32 = -1;
pub(crate) const FTS3_SEGCURSOR_ALL: i32 = -2;
pub(crate) const FTS_STAT_DOCTOTAL: i64 = 0;
pub(crate) const FTS_STAT_INCRMERGEHINT: i64 = 1;
pub(crate) const FTS_STAT_AUTOINCRMERGE: i64 = 2;
/// `sizeof(Fts3HashElem)` on a 64-bit build: next, prev, data, pKey, int nKey.
const SIZEOF_HASH_ELEM: i64 = 40;

/// `FTS_CORRUPT_VTAB`
pub(crate) fn corrupt() -> SqliteError {
    SqliteError::with_extended(extended::SQLITE_CORRUPT_VTAB, "database disk image is malformed")
}

/// `PendingList`: the doclist of a term as it is built.
#[derive(Debug, Clone, Default)]
pub(crate) struct PendingList {
    /// `aData[0..nData]` (the byte after it is the 0 terminator of the last document).
    pub data: Vec<u8>,
    pub last_docid: i64,
    pub last_col: i64,
    pub last_pos: i64,
}

/// `struct Fts3Index`
#[derive(Debug, Default)]
pub(crate) struct Fts3Index {
    pub n_prefix: i32,
    /// `hPending`, in key order (`fts3CompareElemByTerm` order is the byte order).
    pub pending: BTreeMap<Vec<u8>, PendingList>,
}

/// `Fts3Table`
pub(crate) struct Fts3Table {
    pub db: String,
    pub name: String,
    pub az_column: Vec<String>,
    pub ab_notindexed: Vec<bool>,
    pub tokenizer: Arc<dyn Tokenizer>,
    pub content_tbl: Option<String>,
    pub languageid: Option<String>,
    pub n_autoincrmerge: i32,
    pub n_leaf_add: u32,
    pub b_lock: i32,
    pub n_write: u64,
    pub z_read_exprlist: String,
    pub z_write_exprlist: String,
    pub n_node_size: i32,
    pub b_fts4: bool,
    /// 0, 1 or 2 (unknown)
    pub b_has_stat: u8,
    pub b_has_docsize: bool,
    pub b_desc_idx: bool,
    pub b_ignore_savepoint: bool,
    pub n_pgsz: i32,
    pub i_savepoint: i32,
    pub indexes: Vec<Fts3Index>,
    pub n_max_pending_data: i64,
    pub n_pending_data: i64,
    pub i_prev_docid: i64,
    pub i_prev_langid: i32,
    pub b_prev_delete: bool,
    pub b_no_incr_doclist: bool,
    pub n_merge_count: i32,
}

/// `%Q` of an identifier-like string used as `'...'`.
pub(crate) fn sq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// `sqlite3_column_int64` of a value.
pub(crate) fn value_int64(v: &Value) -> i64 {
    match v {
        Value::Integer(i) => *i,
        Value::Real(f) => {
            if f.is_nan() {
                0
            } else if *f >= 9.2233720368547758e18 {
                i64::MAX
            } else if *f <= -9.2233720368547758e18 {
                i64::MIN
            } else {
                *f as i64
            }
        }
        Value::Text(s) => atoi64_prefix(s.as_bytes()),
        Value::Blob(b) | Value::RawText(b) => atoi64_prefix(b),
        Value::Null => 0,
    }
}

fn atoi64_prefix(z: &[u8]) -> i64 {
    let mut i = 0;
    while i < z.len() && matches!(z[i], b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
        i += 1;
    }
    let mut neg = false;
    if i < z.len() && (z[i] == b'-' || z[i] == b'+') {
        neg = z[i] == b'-';
        i += 1;
    }
    let mut v: u64 = 0;
    while i < z.len() && z[i].is_ascii_digit() {
        v = v.wrapping_mul(10).wrapping_add((z[i] - b'0') as u64);
        i += 1;
    }
    if neg { (v as i64).wrapping_neg() } else { v as i64 }
}

/// The bytes `sqlite3_value_text` gives, or `None` for NULL.
pub(crate) fn value_text_bytes(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Null => None,
        Value::Text(s) => Some(s.as_bytes().to_vec()),
        Value::Blob(b) | Value::RawText(b) => Some(b.clone()),
        Value::Integer(i) => Some(i.to_string().into_bytes()),
        Value::Real(f) => {
            Some(sqliters_types::real_to_text(*f).into_bytes())
        }
    }
}

/// The error of a statement the module runs on its shadow tables (`fts3SqlStmt`,
/// `fts3SqlExec`): C returns the bare result code, the message of the inner statement is not
/// handed on, so the outer statement reports `sqlite3ErrStr(rc)`.
pub(crate) fn bare_rc(e: SqliteError) -> SqliteError {
    let mut out = SqliteError::new(e.code, e.code.as_str());
    out.extended_code = e.extended_code;
    out
}

/// `SQLITE_PREPARE_NO_VTAB` / `SQLITE_PREPARE_FROM_DDL` (sqlite3.h).
const PREPARE_NO_VTAB: u32 = 0x04;
const PREPARE_FROM_DDL: u32 = 0x20;

impl Fts3Table {
    pub(crate) fn tbl(&self, suffix: &str) -> String {
        format!("{}.{}", sq(&self.db), sq(&format!("{}_{}", self.name, suffix)))
    }

    /// Runs a statement for its effect (`fts3SqlExec`, results ignored). The rows it changes
    /// count in `sqlite3_total_changes()` (`sqlite3VdbeSetChanges` of the nested statement).
    ///
    /// `sqlite3Fts3PrepareStmt` (fts3_write.c:277-292): `SQLITE_PREPARE_FROM_DDL` always, and
    /// `SQLITE_PREPARE_NO_VTAB` unless the statement may use virtual tables (`bAllowVtab`).
    pub(crate) fn exec(&self, ctx: &mut dyn VTabHostContext, sql: &str, params: &[Value]) -> Result<()> {
        ctx.execute_sql_counted_flags(sql, params, PREPARE_FROM_DDL | PREPARE_NO_VTAB).map(|_| ()).map_err(bare_rc)
    }

    pub(crate) fn query(&self, ctx: &mut dyn VTabHostContext, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>> {
        ctx.query_sql_flags(sql, params, PREPARE_FROM_DDL | PREPARE_NO_VTAB).map_err(bare_rc)
    }

    /// [`Self::query`] of a statement that may use virtual tables (`bAllowVtab`: the SELECTs of
    /// the content table's read expression list).
    pub(crate) fn query_allow_vtab(
        &self,
        ctx: &mut dyn VTabHostContext,
        sql: &str,
        params: &[Value],
    ) -> Result<Vec<Vec<Value>>> {
        ctx.query_sql_flags(sql, params, PREPARE_FROM_DDL).map_err(bare_rc)
    }

    /// `fts3Writelock` (fts3_write.c:241)
    pub(crate) fn writelock(&self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        if self.n_pending_data == 0 {
            self.exec(
                ctx,
                &format!("DELETE FROM {} WHERE level = ?", self.tbl("segdir")),
                &[Value::Null],
            )?;
        }
        Ok(())
    }

    /// `getAbsoluteLevel` (fts3_write.c:261)
    pub(crate) fn absolute_level(&self, langid: i32, index: usize, level: i32) -> i64 {
        let base = ((langid as i64) * (self.indexes.len() as i64) + index as i64) * FTS3_SEGDIR_MAXLEVEL;
        base + level as i64
    }

    pub(crate) fn n_index(&self) -> usize {
        self.indexes.len()
    }

    pub(crate) fn merge_count(&self) -> i32 {
        self.n_merge_count
    }

    /// `sqlite3Fts3ReadBlock` (fts3_write.c:1219-1268) reading the whole block. C keeps the
    /// handle in `p->pSegments` between calls (closed by `sqlite3Fts3SegmentsClose`); the
    /// port has no close points for it yet, so each read opens and closes its own handle.
    pub(crate) fn read_block(&mut self, ctx: &mut dyn VTabHostContext, blockid: i64) -> Result<Vec<u8>> {
        let seg = format!("{}_segments", self.name);
        let mut blob = match ctx.blob_open(&seg, "block", blockid, false) {
            Err(e) if e.code == ErrorCode::Error => return Err(corrupt()),
            other => other?,
        };
        let mut out = vec![0u8; ctx.blob_bytes(&blob)];
        let rc = ctx.blob_read(&mut blob, &mut out, 0);
        let _ = ctx.blob_close(blob);
        rc?;
        Ok(out)
    }

    /// `sqlite3Fts3ReadBlock(p, iBlockid, 0, &nBlob, 0)` (fts3_write.c:1219-1269): return the
    /// byte length of a `%_segments` block via `sqlite3_blob_bytes()` without reading its
    /// payload (no overflow-page I/O).
    pub(crate) fn read_block_len(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        blob_slot: &mut Option<sqliters_types::ModuleBlob>,
        blockid: i64,
    ) -> Result<usize> {
        let rc = match blob_slot {
            Some(blob) => ctx.blob_reopen(blob, blockid),
            None => {
                let seg = format!("{}_segments", self.name);
                match ctx.blob_open(&seg, "block", blockid, false) {
                    Ok(blob) => {
                        *blob_slot = Some(blob);
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            }
        };
        if let Err(e) = rc {
            return Err(if e.code == ErrorCode::Error { corrupt() } else { e });
        }
        Ok(ctx.blob_bytes(blob_slot.as_ref().unwrap()))
    }

    // ---- pending terms (fts3_write.c:380-520) ---------------------------------------

    /// `fts3PendingListAppend` (fts3_write.c:~345). `list` is `*pp`.
    pub(crate) fn pending_list_append(list: &mut Option<PendingList>, docid: i64, col: i64, pos: i64) {
        let p = list.get_or_insert_with(PendingList::default);
        let is_new = p.data.is_empty() && p.last_docid == 0 && p.last_col == 0 && p.last_pos == 0;
        let _ = is_new;
        let first = p.data.is_empty();
        if first || p.last_docid != docid {
            let delta = (docid as u64).wrapping_sub(if first { 0 } else { p.last_docid as u64 });
            if !first {
                // the 0 terminator of the previous document
                p.data.push(0);
            }
            put_varint(&mut p.data, delta as i64);
            p.last_col = -1;
            p.last_pos = 0;
            p.last_docid = docid;
        }
        if col > 0 && p.last_col != col {
            put_varint(&mut p.data, 1);
            put_varint(&mut p.data, col);
            p.last_col = col;
            p.last_pos = 0;
        }
        if col >= 0 {
            put_varint(&mut p.data, 2 + pos - p.last_pos);
            p.last_pos = pos;
        }
    }

    /// `fts3PendingTermsAddOne` (fts3_write.c:~410)
    fn pending_terms_add_one(&mut self, col: i64, pos: i64, idx: usize, token: &[u8]) {
        let key = token.to_vec();
        let n_token = token.len() as i64;
        let docid = self.i_prev_docid;
        let mut list = self.indexes[idx].pending.remove(&key);
        if let Some(l) = &list {
            self.n_pending_data -= l.data.len() as i64 + n_token + SIZEOF_HASH_ELEM;
        }
        Self::pending_list_append(&mut list, docid, col, pos);
        let l = list.unwrap();
        self.n_pending_data += l.data.len() as i64 + n_token + SIZEOF_HASH_ELEM;
        self.indexes[idx].pending.insert(key, l);
    }

    /// `fts3PendingTermsAdd` (fts3_write.c:~430). `n_word` is added to `*pnWord`.
    pub(crate) fn pending_terms_add(
        &mut self,
        langid: i32,
        text: Option<&[u8]>,
        i_col: i64,
        n_word_out: &mut u32,
    ) -> Result<()> {
        let Some(text) = text else {
            *n_word_out += 0;
            return Ok(());
        };
        let tokenizer = Arc::clone(&self.tokenizer);
        // xOpen(pTokenizer, zText, -1): the text ends at the first NUL (strlen)
        let text = text.split_once(|&c| c == 0).map_or(text, |(h, _)| h);
        let mut cur = tokenizer.open(text)?;
        if tokenizer.version() >= 1 {
            cur.set_languageid(langid)?;
        }
        let mut n_word: i32 = 0;
        loop {
            let Some(tok) = cur.next()? else { break };
            if tok.position >= n_word {
                n_word = tok.position + 1;
            }
            if tok.position < 0 || tok.text.is_empty() {
                return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
            }
            self.pending_terms_add_one(i_col, tok.position as i64, 0, &tok.text);
            for i in 1..self.indexes.len() {
                let np = self.indexes[i].n_prefix;
                if (tok.text.len() as i32) < np {
                    continue;
                }
                self.pending_terms_add_one(i_col, tok.position as i64, i, &tok.text[..np as usize]);
            }
        }
        *n_word_out += n_word as u32;
        Ok(())
    }

    /// `sqlite3Fts3PendingTermsClear` (fts3_write.c:~560)
    pub(crate) fn pending_terms_clear(&mut self) {
        for ix in &mut self.indexes {
            ix.pending.clear();
        }
        self.n_pending_data = 0;
    }

    /// `fts3PendingTermsDocid` (fts3_write.c:~540)
    pub(crate) fn pending_terms_docid(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        b_delete: bool,
        langid: i32,
        docid: i64,
    ) -> Result<()> {
        if docid < self.i_prev_docid
            || (docid == self.i_prev_docid && !self.b_prev_delete)
            || self.i_prev_langid != langid
            || self.n_pending_data > self.n_max_pending_data
        {
            self.pending_terms_flush(ctx)?;
        }
        self.i_prev_docid = docid;
        self.i_prev_langid = langid;
        self.b_prev_delete = b_delete;
        Ok(())
    }

    /// `sqlite3Fts3PendingTermsFlush` (fts3_write.c:2205)
    pub(crate) fn pending_terms_flush(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        for i in 0..self.indexes.len() {
            match super::segment::segment_merge(self, ctx, self.i_prev_langid, i, FTS3_SEGCURSOR_PENDING) {
                Ok(()) | Err(super::segment::MergeErr::Done) => {}
                Err(super::segment::MergeErr::Err(e)) => return Err(e),
            }
        }
        if self.b_has_stat != 0 && self.n_autoincrmerge == 0xff && self.n_leaf_add > 0 {
            let rows = self.query(
                ctx,
                &format!("SELECT value FROM {} WHERE id=?", self.tbl("stat")),
                &[Value::Integer(FTS_STAT_AUTOINCRMERGE)],
            )?;
            if let Some(row) = rows.first() {
                self.n_autoincrmerge = value_int64(&row[0]) as i32;
                if self.n_autoincrmerge == 1 {
                    self.n_autoincrmerge = 8;
                }
            } else {
                self.n_autoincrmerge = 0;
            }
        }
        self.pending_terms_clear();
        Ok(())
    }
}
