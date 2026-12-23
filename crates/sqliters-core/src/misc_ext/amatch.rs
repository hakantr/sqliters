//! Port of `ext/misc/amatch.c`: the `approximate_match` virtual table, which finds the words
//! of a vocabulary table closest to a given word under configurable edit costs.
//! testfixture loads it with `load_static_extension db amatch`.
//!
//! Names follow amatch.c; the C function each item ports is named in its comment. The two
//! AVL trees of a cursor (words by cost+sequence and by text) are ordered maps here: the
//! code only inserts, removes, searches and takes the first element, which is all an AVL
//! tree adds to `strcmp` order.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::Connection;
use sqliters_types::{
    ErrorCode, Result, SqliteError, VTabConfigOption, VTabConstraintOp, VTabHostContext, VTabIndexInfo,
    VTabUpdateOperation, Value, VirtualCursor, VirtualTable, VirtualTableModule,
};

/// `AMATCH_MX_LENGTH`, `AMATCH_MX_LANGID`, `AMATCH_MX_COST`, `AMATCH_MX_WORD`
const AMATCH_MX_LENGTH: usize = 50;
const AMATCH_MX_LANGID: i64 = 2_147_483_647;
const AMATCH_MX_COST: i32 = 1000;
const AMATCH_MX_WORD: usize = 1000;

const AMATCH_COL_WORD: usize = 0;
const AMATCH_COL_DISTANCE: usize = 1;
const AMATCH_COL_LANGUAGE: usize = 2;
const AMATCH_COL_COMMAND: usize = 3;
const AMATCH_COL_NWORD: usize = 4;

/// The `approximate_match` module.
#[derive(Debug, Clone, Copy, Default)]
pub struct AmatchModule;

/// `sqlite3_amatch_init()`
pub fn register_amatch(db: &Connection) -> Result<()> {
    db.register_module(Arc::new(AmatchModule))
}

/// `amatch_rule`
#[derive(Debug, Clone)]
struct AmatchRule {
    z_from: Vec<u8>,
    r_cost: i32,
    i_lang: i32,
    z_to: Vec<u8>,
}

/// The cost-table state of a table (`amatch_vtab`).
#[derive(Debug)]
struct VtabState {
    z_class_name: String,
    z_db: String,
    z_self: String,
    z_vocab_tab: Option<String>,
    z_vocab_word: Option<String>,
    z_vocab_lang: Option<String>,
    rules: Vec<AmatchRule>,
    r_ins: i32,
    r_del: i32,
    r_sub: i32,
    /// The schema the vocabulary table is in (`amatchVocabSchema()`), once looked up
    /// (`pVCheck` of C is prepared then).
    schema: Mutex<Option<String>>,
}

/// `amatchTruncateInt(i)`
fn truncate_int(i: i64) -> i32 {
    if (-2_147_483_647..=2_147_483_646).contains(&i) {
        i as i32
    } else if i < 0 {
        -1 - 2_147_483_647
    } else {
        2_147_483_647
    }
}

fn bytes_of(v: &Value) -> Vec<u8> {
    match v {
        Value::Null => Vec::new(),
        Value::Blob(b) | Value::RawText(b) => b.clone(),
        o => o.to_text_lossy().into_bytes(),
    }
}

fn raw_text_val(b: Vec<u8>) -> Value {
    match String::from_utf8(b) {
        Ok(s) => Value::Text(s),
        Err(e) => Value::RawText(e.into_bytes()),
    }
}

/// `%Q`
fn fmt_big_q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// `%w`
fn fmt_w(s: &str) -> String {
    s.replace('"', "\"\"")
}

/// `amatchDequote(zIn)`
fn amatch_dequote(z_in: &str) -> String {
    let b = z_in.as_bytes();
    let q0 = b.first().copied().unwrap_or(0);
    if !matches!(q0, b'[' | b'\'' | b'"' | b'`') {
        return z_in.to_owned();
    }
    let q = if q0 == b'[' { b']' } else { q0 };
    let mut out = Vec::new();
    let mut i_in = 1;
    while i_in < b.len() {
        if b[i_in] == q {
            i_in += 1;
        }
        out.push(b.get(i_in).copied().unwrap_or(0));
        i_in += 1;
    }
    let end = out.iter().position(|&c| c == 0).unwrap_or(out.len());
    String::from_utf8_lossy(&out[..end]).into_owned()
}

/// `amatchValueOfKey(zKey, zStr)`: the value of `KEY = value`, if `z_str` has that form.
fn amatch_value_of_key<'a>(z_key: &str, z_str: &'a str) -> Option<&'a str> {
    let b = z_str.as_bytes();
    if b.len() < z_key.len() + 1 || !z_str.starts_with(z_key) {
        return None;
    }
    let is_space = |c: u8| matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r');
    let mut i = z_key.len();
    while i < b.len() && is_space(b[i]) {
        i += 1;
    }
    if b.get(i) != Some(&b'=') {
        return None;
    }
    i += 1;
    while i < b.len() && is_space(b[i]) {
        i += 1;
    }
    Some(&z_str[i..])
}

impl VtabState {
    /// `amatchLoadOneRule(p, pStmt, ppRule, pzErr)`
    fn load_one_rule(&mut self, row: &[Value]) -> Result<Option<AmatchRule>> {
        let i_lang = row.first().map_or(0, Value::to_integer_lossy);
        let z_from = row.get(1).map(bytes_of).unwrap_or_default();
        let z_to = row.get(2).map(bytes_of).unwrap_or_default();
        let r_cost = truncate_int(row.get(3).map_or(0, Value::to_integer_lossy));
        let err = |m: String| SqliteError::new(ErrorCode::Error, m);
        if r_cost <= 0 || r_cost > AMATCH_MX_COST {
            return Err(err(format!("{}: cost must be between 1 and {AMATCH_MX_COST}", self.z_class_name)));
        }
        if z_from == z_to {
            if z_from == b"?" && (self.r_sub == 0 || self.r_sub > r_cost) {
                self.r_sub = r_cost;
            }
            return Ok(None);
        }
        if z_from.len() > AMATCH_MX_LENGTH || z_to.len() > AMATCH_MX_LENGTH {
            return Err(err(format!("{}: maximum string length is {AMATCH_MX_LENGTH}", self.z_class_name)));
        }
        if !(0..=AMATCH_MX_LANGID).contains(&i_lang) {
            return Err(err(format!("{}: iLang must be between 0 and {AMATCH_MX_LANGID}", self.z_class_name)));
        }
        if z_from.is_empty() && z_to == b"?" {
            if self.r_ins == 0 || self.r_ins > r_cost {
                self.r_ins = r_cost;
            }
            return Ok(None);
        }
        if z_from == b"?" && z_to.is_empty() {
            if self.r_del == 0 || self.r_del > r_cost {
                self.r_del = r_cost;
            }
            return Ok(None);
        }
        Ok(Some(AmatchRule { z_from, r_cost, i_lang: i_lang as i32, z_to }))
    }

    /// `amatchLoadRules(db, p, pzErr)`
    fn load_rules(&mut self, ctx: &mut dyn VTabHostContext, z_cost_tab: &str) -> Result<()> {
        let sql = format!("SELECT * FROM {}.{}", fmt_big_q(&self.z_db), fmt_big_q(z_cost_tab));
        let rows = ctx
            .query_sql(&sql, &[])
            .map_err(|e| SqliteError::with_extended(e.extended_code, format!("{}: {}", self.z_class_name, e.message)))?;
        // sqlite3_column_count(): the rows carry it; an empty table's is asked from the schema
        let ncol = match rows.first() {
            Some(r) => r.len() as i64,
            None => {
                let info = ctx.query_sql(
                    "SELECT count(*) FROM pragma_table_info(?1, ?2)",
                    &[Value::Text(z_cost_tab.to_owned()), Value::Text(self.z_db.clone())],
                )?;
                info.first().and_then(|r| r.first()).map_or(0, Value::to_integer_lossy)
            }
        };
        if ncol != 4 {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("{}: {z_cost_tab} has {ncol} columns, expected 4", self.z_class_name),
            ));
        }
        let mut loaded: Vec<AmatchRule> = Vec::new();
        let mut result = Ok(());
        for row in &rows {
            match self.load_one_rule(row) {
                Ok(Some(r)) => loaded.push(r),
                Ok(None) => {}
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        // The rules are kept in a list with the last one first; on success the list is sorted
        // by cost, an equal cost keeping the list order (amatchMergeRules()).
        loaded.reverse();
        if result.is_ok() {
            loaded.sort_by_key(|r| r.r_cost);
        }
        self.rules = loaded;
        result
    }
}

impl AmatchModule {
    /// `amatchConnect()`
    fn connect_impl(ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        let mut st = VtabState {
            z_class_name: "approximate_match".to_owned(),
            z_db: ctx.db_name().to_owned(),
            z_self: ctx.table_name().to_owned(),
            z_vocab_tab: None,
            z_vocab_word: None,
            z_vocab_lang: None,
            rules: Vec::new(),
            r_ins: 0,
            r_del: 0,
            r_sub: 0,
            schema: Mutex::new(None),
        };
        let mut z_cost_tab: Option<String> = None;
        for a in args {
            if let Some(v) = amatch_value_of_key("vocabulary_table", a) {
                st.z_vocab_tab = Some(amatch_dequote(v));
            } else if let Some(v) = amatch_value_of_key("vocabulary_word", a) {
                st.z_vocab_word = Some(amatch_dequote(v));
            } else if let Some(v) = amatch_value_of_key("vocabulary_language", a) {
                st.z_vocab_lang = Some(amatch_dequote(v));
            } else if let Some(v) = amatch_value_of_key("edit_distances", a) {
                z_cost_tab = Some(amatch_dequote(v));
            } else {
                return Err(SqliteError::new(ErrorCode::Error, format!("unrecognized argument: [{a}]\n")));
            }
        }
        let Some(z_cost_tab) = z_cost_tab else {
            return Err(SqliteError::new(ErrorCode::Error, "no edit_distances table specified"));
        };
        st.load_rules(ctx, &z_cost_tab)?;
        let _ = ctx.set_vtab_config(VTabConfigOption::Innocuous);
        ctx.declare_vtab("CREATE TABLE x(word,distance,language,command HIDDEN,nword HIDDEN)")?;
        Ok(Box::new(AmatchTable { st: Arc::new(st) }))
    }
}

impl VirtualTableModule for AmatchModule {
    fn name(&self) -> &str {
        "approximate_match"
    }

    fn create(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        Self::connect_impl(ctx, args)
    }

    fn connect(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        Self::connect_impl(ctx, args)
    }
}

/// `amatch_vtab`
struct AmatchTable {
    st: Arc<VtabState>,
}

impl VirtualTable for AmatchTable {
    /// `amatchBestIndex()`
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        let mut i_plan = 0i32;
        let (mut i_dist_term, mut i_lang_term) = (None, None);
        for (i, c) in info.constraints.iter().enumerate() {
            if !c.usable {
                continue;
            }
            if i_plan & 1 == 0 && c.i_column == 0 && c.op == VTabConstraintOp::Match {
                i_plan |= 1;
                info.constraint_usage[i].argv_index = 1;
                info.constraint_usage[i].omit = true;
            }
            if i_plan & 2 == 0 && c.i_column == 1 && matches!(c.op, VTabConstraintOp::Lt | VTabConstraintOp::Le) {
                i_plan |= 2;
                i_dist_term = Some(i);
            }
            if i_plan & 4 == 0 && c.i_column == 2 && c.op == VTabConstraintOp::Eq {
                i_plan |= 4;
                info.constraint_usage[i].omit = true;
                i_lang_term = Some(i);
            }
        }
        if let (true, Some(i)) = (i_plan & 2 != 0, i_dist_term) {
            info.constraint_usage[i].argv_index = 1 + usize::from(i_plan & 1 != 0);
        }
        if let (true, Some(i)) = (i_plan & 4 != 0, i_lang_term) {
            let mut idx = 1;
            if i_plan & 1 != 0 {
                idx += 1;
            }
            if i_plan & 2 != 0 {
                idx += 1;
            }
            info.constraint_usage[i].argv_index = idx;
        }
        info.idx_num = i_plan;
        if info.order_by.len() == 1 && info.order_by[0].i_column == 1 && !info.order_by[0].desc {
            info.order_by_consumed = true;
        }
        info.estimated_cost = 10000.0;
        Ok(())
    }

    /// `amatchOpen()`
    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(AmatchCursor::new(Arc::clone(&self.st))))
    }

    /// `amatchUpdate()`
    fn update(&mut self, _ctx: &mut dyn VTabHostContext, op: VTabUpdateOperation) -> Result<Option<i64>> {
        let z_self = &self.st.z_self;
        let err = |m: String| Err(SqliteError::new(ErrorCode::Error, m));
        match op {
            VTabUpdateOperation::Delete { .. } => err(format!("DELETE from {z_self} is not allowed")),
            VTabUpdateOperation::Update { .. } => err(format!("UPDATE of {z_self} is not allowed")),
            VTabUpdateOperation::Insert { values, .. } => {
                let nn = |i: usize| values.get(i).is_some_and(|v| !v.is_null());
                if nn(AMATCH_COL_WORD) || nn(AMATCH_COL_DISTANCE) || nn(AMATCH_COL_LANGUAGE) {
                    return err(format!("INSERT INTO {z_self} allowed for column [command] only"));
                }
                let _ = AMATCH_COL_COMMAND;
                Ok(None)
            }
        }
    }
}

/// `amatch_word`
#[derive(Debug, Clone)]
struct AmatchWord {
    r_cost: i32,
    i_seq: i32,
    n_match: usize,
    /// `zCost`: the cost and sequence number, encoded to sort in cost order
    z_cost: Vec<u8>,
    /// `zWord`: two characters of the match length, then the word
    z_word: Vec<u8>,
}

/// `amatch_cursor`
struct AmatchCursor {
    st: Arc<VtabState>,
    i_lang: i32,
    r_limit: i32,
    n_word: i32,
    z_input: Vec<u8>,
    words: Vec<AmatchWord>,
    /// `pCost`, `pWord`: words by `zCost` and by `zWord`
    p_cost: BTreeMap<Vec<u8>, usize>,
    p_word: BTreeMap<Vec<u8>, usize>,
    p_current: Option<usize>,
    lazy: bool,
    /// The rows a cursor not asked to work lazily reads at once.
    buffer: Option<(Vec<(Vec<u8>, i32)>, usize)>,
}

/// `amatchEncodeInt(x, z)`
fn encode_int(x: i32) -> [u8; 4] {
    const A: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ^abcdefghijklmnopqrstuvwxyz~";
    [
        A[((x >> 18) & 0x3f) as usize],
        A[((x >> 12) & 0x3f) as usize],
        A[((x >> 6) & 0x3f) as usize],
        A[(x & 0x3f) as usize],
    ]
}

/// `amatchWriteCost(pWord)`
fn write_cost(r_cost: i32, i_seq: i32) -> Vec<u8> {
    let mut z = encode_int(r_cost).to_vec();
    z.extend_from_slice(&encode_int(i_seq));
    z
}

impl AmatchCursor {
    fn new(st: Arc<VtabState>) -> Self {
        let mut c = Self {
            st,
            i_lang: 0,
            r_limit: 1_000_000,
            n_word: 0,
            z_input: Vec::new(),
            words: Vec::new(),
            p_cost: BTreeMap::new(),
            p_word: BTreeMap::new(),
            p_current: None,
            lazy: false,
            buffer: None,
        };
        c.clear();
        c
    }

    /// `amatchClearCursor(pCur)`
    fn clear(&mut self) {
        self.words.clear();
        self.z_input.clear();
        self.p_cost.clear();
        self.p_word.clear();
        self.p_current = None;
        self.r_limit = 1_000_000;
        self.i_lang = 0;
        self.n_word = 0;
        self.buffer = None;
    }

    /// `amatchAddWord(pCur, rCost, nMatch, zWordBase, zWordTail)`
    fn add_word(&mut self, r_cost: i32, n_match: usize, base: &[u8], tail: &[u8]) {
        if r_cost > self.r_limit {
            return;
        }
        let z_buf4 = encode_int(n_match as i32);
        let mut key = z_buf4[2..4].to_vec();
        key.extend_from_slice(base);
        key.extend_from_slice(tail);
        if let Some(&w) = self.p_word.get(&key) {
            if self.words[w].r_cost > r_cost {
                let old = self.words[w].z_cost.clone();
                self.p_cost.remove(&old);
                self.words[w].r_cost = r_cost;
                self.words[w].z_cost = write_cost(r_cost, self.words[w].i_seq);
                self.p_cost.insert(self.words[w].z_cost.clone(), w);
            }
            return;
        }
        let i_seq = self.n_word;
        self.n_word += 1;
        let z_cost = write_cost(r_cost, i_seq);
        let idx = self.words.len();
        self.words.push(AmatchWord { r_cost, i_seq, n_match, z_cost: z_cost.clone(), z_word: key.clone() });
        self.p_cost.insert(z_cost, idx);
        self.p_word.insert(key, idx);
    }

    /// `amatchVocabSchema(p)`
    fn vocab_schema(&self, ctx: &mut dyn VTabHostContext) -> String {
        let mut slot = self.st.schema.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(s) = &*slot {
            return s.clone();
        }
        let mut z_ret = self.st.z_db.clone();
        if let Ok(rows) = ctx.query_sql(
            "SELECT 1 FROM temp.sqlite_schema WHERE type IN ('table','view') AND name=?1 COLLATE nocase",
            &[Value::Text(self.st.z_vocab_tab.clone().unwrap_or_default())],
        ) && !rows.is_empty()
        {
            z_ret = "temp".to_owned();
        }
        *slot = Some(z_ret.clone());
        z_ret
    }

    /// The first vocabulary word that is `>= z` (`pVCheck` bound to `z` and stepped once).
    fn vcheck(&self, ctx: &mut dyn VTabHostContext, schema: &str, z: &[u8]) -> Result<Option<Vec<u8>>> {
        let st = &self.st;
        let word = fmt_w(st.z_vocab_word.as_deref().unwrap_or(""));
        let tab = fmt_w(st.z_vocab_tab.as_deref().unwrap_or(""));
        let sql = match st.z_vocab_lang.as_deref() {
            Some(l) if !l.is_empty() => format!(
                "SELECT \"{word}\" FROM \"{}\".\"{tab}\" WHERE \"{word}\">=?1 AND \"{}\"=?2 ORDER BY 1 LIMIT 1",
                fmt_w(schema),
                fmt_w(l)
            ),
            _ => format!(
                "SELECT \"{word}\" FROM \"{}\".\"{tab}\" WHERE \"{word}\">=?1 ORDER BY 1 LIMIT 1",
                fmt_w(schema)
            ),
        };
        let mut params = vec![raw_text_val(z.to_vec())];
        if st.z_vocab_lang.as_deref().is_some_and(|l| !l.is_empty()) {
            params.push(Value::Integer(i64::from(self.i_lang)));
        }
        let rows = ctx.query_sql(&sql, &params)?;
        Ok(rows.first().and_then(|r| r.first()).map(bytes_of))
    }

    /// `amatchNext(cur)`
    fn next_word(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        let schema = self.vocab_schema(ctx);
        let st = Arc::clone(&self.st);
        let mut is_match = false;
        let mut p_word: Option<usize>;
        loop {
            let Some((&_, &w)) = self.p_cost.iter().next() else {
                p_word = None;
                break;
            };
            p_word = Some(w);
            let z_cost = self.words[w].z_cost.clone();
            self.p_cost.remove(&z_cost);
            let pw = self.words[w].clone();
            let base = pw.z_word[2..].to_vec();
            let n_word = base.len();
            let mut z_next: Vec<u8> = Vec::new();
            let z_input = self.z_input.clone();
            let at_in = |i: usize| z_input.get(pw.n_match + i).copied().unwrap_or(0);
            let mut z_next_in: Vec<u8> = Vec::new();
            let mut n_next_in = 0usize;
            if at_in(0) != 0 {
                z_next_in.push(at_in(0));
                let mut i = 1;
                while i <= 4 && (at_in(i) & 0xc0) == 0x80 {
                    z_next_in.push(at_in(i));
                    i += 1;
                }
                n_next_in = i;
            }
            let first_in = z_next_in.first().copied().unwrap_or(0);
            if first_in != 0 && first_in != b'*' {
                let mut z_buf = base.clone();
                z_buf.extend_from_slice(&z_next_in);
                if let Some(z_w) = self.vcheck(ctx, &schema, &z_buf)?
                    && z_w.starts_with(&z_buf)
                {
                    self.add_word(pw.r_cost, pw.n_match + n_next_in, &z_buf, b"");
                }
            }
            loop {
                let mut z_buf = base.clone();
                z_buf.extend_from_slice(&z_next);
                let Some(z_w) = self.vcheck(ctx, &schema, &z_buf)? else { break };
                if z_w.len() < n_word || z_w[..n_word] != base[..] {
                    break;
                }
                let w_at = |i: usize| z_w.get(n_word + i).copied().unwrap_or(0);
                if (z_next_in.first() == Some(&b'*') && z_next_in.len() == 1) || (z_next_in.is_empty() && w_at(0) == 0) {
                    is_match = true;
                    z_next_in.clear();
                    n_next_in = 0;
                    break;
                }
                z_next = vec![w_at(0)];
                let mut i = 1;
                while i <= 4 && (w_at(i) & 0xc0) == 0x80 {
                    z_next.push(w_at(i));
                    i += 1;
                }
                if st.r_ins > 0 {
                    self.add_word(pw.r_cost + st.r_ins, pw.n_match, &base, &z_next);
                }
                if st.r_sub > 0 {
                    self.add_word(pw.r_cost + st.r_sub, pw.n_match + n_next_in, &base, &z_next);
                }
                if st.r_ins < 0 && st.r_sub < 0 {
                    break;
                }
                let last = z_next.len() - 1;
                // amatch.c:1270 (trunk 99c8387): 0xff has no successor; wrapping would loop.
                if z_next[last] == 0xff {
                    break;
                }
                z_next[last] = z_next[last].wrapping_add(1);
            }
            if st.r_del > 0 {
                self.add_word(pw.r_cost + st.r_del, pw.n_match + n_next_in, &base, b"");
            }
            for rule in &st.rules {
                if rule.i_lang != self.i_lang {
                    continue;
                }
                let n_from = rule.z_from.len();
                let in_at: Vec<u8> = (0..n_from).map(&at_in).collect();
                if in_at == rule.z_from {
                    self.add_word(pw.r_cost + rule.r_cost, pw.n_match + n_from, &pw.z_word[2..], &rule.z_to);
                }
            }
            if is_match {
                break;
            }
        }
        self.p_current = p_word;
        Ok(())
    }

    /// The rest of the scan, read at once.
    fn read_all(&mut self, ctx: &mut dyn VTabHostContext) -> Result<Vec<(Vec<u8>, i32)>> {
        let mut out = Vec::new();
        while let Some(w) = self.p_current {
            out.push((self.words[w].z_word[2..].to_vec(), self.words[w].r_cost));
            self.next_word(ctx)?;
        }
        Ok(out)
    }
}

impl VirtualCursor for AmatchCursor {
    fn set_lazy(&mut self, lazy: bool) -> bool {
        self.lazy = lazy;
        true
    }

    fn unlazy(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        if self.lazy && self.buffer.is_none() {
            let rows = self.read_all(ctx)?;
            self.buffer = Some((rows, 0));
        }
        self.lazy = false;
        Ok(())
    }

    /// `amatchFilter()`
    fn filter(&mut self, ctx: &mut dyn VTabHostContext, idx_num: i32, _idx_str: Option<&str>, args: &[Value]) -> Result<()> {
        self.clear();
        let mut idx = 0;
        let mut z_word: Vec<u8> = b"*".to_vec();
        if idx_num & 1 != 0 {
            z_word = args.first().map(bytes_of).unwrap_or_default();
            idx += 1;
        }
        if idx_num & 2 != 0 {
            self.r_limit = truncate_int(args.get(idx).map_or(0, Value::to_integer_lossy));
            idx += 1;
        }
        if idx_num & 4 != 0 {
            self.i_lang = truncate_int(args.get(idx).map_or(0, Value::to_integer_lossy));
        }
        let mut rc = Ok(());
        if z_word.len() > AMATCH_MX_WORD {
            z_word.truncate(AMATCH_MX_WORD);
            rc = Err(SqliteError::new(ErrorCode::TooBig, "string or blob too big"));
        }
        self.z_input = z_word;
        self.add_word(0, 0, b"", b"");
        // (the result of amatchNext() is not looked at here)
        let _ = self.next_word(ctx);
        if !self.lazy {
            let rows = self.read_all(ctx)?;
            self.buffer = Some((rows, 0));
        }
        rc
    }

    /// `amatchNext()`
    fn next(&mut self) -> Result<()> {
        if let Some((rows, pos)) = &mut self.buffer {
            if *pos < rows.len() {
                *pos += 1;
            }
        }
        Ok(())
    }

    fn next_ctx(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        if self.buffer.is_some() {
            return self.next();
        }
        self.next_word(ctx)
    }

    /// `amatchEof()`
    fn eof(&self) -> bool {
        match &self.buffer {
            Some((rows, pos)) => *pos >= rows.len(),
            None => self.p_current.is_none(),
        }
    }

    /// `amatchColumn()`
    fn column(&self, i: usize) -> Result<Value> {
        let (word, dist) = match &self.buffer {
            Some((rows, pos)) => rows[*pos].clone(),
            None => {
                let w = &self.words[self.p_current.expect("current word")];
                (w.z_word[2..].to_vec(), w.r_cost)
            }
        };
        Ok(match i {
            AMATCH_COL_WORD => raw_text_val(word),
            AMATCH_COL_DISTANCE => Value::Integer(i64::from(dist)),
            AMATCH_COL_LANGUAGE => Value::Integer(i64::from(self.i_lang)),
            AMATCH_COL_NWORD => Value::Integer(i64::from(self.n_word)),
            _ => Value::Null,
        })
    }

    /// `amatchRowid()`: C never sets `iRowid`.
    fn rowid(&self) -> Result<i64> {
        Ok(0)
    }
}
