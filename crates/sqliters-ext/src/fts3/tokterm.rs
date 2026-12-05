//! The test/debug tables `fts3tokenize` (`ext/fts3/fts3_tokenize_vtab.c`) and `fts4term`
//! (`ext/fts3/fts3_term.c`, SQLITE_TEST only).
#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use sqliters_types::{
    ErrorCode, Result, SqliteError, VTabConstraintOp, VTabHostContext, VTabIndexInfo, Value, VirtualCursor,
    VirtualTable, VirtualTableModule,
};

use super::segment::*;
use super::table::*;
use super::tokenizer::{Token, Tokenizer, TokenizerRegistry, dequote, init_tokenizer};
use super::util::get_varint;

fn err(msg: &str) -> SqliteError {
    SqliteError::new(ErrorCode::Error, msg)
}

/// A failure without a message: the host adds "vtable constructor failed: <name>".
fn bare(code: ErrorCode) -> SqliteError {
    SqliteError::new(code, "")
}

// ---------------------------------------------------------------------------------------
// fts3tokenize
// ---------------------------------------------------------------------------------------

/// FTS3_TOK_SCHEMA (fts3_tokenize_vtab.c:~145)
const FTS3_TOK_SCHEMA: &str = "CREATE TABLE x(input, token, start, end, position)";

/// `fts3tok_module`: the argument of its constructors is the hash of tokenizers.
pub struct Fts3TokModule {
    registry: Arc<TokenizerRegistry>,
}

impl Fts3TokModule {
    pub fn new(registry: Arc<TokenizerRegistry>) -> Self {
        Self { registry }
    }

    /// `fts3tokConnectMethod` (fts3_tokenize_vtab.c:158): xCreate and xConnect are the same.
    fn init(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        ctx.declare_vtab(FTS3_TOK_SCHEMA)?;
        // fts3tokDequoteArray: dequotes every argument
        let dq: Vec<String> =
            args.iter().map(|a| String::from_utf8_lossy(&dequote(a.as_bytes())).into_owned()).collect();
        let module = if dq.is_empty() { "simple".to_owned() } else { dq[0].clone() };
        // fts3tokQueryTokenizer
        let Some(m) = self.registry.find(&module) else {
            return Err(err(&format!("unknown tokenizer: {module}")));
        };
        let tok = m.create(if dq.len() > 1 { &dq[1..] } else { &[] }).map_err(|e| bare(e.code))?;
        Ok(Box::new(TokVtab { tok }))
    }
}

impl VirtualTableModule for Fts3TokModule {
    fn name(&self) -> &str {
        "fts3tokenize"
    }
    /// xCreate == xConnect
    fn is_eponymous(&self) -> bool {
        true
    }
    fn create(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        self.init(ctx, args)
    }
    fn connect(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        self.init(ctx, args)
    }
    /// xUpdate = 0
    fn is_read_only(&self) -> bool {
        true
    }
}

struct TokVtab {
    tok: Arc<dyn Tokenizer>,
}

impl VirtualTable for TokVtab {
    /// `fts3tokBestIndexMethod` (fts3_tokenize_vtab.c:~270)
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        for i in 0..info.constraints.len() {
            let c = &info.constraints[i];
            if c.usable && c.i_column == 0 && c.op == VTabConstraintOp::Eq {
                info.idx_num = 1;
                info.constraint_usage[i].argv_index = 1;
                info.constraint_usage[i].omit = true;
                info.estimated_cost = 1.0;
                return Ok(());
            }
        }
        info.idx_num = 0;
        Ok(())
    }
    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(TokCsr {
            tok: Arc::clone(&self.tok),
            input: None,
            toks: VecDeque::new(),
            cur: None,
            pending_err: None,
            i_rowid: 0,
        }))
    }
    fn disconnect(&mut self) -> Result<()> {
        Ok(())
    }
    fn destroy(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        Ok(())
    }
}

struct TokCsr {
    tok: Arc<dyn Tokenizer>,
    input: Option<Vec<u8>>,
    toks: VecDeque<Token>,
    cur: Option<Token>,
    pending_err: Option<SqliteError>,
    i_rowid: i64,
}

impl TokCsr {
    /// `fts3tokResetCursor`
    fn reset(&mut self) {
        self.input = None;
        self.toks.clear();
        self.cur = None;
        self.pending_err = None;
        self.i_rowid = 0;
    }
    /// `fts3tokNextMethod` (fts3_tokenize_vtab.c:~340)
    fn advance(&mut self) -> Result<()> {
        self.i_rowid += 1;
        match self.toks.pop_front() {
            Some(t) => {
                self.cur = Some(t);
                Ok(())
            }
            None => {
                let e = self.pending_err.take();
                // the cursor is reset (SQLITE_DONE becomes SQLITE_OK)
                let rowid = self.i_rowid;
                self.reset();
                self.i_rowid = rowid;
                match e {
                    Some(e) => Err(e),
                    None => Ok(()),
                }
            }
        }
    }
}

impl VirtualCursor for TokCsr {
    /// `fts3tokFilterMethod` (fts3_tokenize_vtab.c:~370)
    fn filter(&mut self, _ctx: &mut dyn VTabHostContext, idx_num: i32, _idx_str: Option<&str>, args: &[Value]) -> Result<()> {
        self.reset();
        if idx_num != 1 {
            return Err(err("SQL logic error"));
        }
        let input = value_text_bytes(&args[0]).unwrap_or_default();
        let mut cur = self.tok.open(&input).map_err(|e| bare(e.code))?;
        loop {
            match cur.next() {
                Ok(Some(t)) => self.toks.push_back(t),
                Ok(None) => break,
                Err(e) => {
                    self.pending_err = Some(bare(e.code));
                    break;
                }
            }
        }
        drop(cur);
        self.input = Some(input);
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
        let t = self.cur.as_ref().ok_or_else(|| err("SQL logic error"))?;
        Ok(match col_idx {
            0 => Value::Text(String::from_utf8_lossy(self.input.as_deref().unwrap_or(&[])).into_owned()),
            1 => Value::Text(String::from_utf8_lossy(&t.text).into_owned()),
            2 => Value::Integer(t.start as i64),
            3 => Value::Integer(t.end as i64),
            _ => Value::Integer(t.position as i64),
        })
    }
}

// ---------------------------------------------------------------------------------------
// fts4term
// ---------------------------------------------------------------------------------------

/// FTS3_TERMS_SCHEMA (fts3_term.c:~56)
const FTS3_TERMS_SCHEMA: &str = "CREATE TABLE x(term, docid, col, pos)";

/// The module `fts4term`.
pub struct Fts4TermModule {
    registry: Arc<TokenizerRegistry>,
}

impl Fts4TermModule {
    pub fn new(registry: Arc<TokenizerRegistry>) -> Self {
        Self { registry }
    }

    /// `fts3termConnectMethod` (fts3_term.c:62)
    fn init(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        let mut argc = args.len() + 3;
        let mut i_index = 0usize;
        if argc == 5 {
            i_index = super::atoi(&args[1]).max(0) as usize;
            argc -= 1;
        }
        if argc != 4 {
            return Err(err("wrong number of arguments to fts4term constructor"));
        }
        ctx.declare_vtab(FTS3_TERMS_SCHEMA)?;
        let name = String::from_utf8_lossy(&dequote(args[0].as_bytes())).into_owned();
        let t = Fts3Table {
            db: ctx.db_name().to_owned(),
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
            indexes: (0..=i_index).map(|_| Fts3Index::default()).collect(),
            n_max_pending_data: 0,
            n_pending_data: 0,
            i_prev_docid: 0,
            i_prev_langid: 0,
            b_prev_delete: false,
            b_no_incr_doclist: false,
            n_merge_count: 0,
            seg_hint: sqliters_types::ShadowHint::NONE,
        };
        Ok(Box::new(TermVtab { st: Arc::new(Mutex::new(t)), i_index }))
    }
}

impl VirtualTableModule for Fts4TermModule {
    fn name(&self) -> &str {
        "fts4term"
    }
    /// xCreate == xConnect
    fn is_eponymous(&self) -> bool {
        true
    }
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

struct TermVtab {
    st: Arc<Mutex<Fts3Table>>,
    i_index: usize,
}

fn lock(st: &Mutex<Fts3Table>) -> MutexGuard<'_, Fts3Table> {
    st.lock().unwrap_or_else(|e| e.into_inner())
}

impl VirtualTable for TermVtab {
    /// `fts3termBestIndexMethod` (fts3_term.c:~170): "ORDER BY term, docid, col, pos"
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        if !info.order_by.is_empty() {
            let n = info.order_by.len();
            let mut i = 0;
            while i < n {
                if info.order_by[i].i_column != i as i32 || info.order_by[i].desc {
                    break;
                }
                i += 1;
            }
            if i == n {
                info.order_by_consumed = true;
            }
        }
        Ok(())
    }
    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(TermCsr {
            st: Arc::clone(&self.st),
            i_index: self.i_index,
            rows: VecDeque::new(),
            cur: None,
            i_rowid: 0,
        }))
    }
    fn disconnect(&mut self) -> Result<()> {
        Ok(())
    }
    fn destroy(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        Ok(())
    }
}

struct TermRow {
    term: Vec<u8>,
    docid: i64,
    col: i64,
    pos: i64,
}

struct TermCsr {
    st: Arc<Mutex<Fts3Table>>,
    i_index: usize,
    rows: VecDeque<TermRow>,
    cur: Option<TermRow>,
    i_rowid: i64,
}

impl VirtualCursor for TermCsr {
    /// `fts3termFilterMethod` (fts3_term.c:~270) with the steps of `fts3termNextMethod`
    /// (fts3_term.c:~215) run up front.
    fn filter(&mut self, ctx: &mut dyn VTabHostContext, _idx_num: i32, _idx_str: Option<&str>, _args: &[Value]) -> Result<()> {
        self.rows.clear();
        self.cur = None;
        self.i_rowid = 0;
        let mut tab = lock(&self.st);
        let mut csr = MultiSegReader::default();
        let filter = SegFilter {
            z_term: None,
            flags: FTS3_SEGMENT_REQUIRE_POS | FTS3_SEGMENT_IGNORE_EMPTY | FTS3_SEGMENT_SCAN,
            i_col: 0,
        };
        seg_reader_cursor(&mut tab, ctx, 0, self.i_index, FTS3_SEGCURSOR_ALL, None, false, true, &mut csr)?;
        seg_reader_start_filter(&mut tab, ctx, &mut csr, filter)?;
        while seg_reader_step(&mut tab, ctx, &mut csr)? {
            let a = csr.a_doclist.clone();
            let end = a.len();
            if end == 0 {
                continue;
            }
            let mut p = 0usize;
            let (d, n) = get_varint(&a, p);
            let mut docid = d;
            p += n;
            let (mut i_col, mut i_pos) = (0i64, 0i64);
            // fts3termNextMethod: one row per step, while pNext < aDoclist+nDoclist-1
            loop {
                let (mut v, n) = get_varint(&a, p);
                p += n;
                if v == 0 {
                    let (dv, n) = get_varint(&a, p);
                    p += n;
                    docid = docid.wrapping_add(dv);
                    let (v2, n) = get_varint(&a, p);
                    p += n;
                    v = v2;
                    i_col = 0;
                    i_pos = 0;
                }
                if v == 1 {
                    let (cv, n) = get_varint(&a, p);
                    p += n;
                    i_col += cv as i32 as i64;
                    i_pos = 0;
                    let (v2, n) = get_varint(&a, p);
                    p += n;
                    v = v2;
                }
                i_pos += (v - 2) as i32 as i64;
                self.rows.push_back(TermRow { term: csr.z_term.clone(), docid, col: i_col, pos: i_pos });
                if p + 1 >= end {
                    break;
                }
            }
        }
        drop(tab);
        self.advance();
        Ok(())
    }
    fn next(&mut self) -> Result<()> {
        self.advance();
        Ok(())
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
            1 => Value::Integer(r.docid),
            2 => Value::Integer(r.col),
            _ => Value::Integer(r.pos),
        })
    }
}

impl TermCsr {
    fn advance(&mut self) {
        self.i_rowid += 1;
        self.cur = self.rows.pop_front();
    }
}
