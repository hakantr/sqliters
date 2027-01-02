//! RBU object iterator, imposter table construction, and OAL-stage step execution
//! (`sqlite/ext/rbu/sqlite3rbu.c:750-2850, 3425-3635`).
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use sqliters_types::{ErrorCode, Result, RuntimeValue, SqliteError, Value};

use crate::{Connection, Row, Statement, StepResult};

use super::delta::{
    escape_double_quoted, escape_single_quoted, quote_sql_literal, quote_type,
};

/// Maximum cached `UPDATE` statements (`SQLITE_RBU_UPDATE_CACHESIZE`, `sqlite3rbu.c:106`).
const SQLITE_RBU_UPDATE_CACHESIZE: usize = 16;

/// `RBU_PK_*` (`sqlite3rbu.c:309-314`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i32)]
pub(crate) enum RbuPkType {
    #[default]
    NoTable = 0,
    None = 1,
    Ipk = 2,
    External = 3,
    WithoutRowid = 4,
    Vtab = 5,
}

/// `RBU_INSERT` .. `RBU_UPDATE` (`sqlite3rbu.c:321-328`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RbuOpType {
    Insert,
    Delete,
    Replace,
    IdxDelete,
    IdxInsert,
    Update,
}

/// Shared state accessed by the `rbu_tmp_insert(...)` trigger callback on `dbMain`.
pub(crate) struct TmpInsertShared {
    pub(crate) stmt: Option<Statement>,
    pub(crate) n_index: i64,
    pub(crate) phase_one_step: Arc<AtomicI64>,
}

/// `RbuObjIter` (`sqlite3rbu.c:260-307`).
pub(crate) struct RbuObjIter {
    pub(crate) tbl_iter: Option<Statement>,
    pub(crate) idx_iter: Option<Statement>,

    pub(crate) tbl_cols: Vec<String>,
    pub(crate) tbl_types: Vec<String>,
    pub(crate) tbl_dflts: Vec<Option<String>>,
    pub(crate) src_order: Vec<usize>,
    pub(crate) tbl_pk: Vec<u8>,
    pub(crate) not_null: Vec<u8>,
    /// `None` when table has no auxiliary indexes (`pIter->abIndexed == 0`).
    pub(crate) indexed: Option<Vec<u8>>,
    pub(crate) cached: bool,
    pub(crate) e_type: RbuPkType,

    pub(crate) b_cleanup: bool,
    pub(crate) z_tbl: Option<String>,
    pub(crate) z_data_tbl: Option<String>,
    pub(crate) z_idx: Option<String>,
    pub(crate) i_tnum: i32,
    pub(crate) i_pk_tnum: i32,
    pub(crate) b_unique: bool,
    pub(crate) n_index: i64,

    pub(crate) n_col: usize,
    pub(crate) p_select: Option<Statement>,
    pub(crate) p_insert: Option<Statement>,
    pub(crate) p_delete: Option<Statement>,
    pub(crate) tmp_insert: Arc<Mutex<TmpInsertShared>>,
    pub(crate) idx_col_spans: Vec<String>,
    pub(crate) update_cache: Vec<(String, Statement)>,
}

impl RbuObjIter {
    pub(crate) fn new(phase_one_step: Arc<AtomicI64>) -> Self {
        Self {
            tbl_iter: None,
            idx_iter: None,
            tbl_cols: Vec::new(),
            tbl_types: Vec::new(),
            tbl_dflts: Vec::new(),
            src_order: Vec::new(),
            tbl_pk: Vec::new(),
            not_null: Vec::new(),
            indexed: None,
            cached: false,
            e_type: RbuPkType::NoTable,
            b_cleanup: false,
            z_tbl: None,
            z_data_tbl: None,
            z_idx: None,
            i_tnum: 0,
            i_pk_tnum: 0,
            b_unique: false,
            n_index: 0,
            n_col: 0,
            p_select: None,
            p_insert: None,
            p_delete: None,
            tmp_insert: Arc::new(Mutex::new(TmpInsertShared {
                stmt: None,
                n_index: 0,
                phase_one_step,
            })),
            idx_col_spans: Vec::new(),
            update_cache: Vec::new(),
        }
    }

    pub(crate) fn free_cols(&mut self) {
        self.tbl_cols.clear();
        self.tbl_types.clear();
        self.tbl_dflts.clear();
        self.src_order.clear();
        self.tbl_pk.clear();
        self.not_null.clear();
        self.indexed = None;
        self.cached = false;
        self.e_type = RbuPkType::NoTable;
        self.n_index = 0;
        if let Ok(mut g) = self.tmp_insert.lock() {
            g.n_index = 0;
        }
    }

    pub(crate) fn clear_statements(&mut self) {
        self.p_select = None;
        self.p_insert = None;
        self.p_delete = None;
        if let Ok(mut g) = self.tmp_insert.lock() {
            g.stmt = None;
        }
        self.update_cache.clear();
        self.idx_col_spans.clear();
        self.n_col = 0;
    }

    pub(crate) fn finalize(&mut self) {
        self.clear_statements();
        self.tbl_iter = None;
        self.idx_iter = None;
        self.free_cols();
        self.b_cleanup = false;
        self.z_tbl = None;
        self.z_data_tbl = None;
        self.z_idx = None;
        self.i_tnum = 0;
        self.i_pk_tnum = 0;
        self.b_unique = false;
    }

    /// `rbuObjIterFirst` (`sqlite3rbu.c:971-993`).
    pub(crate) fn first(
        &mut self,
        db_main: &Connection,
        db_rbu: &Connection,
        is_vacuum: bool,
    ) -> Result<()> {
        self.finalize();
        let extra = if is_vacuum {
            "AND rootpage!=0 AND rootpage IS NOT NULL"
        } else {
            ""
        };
        let tbl_sql = format!(
            "SELECT rbu_target_name(name, type='view') AS target, name \
             FROM sqlite_schema \
             WHERE type IN ('table', 'view') AND target IS NOT NULL \
             {extra} \
             ORDER BY name"
        );
        self.tbl_iter = Some(db_rbu.prepare(&tbl_sql)?);
        self.idx_iter = Some(db_main.prepare(
            // sqlite3rbu.c:1033 (trunk b74c1ab): substr(sql, 8, 6)=='UNIQUE'
            "SELECT name, rootpage, sql IS NULL OR substr(sql, 8, 6)=='UNIQUE' \
             FROM main.sqlite_schema \
             WHERE type='index' AND tbl_name = ?",
        )?);
        self.b_cleanup = true;
        self.next(db_main)
    }

    /// `rbuObjIterNext` (`sqlite3rbu.c:840-904`).
    pub(crate) fn next(&mut self, db_main: &Connection) -> Result<()> {
        self.clear_statements();
        if self.z_idx.is_none() {
            db_main.execute_batch(
                "DROP TRIGGER IF EXISTS temp.rbu_insert_tr;\
                 DROP TRIGGER IF EXISTS temp.rbu_update1_tr;\
                 DROP TRIGGER IF EXISTS temp.rbu_update2_tr;\
                 DROP TRIGGER IF EXISTS temp.rbu_delete_tr;",
            )?;
        }

        if self.b_cleanup {
            self.free_cols();
            self.b_cleanup = false;
            let tbl_iter = self.tbl_iter.as_mut().ok_or_else(|| {
                SqliteError::new(ErrorCode::Internal, "missing RBU table iterator")
            })?;
            match tbl_iter.step()? {
                StepResult::Row(row) => {
                    self.z_tbl = row.get_str(0).map(str::to_string);
                    self.z_data_tbl = row.get_str(1).map(str::to_string);
                    if self.z_tbl.is_none() || self.z_data_tbl.is_none() {
                        return Err(SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()));
                    }
                }
                StepResult::Done => {
                    tbl_iter.reset()?;
                    self.z_tbl = None;
                    self.z_data_tbl = None;
                }
            }
        } else {
            let idx_iter = self.idx_iter.as_mut().ok_or_else(|| {
                SqliteError::new(ErrorCode::Internal, "missing RBU index iterator")
            })?;
            if self.z_idx.is_none() {
                let z_tbl = self.z_tbl.as_deref().unwrap_or("");
                idx_iter.bind_text(1, z_tbl)?;
            }
            match idx_iter.step()? {
                StepResult::Row(row) => {
                    self.z_idx = row.get_str(0).map(str::to_string);
                    self.i_tnum = row.get_i64(1).unwrap_or(0) as i32;
                    self.b_unique = row.get_i64(2).unwrap_or(0) != 0;
                    if self.z_idx.is_none() {
                        return Err(SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()));
                    }
                }
                StepResult::Done => {
                    idx_iter.reset()?;
                    self.b_cleanup = true;
                    self.z_idx = None;
                }
            }
        }
        Ok(())
    }

    /// `rbuTableType` (`sqlite3rbu.c:1285-1363`).
    fn table_type(db_main: &Connection, z_tab: &str) -> Result<(RbuPkType, i32, i32)> {
        let mut s0 = db_main.prepare(&format!(
            "SELECT (sql COLLATE nocase BETWEEN 'CREATE VIRTUAL' AND 'CREATE VIRTUAM'), rootpage \
             FROM sqlite_schema WHERE name={}",
            quote_sql_literal(Some(z_tab))
        ))?;
        let StepResult::Row(r0) = s0.step()? else {
            return Ok((RbuPkType::NoTable, 0, 0));
        };
        if r0.get_i64(0).unwrap_or(0) != 0 {
            return Ok((RbuPkType::Vtab, 0, 0));
        }
        let i_tnum = r0.get_i64(1).unwrap_or(0) as i32;
        drop(s0);

        let mut s1 = db_main.prepare(&format!(
            "PRAGMA index_list={}",
            quote_sql_literal(Some(z_tab))
        ))?;
        while let StepResult::Row(r1) = s1.step()? {
            let z_orig = r1.get_str(3);
            let z_idx = r1.get_str(1);
            if let (Some(orig), Some(idx)) = (z_orig, z_idx)
                && orig.starts_with('p')
            {
                let mut s2 = db_main.prepare(&format!(
                    "SELECT rootpage FROM sqlite_schema WHERE name = {}",
                    quote_sql_literal(Some(idx))
                ))?;
                if let StepResult::Row(r2) = s2.step()? {
                    let i_pk = r2.get_i64(0).unwrap_or(0) as i32;
                    return Ok((RbuPkType::External, i_tnum, i_pk));
                }
                return Ok((RbuPkType::WithoutRowid, i_tnum, 0));
            }
        }
        drop(s1);

        let mut s3 = db_main.prepare(&format!(
            "PRAGMA table_info={}",
            quote_sql_literal(Some(z_tab))
        ))?;
        while let StepResult::Row(r3) = s3.step()? {
            if r3.get_i64(5).unwrap_or(0) > 0 {
                return Ok((RbuPkType::Ipk, i_tnum, 0));
            }
        }
        Ok((RbuPkType::None, i_tnum, 0))
    }

    /// `rbuTableIsStrict` (`sqlite3rbu.c:1420-1434`).
    fn table_is_strict(db_main: &Connection, z_tbl: &str) -> Result<bool> {
        let mut stmt = db_main.prepare(&format!(
            "PRAGMA main.table_list({})",
            quote_sql_literal(Some(z_tbl))
        ))?;
        if let StepResult::Row(row) = stmt.step()? {
            Ok(row.get_i64(5).unwrap_or(0) != 0)
        } else {
            Ok(false)
        }
    }

    /// `rbuObjIterCacheIndexedCols` (`sqlite3rbu.c:1369-1413`).
    fn cache_indexed_cols(&mut self, db_main: &Connection) -> Result<()> {
        let z_tbl = self.z_tbl.as_deref().unwrap_or("");
        let mut ab_indexed = self.tbl_pk.clone();
        let mut b_index = false;
        self.n_index = 0;

        let mut p_list = db_main.prepare(&format!(
            "PRAGMA main.index_list = {}",
            quote_sql_literal(Some(z_tbl))
        ))?;
        while let StepResult::Row(r) = p_list.step()? {
            let Some(z_idx) = r.get_str(1).map(str::to_string) else {
                break;
            };
            let b_partial = r.get_i64(4).unwrap_or(0) != 0;
            if b_partial {
                ab_indexed.fill(1);
            }
            let mut p_xinfo = db_main.prepare(&format!(
                "PRAGMA main.index_xinfo = {}",
                quote_sql_literal(Some(&z_idx))
            ))?;
            while let StepResult::Row(xr) = p_xinfo.step()? {
                let i_cid = xr.get_i64(1).unwrap_or(-1) as i32;
                if i_cid >= 0 && (i_cid as usize) < ab_indexed.len() {
                    ab_indexed[i_cid as usize] = 1;
                }
                if i_cid == -2 {
                    ab_indexed.fill(1);
                }
            }
            b_index = true;
            self.n_index += 1;
        }

        if self.e_type == RbuPkType::WithoutRowid {
            self.n_index -= 1;
        }
        self.indexed = if b_index { Some(ab_indexed) } else { None };
        if let Ok(mut g) = self.tmp_insert.lock() {
            g.n_index = self.n_index;
        }
        Ok(())
    }

    /// `rbuObjIterCacheTableInfo` (`sqlite3rbu.c:1445-1565`).
    pub(crate) fn cache_table_info(
        &mut self,
        db_main: &Connection,
        db_rbu: &Connection,
        is_vacuum: bool,
    ) -> Result<()> {
        if self.cached {
            return Ok(());
        }
        let z_tbl = self.z_tbl.clone().unwrap_or_default();
        let z_data_tbl = self.z_data_tbl.clone().unwrap_or_default();

        let (e_type, i_tnum, i_pk_tnum) = Self::table_type(db_main, &z_tbl)?;
        if e_type == RbuPkType::NoTable {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("no such table: {z_tbl}"),
            ));
        }
        self.e_type = e_type;
        self.i_pk_tnum = i_pk_tnum;
        if self.z_idx.is_none() {
            self.i_tnum = i_tnum;
        }

        let stmt = db_rbu.prepare(&format!(
            "SELECT * FROM '{}'",
            escape_single_quoted(&z_data_tbl)
        ))?;
        let col_names = stmt.column_names().to_vec();
        drop(stmt);

        let mut b_rbu_rowid = false;
        self.tbl_cols.clear();
        self.src_order.clear();
        for col in col_names {
            if col.len() < 4 || !col[..4].eq_ignore_ascii_case("rbu_") {
                let idx = self.tbl_cols.len();
                self.src_order.push(idx);
                self.tbl_cols.push(col);
            } else if col.eq_ignore_ascii_case("rbu_rowid") {
                b_rbu_rowid = true;
            }
        }

        if !is_vacuum
            && b_rbu_rowid != matches!(self.e_type, RbuPkType::Vtab | RbuPkType::None)
        {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!(
                    "table {} {} rbu_rowid column",
                    escape_single_quoted(&z_data_tbl),
                    if b_rbu_rowid { "may not have" } else { "requires" }
                ),
            ));
        }

        let b_strict = Self::table_is_strict(db_main, &z_tbl)?;
        let n_tbl_col = self.tbl_cols.len();
        self.tbl_types = vec![String::new(); n_tbl_col];
        self.tbl_dflts = vec![None; n_tbl_col];
        self.tbl_pk = vec![0; n_tbl_col];
        self.not_null = vec![0; n_tbl_col];

        let mut xinfo = db_main.prepare(&format!(
            "PRAGMA table_xinfo({})",
            quote_sql_literal(Some(&z_tbl))
        ))?;
        let mut i_order = 0usize;
        while let StepResult::Row(r) = xinfo.step()? {
            let Some(z_name) = r.get_str(1).map(str::to_string) else {
                break;
            };
            let e_hidden = r.get_i64(6).unwrap_or(0);
            if e_hidden == 1 {
                continue;
            }
            if e_hidden != 0 {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("generated columns not supported: {z_tbl}.{z_name}"),
                ));
            }
            let found = (i_order..n_tbl_col).find(|&i| self.tbl_cols[i] == z_name);
            let Some(i) = found else {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!(
                        "column missing from {}: {z_name}",
                        escape_single_quoted(&z_data_tbl)
                    ),
                ));
            };
            let i_pk = r.get_i64(5).unwrap_or(0) as u8;
            let b_not_null = r.get_i64(3).unwrap_or(0) != 0;
            let raw_type = r.get_str(2).unwrap_or("");
            let dflt = r.get_str(4).map(str::to_string);

            if i != i_order {
                self.src_order.swap(i, i_order);
                self.tbl_cols.swap(i, i_order);
            }
            let effective_type = if b_strict && raw_type.eq_ignore_ascii_case("ANY") {
                ""
            } else {
                raw_type
            };
            self.tbl_types[i_order] = quote_type(effective_type);
            self.tbl_dflts[i_order] = dflt;
            self.tbl_pk[i_order] = i_pk;
            self.not_null[i_order] = u8::from(b_not_null || i_pk != 0);
            i_order += 1;
        }
        drop(xinfo);

        self.cache_indexed_cols(db_main)?;
        self.cached = true;
        Ok(())
    }

    /// `rbuObjIterGetCollist` (`sqlite3rbu.c:1572-1583`).
    fn get_collist(&self) -> String {
        let mut out = String::new();
        for (i, c) in self.tbl_cols.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push('"');
            out.push_str(&escape_double_quoted(c));
            out.push('"');
        }
        out
    }

    /// `rbuWithoutRowidPKInfo` (`sqlite3rbu.c:1597`, trunk `aa424cf`): returns
    /// `(col_name, collation, is_desc)` for each PRIMARY KEY column of a `WITHOUT ROWID` table.
    fn without_rowid_pk_info(&self, db_main: &Connection) -> Result<Vec<(String, String, bool)>> {
        let z_tbl = self.z_tbl.as_deref().unwrap_or("");
        let mut xlist = db_main.prepare(&format!(
            "PRAGMA main.index_list = {}",
            quote_sql_literal(Some(z_tbl))
        ))?;
        let mut pk_idx = None;
        while let StepResult::Row(r) = xlist.step()? {
            if r.get_str(3) == Some("pk") {
                pk_idx = r.get_str(1).map(str::to_string);
                break;
            }
        }
        drop(xlist);

        let mut cols = Vec::new();
        if let Some(idx_name) = pk_idx {
            let mut xinfo = db_main.prepare(&format!(
                "PRAGMA main.index_xinfo = {}",
                quote_sql_literal(Some(&idx_name))
            ))?;
            while let StepResult::Row(r) = xinfo.step()? {
                if r.get_i64(5).unwrap_or(0) != 0 {
                    let z_col = r.get_str(2).unwrap_or("").to_string();
                    let z_coll = r.get_str(4).unwrap_or("BINARY").to_string();
                    let is_desc = r.get_i64(3).unwrap_or(0) != 0;
                    cols.push((z_col, z_coll, is_desc));
                }
            }
        }
        Ok(cols)
    }

    /// `rbuObjIterGetPkList` (`sqlite3rbu.c:1632-1675`, trunk `f3e71ef`).
    fn get_pk_list(&self, db_main: &Connection, pre: &str, sep: &str, post: &str) -> Result<String> {
        let mut out = String::new();
        if self.e_type == RbuPkType::WithoutRowid {
            for (idx, (z_col, z_coll, _)) in self.without_rowid_pk_info(db_main)?.iter().enumerate() {
                if idx > 0 {
                    out.push_str(sep);
                }
                out.push_str(&format!(
                    "{pre}\"{}\" COLLATE {}{post}",
                    escape_double_quoted(z_col),
                    quote_sql_literal(Some(z_coll.as_str())),
                ));
            }
            return Ok(out);
        }
        let mut i_pk: u8 = 1;
        let mut first = true;
        while let Some(i) = self.tbl_pk.iter().position(|&p| p == i_pk) {
            if !first {
                out.push_str(sep);
            }
            first = false;
            out.push_str(pre);
            out.push('"');
            out.push_str(&escape_double_quoted(&self.tbl_cols[i]));
            out.push('"');
            out.push_str(post);
            i_pk += 1;
        }
        Ok(out)
    }

    /// `rbuVacuumTableStart` (`sqlite3rbu.c:1636-1680`).
    fn vacuum_table_start(
        &self,
        db_main: &Connection,
        b_rowid: bool,
        z_write: &str,
    ) -> Result<Option<String>> {
        let z_tbl = escape_double_quoted(self.z_tbl.as_deref().unwrap_or(""));
        if b_rowid {
            let mut stmt = db_main.prepare(&format!(
                "SELECT max(_rowid_) FROM \"{z_write}{z_tbl}\""
            ))?;
            if let StepResult::Row(row) = stmt.step()? {
                let i_max = row.get_i64(0).unwrap_or(0);
                return Ok(Some(format!(" WHERE _rowid_ > {i_max} ")));
            }
            Ok(None)
        } else {
            let z_order = self.get_pk_list(db_main, "", ", ", " DESC")?;
            let z_select = self.get_pk_list(db_main, "quote(", "||','||", ")")?;
            let z_list = self.get_pk_list(db_main, "", ", ", "")?;
            let mut stmt = db_main.prepare(&format!(
                "SELECT {z_select} FROM \"{z_write}{z_tbl}\" ORDER BY {z_order} LIMIT 1"
            ))?;
            if let StepResult::Row(row) = stmt.step()? {
                let z_val = row.get_str(0).unwrap_or("");
                return Ok(Some(format!(" WHERE ({z_list}) > ({z_val}) ")));
            }
            Ok(None)
        }
    }

    /// `rbuVacuumIndexStart` (`sqlite3rbu.c:1703-1790`).
    fn vacuum_index_start(&self, db_main: &Connection) -> Result<Option<String>> {
        let z_idx = self.z_idx.as_deref().unwrap_or("");
        let z_tbl = escape_double_quoted(self.z_tbl.as_deref().unwrap_or(""));

        let mut z_order = String::new();
        let mut z_lhs = String::new();
        let mut z_select = String::new();
        let mut i_col = 0usize;

        let mut xinfo = db_main.prepare(&format!(
            "PRAGMA main.index_xinfo = {}",
            quote_sql_literal(Some(z_idx))
        ))?;
        while let StepResult::Row(r) = xinfo.step()? {
            let i_cid = r.get_i64(1).unwrap_or(-1) as i32;
            let b_desc = r.get_i64(3).unwrap_or(0) != 0;
            let z_collate = r.get_str(4).unwrap_or("BINARY");
            if b_desc {
                return Ok(None);
            }
            let z_col: &str = if i_cid < 0 {
                if self.e_type == RbuPkType::Ipk {
                    let pk_pos = self.tbl_pk.iter().position(|&p| p != 0).unwrap_or(0);
                    &self.tbl_cols[pk_pos]
                } else {
                    "_rowid_"
                }
            } else {
                &self.tbl_cols[i_cid as usize]
            };
            let esc_col = escape_double_quoted(z_col);
            let q_coll = quote_sql_literal(Some(z_collate));
            if i_col > 0 {
                z_lhs.push_str(", ");
                z_order.push_str(", ");
                z_select.push_str(", ");
            }
            z_lhs.push_str(&format!(" \"{esc_col}\" COLLATE {q_coll}"));
            z_order.push_str(&format!(
                " \"rbu_imp_{i_col}{esc_col}\" COLLATE {q_coll} DESC"
            ));
            z_select.push_str(&format!(" quote(\"rbu_imp_{i_col}{esc_col}\")"));
            i_col += 1;
        }
        drop(xinfo);

        let mut sel = db_main.prepare(&format!(
            "SELECT {z_select} FROM \"rbu_imp_{z_tbl}\" ORDER BY {z_order} LIMIT 1"
        ))?;
        if let StepResult::Row(r) = sel.step()? {
            let mut z_vector = String::new();
            for c in 0..self.n_col {
                let Some(z_quoted) = r.get_str(c) else {
                    return Err(SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()));
                };
                if z_quoted.starts_with('N') {
                    return Ok(None);
                }
                if c > 0 {
                    z_vector.push_str(", ");
                }
                z_vector.push_str(z_quoted);
            }
            return Ok(Some(format!("({z_lhs}) > ({z_vector})")));
        }
        Ok(None)
    }

    /// `rbuObjIterGetIndexCols` (`sqlite3rbu.c:1815-1910`).
    fn get_index_cols(
        &self,
        db_main: &Connection,
        is_vacuum: bool,
    ) -> Result<(String, String, String, String, usize)> {
        let z_idx = self.z_idx.as_deref().unwrap_or("");
        let mut z_ret = String::new();
        let mut z_imp_cols = String::new();
        let mut z_imp_pk = String::new();
        let mut z_where = String::new();
        let mut n_bind = 0usize;

        let mut xinfo = db_main.prepare(&format!(
            "PRAGMA main.index_xinfo = {}",
            quote_sql_literal(Some(z_idx))
        ))?;
        while let StepResult::Row(r) = xinfo.step()? {
            let i_seq = r.get_i64(0).unwrap_or(0) as usize;
            let i_cid = r.get_i64(1).unwrap_or(-1) as i32;
            let b_desc = r.get_i64(3).unwrap_or(0) != 0;
            let z_collate = r.get_str(4).unwrap_or("BINARY");
            let is_key = r.get_i64(5).unwrap_or(0) != 0;

            let q_coll = quote_sql_literal(Some(z_collate));
            let com = if n_bind == 0 { "" } else { ", " };
            let and = if n_bind == 0 { "" } else { " AND " };

            let (z_col_esc, z_type) = if i_cid == -2 {
                let span = self
                    .idx_col_spans
                    .get(i_seq)
                    .map(String::as_str)
                    .unwrap_or("");
                z_ret.push_str(&format!("{com}({span}) COLLATE {q_coll}"));
                (String::new(), String::new())
            } else {
                let (z_col, ty): (&str, &str) = if i_cid < 0 {
                    let c = if self.e_type == RbuPkType::Ipk {
                        let pk_pos = self.tbl_pk.iter().position(|&p| p != 0).unwrap_or(0);
                        self.tbl_cols[pk_pos].as_str()
                    } else if is_vacuum {
                        "_rowid_"
                    } else {
                        "rbu_rowid"
                    };
                    (c, "INTEGER")
                } else {
                    (
                        self.tbl_cols[i_cid as usize].as_str(),
                        self.tbl_types[i_cid as usize].as_str(),
                    )
                };
                let esc = escape_double_quoted(z_col);
                z_ret.push_str(&format!("{com}\"{esc}\" COLLATE {q_coll}"));
                (esc, ty.to_string())
            };

            if !self.b_unique || is_key {
                let order = if b_desc { " DESC" } else { "" };
                let pk_com = if z_imp_pk.is_empty() { "" } else { ", " };
                z_imp_pk.push_str(&format!("{pk_com}\"rbu_imp_{n_bind}{z_col_esc}\"{order}"));
            }
            z_imp_cols.push_str(&format!(
                "{com}\"rbu_imp_{n_bind}{z_col_esc}\" {z_type} COLLATE {q_coll}"
            ));
            z_where.push_str(&format!("{and}\"rbu_imp_{n_bind}{z_col_esc}\" IS ?"));
            n_bind += 1;
        }
        Ok((z_ret, z_imp_cols, z_imp_pk, z_where, n_bind))
    }

    /// `rbuObjIterGetOldlist` (`sqlite3rbu.c:1926-1953`).
    fn get_oldlist(&self, z_obj: &str) -> String {
        let Some(ref indexed) = self.indexed else {
            return String::new();
        };
        let mut out = String::new();
        for (i, col) in self.tbl_cols.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            if indexed.get(i).copied().unwrap_or(0) != 0 {
                out.push_str(&format!("{z_obj}.\"{}\"", escape_double_quoted(col)));
            } else {
                out.push_str("NULL");
            }
        }
        if matches!(self.e_type, RbuPkType::External | RbuPkType::None) {
            out.push_str(&format!(", {z_obj}._rowid_"));
        }
        out
    }

    /// `rbuObjIterGetWhere` (`sqlite3rbu.c:2026-2060`, trunk `aa424cf`).
    fn get_where(&self, db_main: &Connection) -> Result<String> {
        if matches!(self.e_type, RbuPkType::Vtab | RbuPkType::None) {
            Ok(format!("_rowid_ = ?{}", self.tbl_cols.len() + 1))
        } else if self.e_type == RbuPkType::External {
            let mut inner = String::new();
            for (i, &pk) in self.tbl_pk.iter().enumerate() {
                if pk != 0 {
                    if !inner.is_empty() {
                        inner.push_str(" AND ");
                    }
                    inner.push_str(&format!("c{i}=?{}", i + 1));
                }
            }
            Ok(format!("_rowid_ = (SELECT id FROM rbu_imposter2 WHERE {inner})"))
        } else if self.e_type == RbuPkType::WithoutRowid {
            // sqlite3rbu.c:2029-2052 (trunk aa424cf): use PRIMARY KEY collations
            let mut out = String::new();
            for (z_col, z_coll, _) in self.without_rowid_pk_info(db_main)? {
                let i = self
                    .tbl_cols
                    .iter()
                    .position(|c| c == &z_col)
                    .unwrap_or_else(|| self.tbl_cols.len().saturating_sub(1));
                if !out.is_empty() {
                    out.push_str(" AND ");
                }
                out.push_str(&format!(
                    "\"{}\" COLLATE {}=?{}",
                    escape_double_quoted(&z_col),
                    quote_sql_literal(Some(z_coll.as_str())),
                    i + 1
                ));
            }
            Ok(out)
        } else {
            let mut out = String::new();
            for (i, &pk) in self.tbl_pk.iter().enumerate() {
                if pk != 0 {
                    if !out.is_empty() {
                        out.push_str(" AND ");
                    }
                    out.push_str(&format!(
                        "\"{}\"=?{}",
                        escape_double_quoted(&self.tbl_cols[i]),
                        i + 1
                    ));
                }
            }
            Ok(out)
        }
    }

    /// `rbuObjIterGetSetlist` (`sqlite3rbu.c:2035-2075`).
    fn get_setlist(&self, z_mask: &str) -> Result<Option<String>> {
        let mask_bytes = z_mask.as_bytes();
        if mask_bytes.len() != self.tbl_cols.len() {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "invalid rbu_control value",
            ));
        }
        let mut out = String::new();
        for i in 0..self.tbl_cols.len() {
            let c = mask_bytes[self.src_order[i]];
            let col = escape_double_quoted(&self.tbl_cols[i]);
            let sep = if out.is_empty() { "" } else { ", " };
            match c {
                b'x' => out.push_str(&format!("{sep}\"{col}\"=?{}", i + 1)),
                b'd' => out.push_str(&format!("{sep}\"{col}\"=rbu_delta(\"{col}\", ?{})", i + 1)),
                b'f' => out.push_str(&format!(
                    "{sep}\"{col}\"=rbu_fossil_delta(\"{col}\", ?{})",
                    i + 1
                )),
                _ => {}
            }
        }
        if out.is_empty() {
            Ok(None)
        } else {
            Ok(Some(out))
        }
    }

    fn get_bindlist(n_bind: usize) -> String {
        let mut s = String::with_capacity(n_bind * 2);
        for i in 0..n_bind {
            if i > 0 {
                s.push(',');
            }
            s.push('?');
        }
        s
    }

    /// `rbuWithoutRowidPK` (`sqlite3rbu.c:2180-2205`, trunk `6e5e947` + `aa424cf`).
    fn without_rowid_pk(&self, db_main: &Connection) -> Result<String> {
        let mut out = String::from("PRIMARY KEY(");
        for (idx, (z_col, z_coll, is_desc)) in self.without_rowid_pk_info(db_main)?.iter().enumerate() {
            if idx > 0 {
                out.push_str(", ");
            }
            let desc = if *is_desc { " DESC" } else { "" };
            out.push_str(&format!(
                "\"{}\" COLLATE {}{desc}",
                escape_double_quoted(z_col),
                quote_sql_literal(Some(z_coll.as_str())),
            ));
        }
        out.push(')');
        Ok(out)
    }

    /// `rbuCreateImposterTable2` (`sqlite3rbu.c:2182-2235`).
    fn create_imposter_table2(&self, db_main: &Connection) -> Result<()> {
        if self.e_type != RbuPkType::External {
            return Ok(());
        }
        let tnum = self.i_pk_tnum;
        let mut q = db_main.prepare("SELECT name FROM sqlite_schema WHERE rootpage = ?")?;
        q.bind(1, i64::from(tnum))?;
        let z_idx = if let StepResult::Row(r) = q.step()? {
            r.get_str(0).map(str::to_string)
        } else {
            None
        };
        drop(q);

        let mut z_cols = String::new();
        let mut z_pk = String::new();
        if let Some(idx_name) = z_idx {
            let mut xinfo = db_main.prepare(&format!(
                "PRAGMA main.index_xinfo = {}",
                quote_sql_literal(Some(&idx_name))
            ))?;
            while let StepResult::Row(r) = xinfo.step()? {
                if r.get_i64(5).unwrap_or(0) != 0 {
                    let i_cid = r.get_i64(1).unwrap_or(0) as usize;
                    let b_desc = r.get_i64(3).unwrap_or(0) != 0;
                    let z_coll = quote_sql_literal(Some(r.get_str(4).unwrap_or("BINARY")));
                    let comma = if z_cols.is_empty() { "" } else { ", " };
                    z_cols.push_str(&format!(
                        "{comma}c{i_cid} {} COLLATE {z_coll}",
                        self.tbl_types[i_cid]
                    ));
                    z_pk.push_str(&format!(
                        "{comma}c{i_cid}{}",
                        if b_desc { " DESC" } else { "" }
                    ));
                }
            }
        }
        z_cols.push_str(", id INTEGER");

        db_main.test_control_imposter("main", 1, i64::from(tnum))?;
        let res = db_main.execute_params(
            &format!("CREATE TABLE rbu_imposter2({z_cols}, PRIMARY KEY({z_pk})) WITHOUT ROWID"),
            &[],
        );
        let _ = db_main.test_control_imposter("main", 0, 0);
        res?;
        Ok(())
    }

    /// `rbuCreateImposterTable` (`sqlite3rbu.c:2257-2299`).
    fn create_imposter_table(&self, db_main: &Connection) -> Result<()> {
        if self.e_type == RbuPkType::Vtab {
            return Ok(());
        }
        let z_tbl = self.z_tbl.as_deref().unwrap_or("");
        let tnum = self.i_tnum;
        db_main.test_control_imposter("main", 0, 1)?;

        let mut z_sql = String::new();
        for i in 0..self.tbl_cols.len() {
            let z_col = &self.tbl_cols[i];
            let meta = db_main
                .table_column_metadata(Some("main"), z_tbl, Some(z_col))
                .map_err(|e| SqliteError::new(e.code, ""))?;
            let z_coll = quote_sql_literal(Some(meta.collation.as_str()));
            let z_pk = if self.e_type == RbuPkType::Ipk && self.tbl_pk[i] != 0 {
                "PRIMARY KEY "
            } else {
                ""
            };
            if i > 0 {
                z_sql.push_str(", ");
            }
            // sqlite3rbu.c:2246-2310 (trunk 987b359): restore parentheses around non-identifier
            // DEFAULT expressions and include a newline in case zDflt ends with a "--" comment.
            let z_dflt = self.tbl_dflts[i].as_deref();
            let b_paren = z_dflt.is_some_and(|d| {
                let b = d.as_bytes();
                !matches!(b.first(), Some(b'"' | b'[' | b'`'))
                    && b.iter()
                        .any(|&c| !c.is_ascii_alphanumeric() && c != b'_' && c != b'$' && (c & 0x80) == 0)
            });
            z_sql.push_str(&format!(
                "\"{}\" {} {}COLLATE {}{}{}{}{}{}",
                escape_double_quoted(z_col),
                self.tbl_types[i],
                z_pk,
                z_coll,
                if self.not_null[i] != 0 {
                    " NOT NULL"
                } else {
                    ""
                },
                if z_dflt.is_some() { " DEFAULT " } else { "" },
                if b_paren { "(" } else { "" },
                z_dflt.unwrap_or(""),
                if b_paren { "\n)" } else { "" },
            ));
        }
        if self.e_type == RbuPkType::WithoutRowid {
            let pk = self.without_rowid_pk(db_main)?;
            z_sql.push_str(", ");
            z_sql.push_str(&pk);
        }

        let wr = if self.e_type == RbuPkType::WithoutRowid {
            " WITHOUT ROWID"
        } else {
            ""
        };
        db_main.test_control_imposter("main", 1, i64::from(tnum))?;
        let res = db_main.execute_params(
            &format!(
                "CREATE TABLE \"rbu_imp_{}\"({z_sql}){wr}",
                escape_double_quoted(z_tbl)
            ),
            &[],
        );
        let _ = db_main.test_control_imposter("main", 0, 0);
        res?;
        Ok(())
    }

    /// `rbuObjIterPrepareTmpInsert` (`sqlite3rbu.c:2312-2328`).
    fn prepare_tmp_insert(
        &mut self,
        db_rbu: &Connection,
        z_state_db: &str,
        z_collist: &str,
        z_rbu_rowid: &str,
    ) -> Result<()> {
        let b_rbu_rowid = usize::from(matches!(self.e_type, RbuPkType::External | RbuPkType::None));
        let z_bind = Self::get_bindlist(self.tbl_cols.len() + 1 + b_rbu_rowid);
        let z_data_tbl = escape_single_quoted(self.z_data_tbl.as_deref().unwrap_or(""));
        let stmt = db_rbu.prepare(&format!(
            "INSERT INTO {z_state_db}.'rbu_tmp_{z_data_tbl}'(rbu_control,{z_collist}{z_rbu_rowid}) VALUES({z_bind})"
        ))?;
        if let Ok(mut g) = self.tmp_insert.lock() {
            g.stmt = Some(stmt);
        }
        Ok(())
    }

    /// `rbuObjIterGetIndexWhere` (`sqlite3rbu.c:2356-2437`).
    fn get_index_where(&mut self, db_main: &Connection) -> Result<Option<String>> {
        self.idx_col_spans.clear();
        let z_idx = self.z_idx.as_deref().unwrap_or("");
        let mut stmt = db_main.prepare(
            "SELECT trim(sql) FROM sqlite_schema WHERE type='index' AND name=?",
        )?;
        stmt.bind_text(1, z_idx)?;
        let StepResult::Row(r) = stmt.step()? else {
            return Ok(None);
        };
        let Some(z_sql) = r.get_str(0).map(str::to_string) else {
            return Ok(None);
        };
        let bytes = z_sql.as_bytes();
        let mut n_paren = 0i32;
        let mut span_start = 0usize;
        let mut i = 0usize;
        while i < bytes.len() {
            let c = bytes[i];
            if c == b'(' {
                if n_paren == 0 {
                    span_start = i + 1;
                }
                n_paren += 1;
            } else if c == b')' {
                n_paren -= 1;
                if n_paren == 0 {
                    self.idx_col_spans.push(z_sql[span_start..i].to_string());
                }
            } else if c == b',' && n_paren == 1 {
                self.idx_col_spans.push(z_sql[span_start..i].to_string());
                span_start = i + 1;
            } else if c == b'"' || c == b'\'' || c == b'`' {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == c {
                        if bytes.get(i + 1) != Some(&c) {
                            break;
                        }
                        i += 1;
                    }
                    i += 1;
                }
            } else if c == b'[' {
                i += 1;
                while i < bytes.len() && bytes[i] != b']' {
                    i += 1;
                }
            } else if c == b'-' && bytes.get(i + 1) == Some(&b'-') {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                if i >= bytes.len() {
                    break;
                }
            } else if c == b'/' && bytes.get(i + 1) == Some(&b'*') {
                i += 2;
                while i < bytes.len() && !(bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/')) {
                    i += 1;
                }
                if i >= bytes.len() {
                    break;
                }
                i += 1;
            } else if (c == b'w' || c == b'W') && n_paren == 0 && !self.idx_col_spans.is_empty() {
                // sqlite3rbu.c:2466-2474 (trunk b73a83e + 64562cb): only whitespace/comments
                // can appear between the column list and WHERE; wrap in parentheses with a
                // trailing newline for "--" comments and top-level OR safety.
                let rest = z_sql.get(i + 5..).unwrap_or("");
                return Ok(Some(format!("WHERE ({rest}\n)")));
            }
            i += 1;
        }
        Ok(None)
    }

    /// `rbuObjIterPrepareAll` (`sqlite3rbu.c:2444-2650`).
    pub(crate) fn prepare_all(
        &mut self,
        db_main: &Connection,
        db_rbu: &Connection,
        is_vacuum: bool,
        z_state_db: &str,
        n_offset: i32,
    ) -> Result<()> {
        if self.p_select.is_some() {
            return Ok(());
        }
        self.cache_table_info(db_main, db_rbu, is_vacuum)?;

        let mut z_limit = if n_offset != 0 {
            format!(" LIMIT -1 OFFSET {n_offset}")
        } else {
            String::new()
        };

        let z_tbl_raw = self.z_tbl.clone().unwrap_or_default();
        let z_tbl_esc = escape_double_quoted(&z_tbl_raw);
        let z_data_raw = self.z_data_tbl.clone().unwrap_or_default();
        let z_data_esc = escape_single_quoted(&z_data_raw);

        if self.z_idx.is_some() {
            let z_part = self.get_index_where(db_main)?;
            let (z_collist, z_imp_cols, z_imp_pk, z_where, n_bind) =
                self.get_index_cols(db_main, is_vacuum)?;
            let z_bind = Self::get_bindlist(n_bind);

            db_main.test_control_imposter("main", 0, 1)?;
            db_main.test_control_imposter("main", 1, i64::from(self.i_tnum))?;
            let create_res = db_main.execute_params(
                &format!(
                    "CREATE TABLE \"rbu_imp_{z_tbl_esc}\"( {z_imp_cols}, PRIMARY KEY( {z_imp_pk} ) ) WITHOUT ROWID"
                ),
                &[],
            );
            let _ = db_main.test_control_imposter("main", 0, 0);
            create_res?;

            self.n_col = n_bind;
            self.p_insert = Some(db_main.prepare(&format!(
                "INSERT INTO \"rbu_imp_{z_tbl_esc}\" VALUES({z_bind})"
            ))?);
            if !is_vacuum {
                self.p_delete = Some(db_main.prepare(&format!(
                    "DELETE FROM \"rbu_imp_{z_tbl_esc}\" WHERE {z_where}"
                ))?);
            }

            let part_s = z_part.as_deref().unwrap_or("");
            let sql = if is_vacuum {
                let z_start = if n_offset != 0 {
                    let s = self.vacuum_index_start(db_main)?;
                    if s.is_some() {
                        z_limit.clear();
                    }
                    s
                } else {
                    None
                };
                let start_kw = match (&z_start, &z_part) {
                    (Some(_), Some(_)) => "AND",
                    (Some(_), None) => "WHERE",
                    (None, _) => "",
                };
                let start_s = z_start.as_deref().unwrap_or("");
                format!(
                    "SELECT {z_collist}, 0 AS rbu_control FROM '{z_data_esc}' {part_s} {start_kw} {start_s} ORDER BY {z_collist}{z_limit}"
                )
            } else if matches!(self.e_type, RbuPkType::External | RbuPkType::None) {
                format!(
                    "SELECT {z_collist}, rbu_control FROM {z_state_db}.'rbu_tmp_{z_data_esc}' {part_s} ORDER BY {z_collist}{z_limit}"
                )
            } else {
                let kw = if z_part.is_some() { "AND" } else { "WHERE" };
                format!(
                    "SELECT {z_collist}, rbu_control FROM {z_state_db}.'rbu_tmp_{z_data_esc}' {part_s} \
                     UNION ALL \
                     SELECT {z_collist}, rbu_control FROM '{z_data_esc}' \
                     {part_s} {kw} typeof(rbu_control)='integer' AND rbu_control!=1 \
                     ORDER BY {z_collist}{z_limit}"
                )
            };
            self.p_select = Some(db_rbu.prepare(&sql)?);
        } else {
            let b_rbu_rowid = self.e_type == RbuPkType::Vtab
                || self.e_type == RbuPkType::None
                || (self.e_type == RbuPkType::External && is_vacuum);
            let z_bindings = Self::get_bindlist(self.tbl_cols.len() + usize::from(b_rbu_rowid));
            let z_where = self.get_where(db_main)?;
            let z_oldlist = self.get_oldlist("old");
            let z_newlist = self.get_oldlist("new");
            let z_collist = self.get_collist();
            self.n_col = self.tbl_cols.len();

            self.create_imposter_table(db_main)?;
            self.create_imposter_table2(db_main)?;
            let z_write = if self.e_type == RbuPkType::Vtab {
                ""
            } else {
                "rbu_imp_"
            };

            self.p_insert = Some(db_main.prepare(&format!(
                "INSERT INTO \"{z_write}{z_tbl_esc}\"({z_collist}{}) VALUES({z_bindings})",
                if b_rbu_rowid { ", _rowid_" } else { "" }
            ))?);

            if !is_vacuum {
                self.p_delete = Some(db_main.prepare(&format!(
                    "DELETE FROM \"{z_write}{z_tbl_esc}\" WHERE {z_where}"
                ))?);
            }

            if !is_vacuum && self.indexed.is_some() {
                let z_rbu_rowid = if matches!(self.e_type, RbuPkType::External | RbuPkType::None) {
                    ", rbu_rowid"
                } else {
                    ""
                };
                let ext_extra = if self.e_type == RbuPkType::External {
                    ", 0 AS rbu_rowid"
                } else {
                    ""
                };
                db_rbu.execute_params(
                    &format!(
                        "CREATE TABLE IF NOT EXISTS {z_state_db}.'rbu_tmp_{z_data_esc}' AS \
                         SELECT *{ext_extra} FROM '{z_data_esc}' WHERE 0;"
                    ),
                    &[],
                )?;

                db_main.execute_batch(&format!(
                    "CREATE TEMP TRIGGER rbu_delete_tr BEFORE DELETE ON \"{z_write}{z_tbl_esc}\" \
                     BEGIN SELECT rbu_tmp_insert(3, {z_oldlist}); END; \
                     CREATE TEMP TRIGGER rbu_update1_tr BEFORE UPDATE ON \"{z_write}{z_tbl_esc}\" \
                     BEGIN SELECT rbu_tmp_insert(3, {z_oldlist}); END; \
                     CREATE TEMP TRIGGER rbu_update2_tr AFTER UPDATE ON \"{z_write}{z_tbl_esc}\" \
                     BEGIN SELECT rbu_tmp_insert(4, {z_newlist}); END;"
                ))?;

                if matches!(self.e_type, RbuPkType::External | RbuPkType::None) {
                    db_main.execute_params(
                        &format!(
                            "CREATE TEMP TRIGGER rbu_insert_tr AFTER INSERT ON \"{z_write}{z_tbl_esc}\" \
                             BEGIN SELECT rbu_tmp_insert(0, {z_newlist}); END;"
                        ),
                        &[],
                    )?;
                }

                self.prepare_tmp_insert(db_rbu, z_state_db, &z_collist, z_rbu_rowid)?;
            }

            let z_rbu_rowid = if b_rbu_rowid {
                if is_vacuum { ",_rowid_ " } else { ",rbu_rowid" }
            } else {
                ""
            };
            let mut z_start = String::new();
            let mut z_order = String::new();
            if is_vacuum {
                if n_offset != 0
                    && let Some(s) = self.vacuum_table_start(db_main, b_rbu_rowid, z_write)?
                {
                    z_start = s;
                    z_limit.clear();
                }
                z_order = if b_rbu_rowid {
                    "_rowid_".to_string()
                } else {
                    self.get_pk_list(db_main, "", ", ", "")?
                };
            }
            let order_kw = if z_order.is_empty() { "" } else { "ORDER BY" };
            let ctl_prefix = if is_vacuum { "0 AS " } else { "" };
            self.p_select = Some(db_rbu.prepare(&format!(
                "SELECT {z_collist},{ctl_prefix} rbu_control{z_rbu_rowid} FROM '{z_data_esc}'{z_start} {order_kw} {z_order} {z_limit}"
            ))?);
        }

        Ok(())
    }

    /// `rbuGetUpdateStmt` (`sqlite3rbu.c:2666-2725`).
    fn get_update_stmt(
        &mut self,
        db_main: &Connection,
        z_mask: &str,
    ) -> Result<Option<usize>> {
        if let Some(pos) = self.update_cache.iter().position(|(m, _)| m == z_mask) {
            if pos != 0 {
                let entry = self.update_cache.remove(pos);
                self.update_cache.insert(0, entry);
            }
            return Ok(Some(0));
        }

        let Some(z_set) = self.get_setlist(z_mask)? else {
            return Ok(None);
        };
        let z_where = self.get_where(db_main)?;
        let z_prefix = if self.e_type == RbuPkType::Vtab {
            ""
        } else {
            "rbu_imp_"
        };
        let z_tbl_esc = escape_double_quoted(self.z_tbl.as_deref().unwrap_or(""));
        let stmt = db_main.prepare(&format!(
            "UPDATE \"{z_prefix}{z_tbl_esc}\" SET {z_set} WHERE {z_where}"
        ))?;

        if self.update_cache.len() >= SQLITE_RBU_UPDATE_CACHESIZE {
            self.update_cache.pop();
        }
        self.update_cache.insert(0, (z_mask.to_string(), stmt));
        Ok(Some(0))
    }

    /// `rbuStepType` (`sqlite3rbu.c:3433-3474`).
    fn step_type(&self, row: &Row) -> Result<(RbuOpType, Option<String>)> {
        let i_col = self.n_col;
        match row.get(i_col) {
            Some(Value::Integer(0)) => Ok((RbuOpType::Insert, None)),
            Some(Value::Integer(1)) => Ok((RbuOpType::Delete, None)),
            Some(Value::Integer(2)) => Ok((RbuOpType::Replace, None)),
            Some(Value::Integer(3)) => Ok((RbuOpType::IdxDelete, None)),
            Some(Value::Integer(4)) => Ok((RbuOpType::IdxInsert, None)),
            Some(Value::Text(s)) => Ok((RbuOpType::Update, Some(s.clone()))),
            _ => Err(SqliteError::new(
                ErrorCode::Error,
                "invalid rbu_control value",
            )),
        }
    }

    /// `rbuStepOneOp` (`sqlite3rbu.c:3492-3561`).
    fn step_one_op(
        &mut self,
        row: &Row,
        e_type: RbuOpType,
        is_vacuum: bool,
        phase_one_step: &AtomicI64,
    ) -> Result<()> {
        if e_type == RbuOpType::Delete {
            phase_one_step.fetch_sub(self.n_index, Ordering::Relaxed);
        }

        let is_delete = matches!(e_type, RbuOpType::IdxDelete | RbuOpType::Delete);
        let n_col = self.n_col;
        let has_idx = self.z_idx.is_some();
        let pk_type = self.e_type;

        for i in 0..n_col {
            if e_type == RbuOpType::Insert
                && !has_idx
                && pk_type == RbuPkType::Ipk
                && self.tbl_pk.get(i).copied().unwrap_or(0) != 0
                && matches!(row.get(i), None | Some(Value::Null))
            {
                return Err(SqliteError::new(ErrorCode::Mismatch, "datatype mismatch"));
            }
            if e_type == RbuOpType::Delete && self.tbl_pk.get(i).copied().unwrap_or(0) == 0 {
                continue;
            }
            let val = row.get(i).cloned().unwrap_or(Value::Null);
            let writer = if is_delete {
                self.p_delete.as_mut()
            } else {
                self.p_insert.as_mut()
            }
            .ok_or_else(|| SqliteError::new(ErrorCode::Internal, "missing RBU writer stmt"))?;
            writer.bind(i + 1, val)?;
        }

        if !has_idx
            && (pk_type == RbuPkType::Vtab
                || pk_type == RbuPkType::None
                || (pk_type == RbuPkType::External && is_vacuum))
        {
            let val = row.get(n_col + 1).cloned().unwrap_or(Value::Null);
            let writer = if is_delete {
                self.p_delete.as_mut()
            } else {
                self.p_insert.as_mut()
            }
            .ok_or_else(|| SqliteError::new(ErrorCode::Internal, "missing RBU writer stmt"))?;
            writer.bind(n_col + 1, val)?;
        }

        let writer = if is_delete {
            self.p_delete.as_mut()
        } else {
            self.p_insert.as_mut()
        }
        .ok_or_else(|| SqliteError::new(ErrorCode::Internal, "missing RBU writer stmt"))?;
        let step_res = writer.step();
        let reset_res = writer.reset();
        step_res.and(reset_res)?;
        Ok(())
    }

    /// `rbuStep` (`sqlite3rbu.c:3575-3634`).
    pub(crate) fn step_row(
        &mut self,
        db_main: &Connection,
        row: &Row,
        is_vacuum: bool,
        phase_one_step: &AtomicI64,
    ) -> Result<()> {
        let (e_type, z_mask) = self.step_type(row)?;
        if self.z_idx.is_none() && matches!(e_type, RbuOpType::IdxDelete | RbuOpType::IdxInsert) {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "invalid rbu_control value",
            ));
        }

        if e_type == RbuOpType::Replace {
            if self.z_idx.is_none() {
                phase_one_step.fetch_add(self.n_index, Ordering::Relaxed);
                self.step_one_op(row, RbuOpType::Delete, is_vacuum, phase_one_step)?;
            }
            self.step_one_op(row, RbuOpType::Insert, is_vacuum, phase_one_step)?;
        } else if e_type != RbuOpType::Update {
            self.step_one_op(row, e_type, is_vacuum, phase_one_step)?;
        } else {
            let mask = z_mask.unwrap_or_default();
            phase_one_step.fetch_sub(self.n_index, Ordering::Relaxed);
            if let Some(cache_idx) = self.get_update_stmt(db_main, &mask)? {
                let mask_bytes = mask.as_bytes();
                let n_col = self.n_col;
                let pk_type = self.e_type;
                for i in 0..n_col {
                    let c = mask_bytes[self.src_order[i]];
                    if self.tbl_pk.get(i).copied().unwrap_or(0) != 0 || c != b'.' {
                        let val = row.get(i).cloned().unwrap_or(Value::Null);
                        self.update_cache[cache_idx].1.bind(i + 1, val)?;
                    }
                }
                if matches!(pk_type, RbuPkType::Vtab | RbuPkType::None) {
                    let val = row.get(n_col + 1).cloned().unwrap_or(Value::Null);
                    self.update_cache[cache_idx].1.bind(n_col + 1, val)?;
                }
                let stmt = &mut self.update_cache[cache_idx].1;
                let step_res = stmt.step();
                let reset_res = stmt.reset();
                step_res.and(reset_res)?;
            }
        }
        Ok(())
    }
}

/// Implementation of the `rbu_tmp_insert(...)` scalar function (`sqlite3rbu.c:2330-2353`).
pub(crate) fn exec_tmp_insert(
    shared: &Arc<Mutex<TmpInsertShared>>,
    args: &[RuntimeValue],
) -> Result<RuntimeValue> {
    let mut guard = shared
        .lock()
        .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned rbu_tmp_insert mutex"))?;
    let ctl = args
        .first()
        .map(|v| match &v.value {
            Value::Integer(i) => *i,
            Value::Real(f) => *f as i64,
            Value::Text(s) => s.trim().parse::<i64>().unwrap_or(0),
            _ => 0,
        })
        .unwrap_or(0);
    if ctl != 0 {
        guard
            .phase_one_step
            .fetch_add(guard.n_index, Ordering::Relaxed);
    }
    let Some(ref mut stmt) = guard.stmt else {
        return Err(SqliteError::new(
            ErrorCode::Internal,
            "missing rbu_tmp_insert statement",
        ));
    };
    for (i, arg) in args.iter().enumerate() {
        stmt.bind(i + 1, arg.value.clone())?;
    }
    let step_res = stmt.step();
    let reset_res = stmt.reset();
    step_res.and(reset_res)?;
    Ok(RuntimeValue::from(Value::Null))
}
