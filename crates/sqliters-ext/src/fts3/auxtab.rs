//! `fts4aux` (`ext/fts3/fts3_aux.c`): a read-only table over the terms of an fts3/4 table.
#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use sqliters_types::{
    Result, SqliteError, VTabHostContext, VTabIndexInfo, VTabIndexInfoCalls, VTabConstraintOp,
    VTabRiskFlags, Value, VirtualCursor, VirtualTable, VirtualTableModule, ErrorCode,
};

use super::segment::*;
use super::table::*;
use super::tokenizer::{TokenizerRegistry, dequote, init_tokenizer};
use super::util::get_varint;

const FTS4AUX_EQ_CONSTRAINT: i32 = 1;
const FTS4AUX_GE_CONSTRAINT: i32 = 2;
const FTS4AUX_LE_CONSTRAINT: i32 = 4;

/// FTS3_AUX_SCHEMA (fts3_aux.c:50)
const FTS3_AUX_SCHEMA: &str = "CREATE TABLE x(term, col, documents, occurrences, languageid HIDDEN, \
PRIMARY KEY(term, col, languageid)) WITHOUT ROWID";

fn err(msg: &str) -> SqliteError {
    SqliteError::new(ErrorCode::Error, msg)
}

/// The module `fts4aux` (`fts3auxModule`).
pub struct Fts4AuxModule {
    registry: Arc<TokenizerRegistry>,
}

impl Fts4AuxModule {
    pub fn new(registry: Arc<TokenizerRegistry>) -> Self {
        Self { registry }
    }

    /// `fts3auxConnectMethod` (fts3_aux.c:63): xCreate and xConnect are the same.
    fn init(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        let argc = args.len() + 3;
        let bad = || err("invalid arguments to fts4aux constructor");
        if argc != 4 && argc != 5 {
            return Err(bad());
        }
        let z_db0 = ctx.db_name().to_owned();
        let (z_db, z_fts3) = if argc == 5 {
            if z_db0.eq_ignore_ascii_case("temp") {
                (args[0].clone(), args[1].clone())
            } else {
                return Err(bad());
            }
        } else {
            (z_db0, args[0].clone())
        };
        ctx.declare_vtab(FTS3_AUX_SCHEMA)?;
        let name = String::from_utf8_lossy(&dequote(z_fts3.as_bytes())).into_owned();
        let t = Fts3Table {
            db: z_db,
            name,
            az_column: Vec::new(),
            ab_notindexed: Vec::new(),
            tokenizer: init_tokenizer(&self.registry, "simple")?,
            content_tbl: None,
            languageid: None,
            n_autoincrmerge: 0,
            n_leaf_add: 0,
            b_lock: 0,
            n_write: 0,
            z_read_exprlist: String::new(),
            z_write_exprlist: String::new(),
            n_node_size: 0,
            b_fts4: false,
            b_has_stat: 0,
            b_has_docsize: false,
            b_desc_idx: false,
            b_ignore_savepoint: false,
            n_pgsz: 0,
            i_savepoint: 0,
            indexes: vec![Fts3Index::default()],
            n_max_pending_data: 0,
            n_pending_data: 0,
            i_prev_docid: 0,
            i_prev_langid: 0,
            b_prev_delete: false,
            b_no_incr_doclist: false,
            n_merge_count: 0,
            seg_hint: sqliters_types::ShadowHint::NONE,
        };
        Ok(Box::new(AuxVtab { st: Arc::new(Mutex::new(t)), registry: Arc::clone(&self.registry) }))
    }
}

impl VirtualTableModule for Fts4AuxModule {
    fn name(&self) -> &str {
        "fts4aux"
    }
    fn risk_flags(&self) -> VTabRiskFlags {
        VTabRiskFlags::Innocuous
    }
    /// fts3aux_module has xUpdate = 0
    fn is_read_only(&self) -> bool {
        true
    }
    fn create(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        self.init(ctx, args)
    }
    fn connect(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        self.init(ctx, args)
    }
}

struct AuxVtab {
    st: Arc<Mutex<Fts3Table>>,
    registry: Arc<TokenizerRegistry>,
}

impl AuxVtab {
    /// `fts3auxBestIndexMethod` (fts3_aux.c:166)
    fn best_index_with(&self, info: &mut VTabIndexInfo, is_binary: &mut dyn FnMut(usize) -> bool) {
        let (mut i_eq, mut i_ge, mut i_le, mut i_langid) = (None, None, None, None);
        let mut i_next = 1usize;
        // "This vtab delivers always results in "ORDER BY term ASC" order."
        if info.order_by.len() == 1 && info.order_by[0].i_column == 0 && !info.order_by[0].desc {
            info.order_by_consumed = true;
        }
        for i in 0..info.constraints.len() {
            if info.constraints[i].usable && is_binary(i) {
                let op = info.constraints[i].op;
                let i_col = info.constraints[i].i_column;
                if i_col == 0 {
                    match op {
                        VTabConstraintOp::Eq => i_eq = Some(i),
                        VTabConstraintOp::Lt | VTabConstraintOp::Le => i_le = Some(i),
                        VTabConstraintOp::Gt | VTabConstraintOp::Ge => i_ge = Some(i),
                        _ => {}
                    }
                }
                if i_col == 4 && op == VTabConstraintOp::Eq {
                    i_langid = Some(i);
                }
            }
        }
        if let Some(i) = i_eq {
            info.idx_num = FTS4AUX_EQ_CONSTRAINT;
            info.constraint_usage[i].argv_index = i_next;
            i_next += 1;
            info.estimated_cost = 5.0;
        } else {
            info.idx_num = 0;
            info.estimated_cost = 20000.0;
            if let Some(i) = i_ge {
                info.idx_num += FTS4AUX_GE_CONSTRAINT;
                info.constraint_usage[i].argv_index = i_next;
                i_next += 1;
                info.estimated_cost /= 2.0;
            }
            if let Some(i) = i_le {
                info.idx_num += FTS4AUX_LE_CONSTRAINT;
                info.constraint_usage[i].argv_index = i_next;
                i_next += 1;
                info.estimated_cost /= 2.0;
            }
        }
        if let Some(i) = i_langid {
            info.constraint_usage[i].argv_index = i_next;
            info.estimated_cost -= 1.0;
        }
    }
}

impl VirtualTable for AuxVtab {
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        self.best_index_with(info, &mut |_| true);
        Ok(())
    }

    fn best_index_calls(&self, info: &mut VTabIndexInfo, calls: &mut dyn VTabIndexInfoCalls) -> Result<()> {
        self.best_index_with(info, &mut |i| calls.collation(i).eq_ignore_ascii_case("binary"));
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(AuxCsr {
            st: Arc::clone(&self.st),
            registry: Arc::clone(&self.registry),
            rows: VecDeque::new(),
            cur: None,
            pending_err: None,
            i_rowid: 0,
            i_langid: 0,
        }))
    }

    fn disconnect(&mut self) -> Result<()> {
        Ok(())
    }

    fn destroy(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        Ok(())
    }
}

struct AuxRow {
    term: Vec<u8>,
    i_col: usize,
    n_doc: i64,
    n_occ: i64,
}

/// `Fts3auxCursor`: the rows are produced by `fts3auxNextMethod` as the cursor is filtered,
/// the error of a step (if any) is returned when the rows before it are used up.
struct AuxCsr {
    st: Arc<Mutex<Fts3Table>>,
    registry: Arc<TokenizerRegistry>,
    rows: VecDeque<AuxRow>,
    cur: Option<AuxRow>,
    pending_err: Option<SqliteError>,
    i_rowid: i64,
    i_langid: i32,
}

fn lock(st: &Mutex<Fts3Table>) -> MutexGuard<'_, Fts3Table> {
    st.lock().unwrap_or_else(|e| e.into_inner())
}

impl AuxCsr {
    /// One `sqlite3Fts3SegReaderStep` and the statistics of its doclist
    /// (fts3auxNextMethod, fts3_aux.c:297). `Ok(None)` is the end.
    fn step(
        tab: &mut Fts3Table,
        ctx: &mut dyn VTabHostContext,
        csr: &mut MultiSegReader,
        z_stop: &Option<Vec<u8>>,
        out: &mut VecDeque<AuxRow>,
    ) -> Result<bool> {
        if !seg_reader_step(tab, ctx, csr)? {
            return Ok(false);
        }
        if let Some(stop) = z_stop {
            let n = stop.len().min(csr.z_term.len());
            let mc = stop[..n].cmp(&csr.z_term[..n]);
            if mc == std::cmp::Ordering::Less || (mc == std::cmp::Ordering::Equal && csr.z_term.len() > stop.len()) {
                return Ok(false);
            }
        }
        let a = &csr.a_doclist;
        let mut stat: Vec<(i64, i64)> = vec![(0, 0); 2];
        let mut e_state = 0;
        let mut i_col = 0usize;
        let mut rc_corrupt = false;
        let mut i = 0;
        while i < a.len() {
            let (v, n) = get_varint(a, i);
            i += n;
            match e_state {
                0 => {
                    stat[0].0 += 1;
                    e_state = 1;
                    i_col = 0;
                }
                1 | 2 => {
                    if e_state == 1 {
                        if v > 1 {
                            stat[1].0 += 1;
                        }
                        e_state = 2;
                    }
                    if v == 0 {
                        e_state = 0;
                    } else if v == 1 {
                        e_state = 3;
                    } else {
                        stat[i_col + 1].1 += 1;
                        stat[0].1 += 1;
                    }
                }
                _ => {
                    i_col = v as i32 as usize;
                    if !(1..=32767).contains(&(v as i32)) || v > 32767 || v < 1 {
                        rc_corrupt = true;
                        i_col = 0;
                        continue;
                    }
                    if stat.len() < i_col + 2 {
                        stat.resize(i_col + 2, (0, 0));
                    }
                    stat[i_col + 1].0 += 1;
                    e_state = 2;
                }
            }
        }
        if rc_corrupt {
            return Err(corrupt());
        }
        // the "*" row, then one row per column with documents
        for (k, s) in stat.iter().enumerate() {
            if k == 0 || s.0 > 0 {
                out.push_back(AuxRow { term: csr.z_term.clone(), i_col: k, n_doc: s.0, n_occ: s.1 });
            }
        }
        Ok(true)
    }
}

impl VirtualCursor for AuxCsr {
    /// `fts3auxFilterMethod` (fts3_aux.c:392)
    fn filter(&mut self, ctx: &mut dyn VTabHostContext, idx_num: i32, _idx_str: Option<&str>, args: &[Value]) -> Result<()> {
        self.rows.clear();
        self.cur = None;
        self.pending_err = None;
        self.i_rowid = 0;
        let (mut i_eq, mut i_ge, mut i_le, mut i_langid) = (None, None, None, None);
        let mut i_next = 0usize;
        let mut is_scan = false;
        if idx_num == FTS4AUX_EQ_CONSTRAINT {
            i_eq = Some(i_next);
            i_next += 1;
        } else {
            is_scan = true;
            if idx_num & FTS4AUX_GE_CONSTRAINT != 0 {
                i_ge = Some(i_next);
                i_next += 1;
            }
            if idx_num & FTS4AUX_LE_CONSTRAINT != 0 {
                i_le = Some(i_next);
                i_next += 1;
            }
        }
        if i_next < args.len() {
            i_langid = Some(i_next);
        }
        let mut flags = FTS3_SEGMENT_REQUIRE_POS | FTS3_SEGMENT_IGNORE_EMPTY;
        if is_scan {
            flags |= FTS3_SEGMENT_SCAN;
        }
        let mut z_term: Option<Vec<u8>> = None;
        if (i_eq.is_some() || i_ge.is_some()) && matches!(args[0], Value::Text(_)) {
            if let Value::Text(s) = &args[0] {
                z_term = Some(s.as_bytes().to_vec());
            }
        }
        let mut z_stop: Option<Vec<u8>> = None;
        if let Some(i) = i_le {
            if let Value::Text(s) = &args[i] {
                z_stop = Some(s.as_bytes().to_vec());
            }
        }
        let mut lang = 0;
        if let Some(i) = i_langid {
            lang = value_int64(&args[i]) as i32;
            if lang < 0 {
                lang = 0;
            }
        }
        self.i_langid = lang;
        let mut tab = lock(&self.st);
        // (the aux table may be in another schema than the FTS table it reads, as the
        // TEMP table of `CREATE VIRTUAL TABLE temp.x USING fts4aux(main, t1)` is: the
        // shadow tables are read through a context of the FTS table)
        let target_db = tab.db.clone();
        let target_tbl = tab.name.clone();
        let registry = &self.registry;
        let rows = &mut self.rows;
        let pending_err = &mut self.pending_err;
        let mut work = |ctx: &mut dyn VTabHostContext| -> Result<()> {
            // fts3auxConfigureTable (fts3_aux.c:359)
            let _ = ctx.query_sql(&format!("PRAGMA {}.table_info({})", sq(&tab.db), sq(&tab.name)), &[]);
            tab.b_desc_idx = registry.tab_desc_idx(&tab.db, &tab.name).unwrap_or(false);
            let mut csr = MultiSegReader::default();
            seg_reader_cursor(&mut tab, ctx, lang, 0, FTS3_SEGCURSOR_ALL, z_term.as_deref(), false, is_scan, &mut csr)?;
            seg_reader_start_filter(
                &mut tab,
                ctx,
                &mut csr,
                SegFilter { z_term: z_term.clone(), flags, i_col: 0 },
            )?;
            // Every step of the scan up front; an error ends the rows (C returns it from the
            // xNext that makes it).
            loop {
                match Self::step(&mut tab, ctx, &mut csr, &z_stop, rows) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(e) => {
                        *pending_err = Some(e);
                        break;
                    }
                }
            }
            Ok(())
        };
        if target_db.eq_ignore_ascii_case(ctx.db_name()) {
            work(ctx)?;
        } else {
            ctx.with_table(&target_db, &target_tbl, &mut |c| work(c))?;
        }
        drop(tab);
        self.advance()
    }

    fn next(&mut self) -> Result<()> {
        self.advance()
    }

    fn eof(&self) -> bool {
        self.cur.is_none()
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.i_rowid)
    }

    fn column(&self, col_idx: usize) -> Result<Value> {
        let r = self.cur.as_ref().ok_or_else(|| err("SQL logic error"))?;
        Ok(match col_idx {
            0 => Value::Text(String::from_utf8_lossy(&r.term).into_owned()),
            1 => {
                if r.i_col != 0 {
                    Value::Integer(r.i_col as i64 - 1)
                } else {
                    Value::Text("*".to_owned())
                }
            }
            2 => Value::Integer(r.n_doc),
            3 => Value::Integer(r.n_occ),
            _ => Value::Integer(self.i_langid as i64),
        })
    }
}

impl AuxCsr {
    fn advance(&mut self) -> Result<()> {
        self.i_rowid += 1;
        match self.rows.pop_front() {
            Some(r) => {
                self.cur = Some(r);
                Ok(())
            }
            None => {
                self.cur = None;
                match self.pending_err.take() {
                    Some(e) => Err(e),
                    None => Ok(()),
                }
            }
        }
    }
}
