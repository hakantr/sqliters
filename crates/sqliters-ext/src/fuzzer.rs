//! `fuzzer` virtual table (`ext/misc/fuzzer.c`): generates variations of an input word at
//! increasing edit distances, using the transformation rules of a data table.
//!
//! The C code links rules and stems with pointers. Here rules and stems live in arenas and the
//! lists are chains of indices, so every list operation (merge order for equal costs, insertion
//! into the 20-slot queue, the hash chain) runs the same steps as the C code.
#![forbid(unsafe_code)]

use std::sync::Arc;

use sqliters_types::{
    ErrorCode, Result, SqliteError, VTabConfigOption, VTabConstraintOp, VTabHostContext, VTabIndexInfo, Value,
    VirtualCursor, VirtualTable, VirtualTableModule,
};

/// `FUZZER_MX_LENGTH`: maximum length of a rule string.
const FUZZER_MX_LENGTH: usize = 50;
/// `FUZZER_MX_RULEID`: maximum rule ID.
const FUZZER_MX_RULEID: i64 = 2_147_483_647;
/// `FUZZER_MX_COST`: maximum single-rule cost.
const FUZZER_MX_COST: i32 = 1000;
/// `FUZZER_MX_OUTPUT_LENGTH`: maximum length of an output string.
const FUZZER_MX_OUTPUT_LENGTH: i32 = 100;
/// `FUZZER_HASH`: hash table size.
const FUZZER_HASH: usize = 4001;
/// `FUZZER_NQUEUE`: number of slots on the stem queue.
const FUZZER_NQUEUE: usize = 20;

/// `fuzzer_rule`.
struct Rule {
    next: Option<usize>,
    from: Vec<u8>,
    to: Vec<u8>,
    cost: i32,
    ruleset: i32,
}

/// A reference to a rule: `pCur->nullRule` or a rule of the table.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RuleRef {
    Null,
    Table(usize),
}

/// `fuzzerMergeRules`: both lists are sorted by cost; the merge keeps `pA` first on ties.
fn merge_rules(rules: &mut [Rule], mut a: Option<usize>, mut b: Option<usize>) -> Option<usize> {
    let mut head: Option<usize> = None;
    let mut tail: Option<usize> = None;
    let push = |rules: &mut [Rule], i: usize, head: &mut Option<usize>, tail: &mut Option<usize>| {
        match *tail {
            Some(t) => rules[t].next = Some(i),
            None => *head = Some(i),
        }
        *tail = Some(i);
    };
    while let (Some(ia), Some(ib)) = (a, b) {
        if rules[ia].cost <= rules[ib].cost {
            push(rules, ia, &mut head, &mut tail);
            a = rules[ia].next;
        } else {
            push(rules, ib, &mut head, &mut tail);
            b = rules[ib].next;
        }
    }
    let rest = if a.is_none() { b } else { a };
    match tail {
        Some(t) => rules[t].next = rest,
        None => head = rest,
    }
    head
}

/// `fuzzerDequote`.
fn dequote(z: &str) -> String {
    let b = z.as_bytes();
    let mut q = b.first().copied().unwrap_or(0);
    if q != b'[' && q != b'\'' && q != b'"' && q != b'`' {
        return z.to_owned();
    }
    if q == b'[' {
        q = b']';
    }
    let mut out = Vec::new();
    let mut i = 1;
    while i < b.len() {
        if b[i] == q {
            i += 1;
        }
        // (C copies zIn[iIn] even after the skip: the terminator at the end)
        out.push(b.get(i).copied().unwrap_or(0));
        i += 1;
    }
    if let Some(nul) = out.iter().position(|&c| c == 0) {
        out.truncate(nul);
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `%Q` of a name: single-quoted with the quotes doubled.
fn quote_q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// The `fuzzer` module.
pub struct FuzzerModule;

/// The loaded rules, shared by the table's cursors.
struct Rules {
    rules: Vec<Rule>,
    head: Option<usize>,
}

impl FuzzerModule {
    /// `fuzzerConnect`
    fn connect_impl(ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        let class_name = "fuzzer".to_owned();
        if args.len() != 1 {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("{class_name}: wrong number of CREATE VIRTUAL TABLE arguments"),
            ));
        }
        let table = dequote(&args[0]);
        let rules = load_rules(ctx, &class_name, &table)?;
        ctx.declare_vtab("CREATE TABLE x(word,distance,ruleset)")?;
        ctx.set_vtab_config(VTabConfigOption::Innocuous)?;
        Ok(Box::new(FuzzerTable { rules: Arc::new(rules) }))
    }
}

/// `fuzzerLoadRules` and `fuzzerLoadOneRule`.
fn load_rules(ctx: &mut dyn VTabHostContext, class: &str, table: &str) -> Result<Rules> {
    let db = ctx.db_name().to_owned();
    let sql = format!("SELECT * FROM {}.{}", quote_q(&db), quote_q(table));
    let fail = |msg: String| SqliteError::new(ErrorCode::Error, msg);
    // fuzzer.c:381-383: a prepare error is "%s: %s" with sqlite3_errmsg(); a step error only
    // reaches rc through sqlite3_finalize() (fuzzer.c:407), with no message of the module's
    let rows = ctx
        .query_sql_staged(&sql, &[])
        .map_err(|e| SqliteError::with_extended(e.extended_code, format!("{class}: {}", e.message)))?
        .map_err(|e| SqliteError::with_extended(e.extended_code, ""))?;
    // sqlite3_column_count(): the rows carry it; an empty table's is asked from the schema
    let ncol = match rows.first() {
        Some(r) => r.len() as i64,
        None => {
            let info = ctx.query_sql(
                "SELECT count(*) FROM pragma_table_info(?1, ?2)",
                &[Value::Text(table.to_owned()), Value::Text(db.clone())],
            )?;
            info.first().and_then(|r| r.first()).map_or(0, Value::to_integer_lossy)
        }
    };
    if ncol != 4 {
        return Err(fail(format!("{class}: {table} has {ncol} columns, expected 4")));
    }
    let mut rules: Vec<Rule> = Vec::new();
    let mut head: Option<usize> = None;
    let mut error: Option<SqliteError> = None;
    for row in &rows {
        let ruleset = row[0].to_integer_lossy();
        let text = |v: &Value| if v.is_null() { Vec::new() } else { v.to_text_lossy().into_bytes() };
        let (from, to) = (text(&row[1]), text(&row[2]));
        let cost = row[3].to_integer_lossy() as i32;
        // Silently ignore null transformations
        if from == to {
            continue;
        }
        if cost <= 0 || cost > FUZZER_MX_COST {
            error = Some(fail(format!("{class}: cost must be between 1 and {FUZZER_MX_COST}")));
        } else if from.len() > FUZZER_MX_LENGTH || to.len() > FUZZER_MX_LENGTH {
            error = Some(fail(format!("{class}: maximum string length is {FUZZER_MX_LENGTH}")));
        } else if !(0..=FUZZER_MX_RULEID).contains(&ruleset) {
            error = Some(fail(format!("{class}: ruleset must be between 0 and {FUZZER_MX_RULEID}")));
        } else {
            rules.push(Rule { next: head, from, to, cost, ruleset: ruleset as i32 });
            head = Some(rules.len() - 1);
        }
        if error.is_some() {
            break;
        }
    }
    if let Some(e) = error {
        return Err(e);
    }
    // All rules are now in a singly linked list starting at head: sort them by cost.
    let mut a: [Option<usize>; 15] = [None; 15];
    let mut p_head = head;
    while let Some(mut x) = p_head {
        p_head = rules[x].next;
        rules[x].next = None;
        let mut i = 0;
        while a[i].is_some() && i < a.len() - 1 {
            x = merge_rules(&mut rules, a[i], Some(x)).expect("non-empty merge");
            a[i] = None;
            i += 1;
        }
        a[i] = merge_rules(&mut rules, a[i], Some(x));
    }
    let mut x = a[0];
    for slot in a.iter().skip(1) {
        x = merge_rules(&mut rules, *slot, x);
    }
    Ok(Rules { rules, head: x })
}

impl VirtualTableModule for FuzzerModule {
    fn name(&self) -> &str {
        "fuzzer"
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

/// `fuzzer_vtab`
struct FuzzerTable {
    rules: Arc<Rules>,
}

impl VirtualTable for FuzzerTable {
    /// `fuzzerBestIndex()`
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        let mut i_plan = 0i32;
        let mut i_dist_term: Option<usize> = None;
        let mut i_ruleset_term: Option<usize> = None;
        let mut seen_match = false;
        let mut r_cost = 1e12f64;
        for (i, c) in info.constraints.iter().enumerate() {
            if c.i_column == 0 && c.op == VTabConstraintOp::Match {
                seen_match = true;
            }
            if !c.usable {
                continue;
            }
            if i_plan & 1 == 0 && c.i_column == 0 && c.op == VTabConstraintOp::Match {
                i_plan |= 1;
                info.constraint_usage[i].argv_index = 1;
                info.constraint_usage[i].omit = true;
                r_cost /= 1e6;
            }
            if i_plan & 2 == 0 && c.i_column == 1 && matches!(c.op, VTabConstraintOp::Lt | VTabConstraintOp::Le) {
                i_plan |= 2;
                i_dist_term = Some(i);
                r_cost /= 10.0;
            }
            if i_plan & 4 == 0 && c.i_column == 2 && c.op == VTabConstraintOp::Eq {
                i_plan |= 4;
                info.constraint_usage[i].omit = true;
                i_ruleset_term = Some(i);
                r_cost /= 10.0;
            }
        }
        if let (true, Some(i)) = (i_plan & 2 != 0, i_dist_term) {
            info.constraint_usage[i].argv_index = 1 + usize::from(i_plan & 1 != 0);
        }
        if let (true, Some(i)) = (i_plan & 4 != 0, i_ruleset_term) {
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
        if seen_match && i_plan & 1 == 0 {
            r_cost = 1e99;
        }
        info.estimated_cost = r_cost;
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(FuzzerCursor::new(Arc::clone(&self.rules))))
    }
}

/// `fuzzer_stem`
struct Stem {
    /// Word being fuzzed (`zBasis`).
    basis: Vec<u8>,
    rule: Option<RuleRef>,
    next: Option<usize>,
    hash: Option<usize>,
    base_cost: i32,
    cost_x: i32,
    /// Apply the rule at this character offset (`n`, a `signed char` in C).
    n: i32,
}

/// `fuzzer_cursor`
struct FuzzerCursor {
    rules: Arc<Rules>,
    stems: Vec<Stem>,
    i_rowid: i64,
    r_limit: i32,
    p_stem: Option<usize>,
    p_done: Option<usize>,
    queue: [Option<usize>; FUZZER_NQUEUE],
    mx_queue: usize,
    i_ruleset: i32,
    ap_hash: Vec<Option<usize>>,
}

impl FuzzerCursor {
    fn new(rules: Arc<Rules>) -> Self {
        Self {
            rules,
            stems: Vec::new(),
            i_rowid: 0,
            r_limit: 0,
            p_stem: None,
            p_done: None,
            queue: [None; FUZZER_NQUEUE],
            mx_queue: 0,
            i_ruleset: 0,
            ap_hash: vec![None; FUZZER_HASH],
        }
    }

    /// `fuzzerClearCursor(pCur, 1)`
    fn clear(&mut self) {
        self.stems.clear();
        self.r_limit = 0;
        self.mx_queue = 0;
        self.p_stem = None;
        self.p_done = None;
        self.queue = [None; FUZZER_NQUEUE];
        self.ap_hash.iter_mut().for_each(|h| *h = None);
    }

    fn rule(&self, r: RuleRef) -> (usize, usize, i32, i32) {
        // (nFrom, nTo, rCost, iRuleset)
        match r {
            RuleRef::Null => (0, 0, 0, self.i_ruleset),
            RuleRef::Table(i) => {
                let rule = &self.rules.rules[i];
                (rule.from.len(), rule.to.len(), rule.cost, rule.ruleset)
            }
        }
    }

    /// `pRule->pNext`
    fn rule_next(&self, r: RuleRef) -> Option<RuleRef> {
        let next = match r {
            RuleRef::Null => self.rules.head,
            RuleRef::Table(i) => self.rules.rules[i].next,
        };
        next.map(RuleRef::Table)
    }

    /// `fuzzerRender`: the current output term of a stem.
    fn render(&self, s: usize) -> Vec<u8> {
        let stem = &self.stems[s];
        let Some(rule) = stem.rule else { return stem.basis.clone() };
        if stem.n < 0 {
            return stem.basis.clone();
        }
        let n = stem.n as usize;
        let (n_from, _, _, _) = self.rule(rule);
        let to: &[u8] = match rule {
            RuleRef::Null => &[],
            RuleRef::Table(i) => &self.rules.rules[i].to,
        };
        let mut out = Vec::with_capacity(stem.basis.len() + to.len());
        out.extend_from_slice(&stem.basis[..n.min(stem.basis.len())]);
        out.extend_from_slice(to);
        out.extend_from_slice(stem.basis.get(n + n_from..).unwrap_or(&[]));
        out
    }

    /// `fuzzerHash`
    fn hash(z: &[u8]) -> usize {
        let mut h: u32 = 0;
        for &c in z {
            if c == 0 {
                break;
            }
            // (`*(z++)` is a `char`: sign-extended)
            h = (h << 3) ^ (h >> 29) ^ (c as i8 as i32 as u32);
        }
        (h % FUZZER_HASH as u32) as usize
    }

    /// `fuzzerCost`
    fn cost(&mut self, s: usize) -> i32 {
        let rule_cost = self.stems[s].rule.map_or(0, |r| self.rule(r).2);
        self.stems[s].cost_x = self.stems[s].base_cost + rule_cost;
        self.stems[s].cost_x
    }

    /// `fuzzerSeen`: whether the string the stem renders has been emitted already.
    fn seen(&self, s: usize) -> bool {
        let buf = self.render(s);
        let mut p = self.ap_hash[Self::hash(&buf)];
        while let Some(i) = p {
            if self.stems[i].basis == buf {
                return true;
            }
            p = self.stems[i].hash;
        }
        false
    }

    /// `fuzzerSkipRule`
    fn skip_rule(&self, rule: Option<RuleRef>, n_basis: i32) -> bool {
        match rule {
            None => false,
            Some(r) => {
                let (n_from, n_to, _, ruleset) = self.rule(r);
                ruleset != self.i_ruleset || n_basis + n_to as i32 - n_from as i32 > FUZZER_MX_OUTPUT_LENGTH
            }
        }
    }

    /// `fuzzerAdvance`: false when the stem can generate no more values.
    fn advance(&mut self, s: usize) -> bool {
        while let Some(rule) = self.stems[s].rule {
            let (n_from, _, _, _) = self.rule(rule);
            let n_basis = self.stems[s].basis.len() as i32;
            while self.stems[s].n < n_basis - n_from as i32 {
                self.stems[s].n += 1;
                let n = self.stems[s].n as usize;
                let matches = n_from == 0
                    || match rule {
                        RuleRef::Null => true,
                        RuleRef::Table(i) => self.stems[s].basis[n..].starts_with(&self.rules.rules[i].from),
                    };
                if matches && !self.seen(s) {
                    self.cost(s);
                    return true;
                }
            }
            self.stems[s].n = -1;
            let mut next = self.rule_next(rule);
            while self.skip_rule(next, n_basis) {
                next = next.and_then(|r| self.rule_next(r));
            }
            self.stems[s].rule = next;
            if next.is_some() && self.cost(s) > self.r_limit {
                self.stems[s].rule = None;
            }
        }
        false
    }

    /// `fuzzerMergeStems`: sorted by `rCostX`, `pA` first on ties.
    fn merge_stems(&mut self, mut a: Option<usize>, mut b: Option<usize>) -> Option<usize> {
        let mut head: Option<usize> = None;
        let mut tail: Option<usize> = None;
        while let (Some(ia), Some(ib)) = (a, b) {
            let pick = if self.stems[ia].cost_x <= self.stems[ib].cost_x {
                a = self.stems[ia].next;
                ia
            } else {
                b = self.stems[ib].next;
                ib
            };
            match tail {
                Some(t) => self.stems[t].next = Some(pick),
                None => head = Some(pick),
            }
            tail = Some(pick);
        }
        let rest = if a.is_none() { b } else { a };
        match tail {
            Some(t) => self.stems[t].next = rest,
            None => head = rest,
        }
        head
    }

    /// `fuzzerLowestCostStem`
    fn lowest_cost_stem(&mut self) -> Option<usize> {
        if self.p_stem.is_none() {
            let mut best: Option<(usize, usize)> = None; // (queue slot, stem)
            for i in 0..=self.mx_queue {
                let Some(x) = self.queue[i] else { continue };
                if best.is_none_or(|(_, b)| self.stems[b].cost_x > self.stems[x].cost_x) {
                    best = Some((i, x));
                }
            }
            if let Some((i, b)) = best {
                self.queue[i] = self.stems[b].next;
                self.stems[b].next = None;
                self.p_stem = Some(b);
            }
        }
        self.p_stem
    }

    /// `fuzzerInsert`
    fn insert(&mut self, mut new: usize) -> Option<usize> {
        // If pCur->pStem exists and is greater than pNew, then make pNew the new pCur->pStem
        // and insert the old pCur->pStem instead.
        if let Some(x) = self.p_stem
            && self.stems[x].cost_x > self.stems[new].cost_x
        {
            self.stems[new].next = None;
            self.p_stem = Some(new);
            new = x;
        }
        // Insert the new value
        self.stems[new].next = None;
        let mut x = Some(new);
        let mut i = 0;
        while i <= self.mx_queue {
            if let Some(q) = self.queue[i] {
                x = self.merge_stems(x, Some(q));
                self.queue[i] = None;
            } else {
                self.queue[i] = x;
                break;
            }
            i += 1;
        }
        if i > self.mx_queue {
            if i < FUZZER_NQUEUE {
                self.mx_queue = i;
                self.queue[i] = x;
            } else {
                x = self.merge_stems(x, self.queue[FUZZER_NQUEUE - 1]);
                self.queue[FUZZER_NQUEUE - 1] = x;
            }
        }
        self.lowest_cost_stem()
    }

    /// `fuzzerNewStem`: the stem goes into the hash table but into neither list.
    fn new_stem(&mut self, word: &[u8], base_cost: i32) -> usize {
        let mut rule = self.rules.head.map(RuleRef::Table);
        while self.skip_rule(rule, word.len() as i32) {
            rule = rule.and_then(|r| self.rule_next(r));
        }
        let h = Self::hash(word);
        self.stems.push(Stem {
            basis: word.to_vec(),
            rule,
            next: None,
            hash: self.ap_hash[h],
            base_cost,
            cost_x: base_cost,
            n: -1,
        });
        let i = self.stems.len() - 1;
        self.ap_hash[h] = Some(i);
        i
    }
}

impl VirtualCursor for FuzzerCursor {
    /// `fuzzerFilter`
    fn filter(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        self.clear();
        self.r_limit = i32::MAX;
        let mut idx = 0;
        let mut word: Vec<u8> = Vec::new();
        let arg = |i: usize| args.get(i).cloned().unwrap_or(Value::Null);
        if idx_num & 1 != 0 {
            let v = arg(idx);
            if !v.is_null() {
                word = v.to_text_lossy().into_bytes();
            }
            idx += 1;
        }
        if idx_num & 2 != 0 {
            self.r_limit = arg(idx).to_integer_lossy() as i32;
            idx += 1;
        }
        if idx_num & 4 != 0 {
            self.i_ruleset = arg(idx).to_integer_lossy() as i32;
        }
        self.i_rowid = 1;
        // If the query term is longer than FUZZER_MX_OUTPUT_LENGTH bytes, this query will
        // return zero rows.
        if (word.len() as i32) < FUZZER_MX_OUTPUT_LENGTH {
            let s = self.new_stem(&word, 0);
            self.p_stem = Some(s);
            self.stems[s].rule = Some(RuleRef::Null);
            self.stems[s].n = word.len() as i32;
        } else {
            self.r_limit = 0;
        }
        Ok(())
    }

    /// `fuzzerNext`
    fn next(&mut self) -> Result<()> {
        self.i_rowid += 1;
        // Use the element the cursor is currently pointing to to create a new stem and
        // insert the new stem into the priority queue.
        let Some(stem) = self.p_stem else { return Ok(()) };
        if self.stems[stem].cost_x > 0 {
            let buf = self.render(stem);
            let cost_x = self.stems[stem].cost_x;
            let new = self.new_stem(&buf, cost_x);
            if !self.advance(new) {
                self.stems[new].next = self.p_done;
                self.p_done = Some(new);
            } else if self.insert(new) == Some(new) {
                return Ok(());
            }
        }
        // Adjust the priority queue so that the first element of the stem list is the next
        // lowest cost word.
        while let Some(stem) = self.p_stem {
            if self.advance(stem) {
                self.p_stem = None;
                let lowest = self.insert(stem).expect("insert fills pStem");
                if self.seen(lowest) {
                    continue;
                }
                return Ok(()); // New word found
            }
            self.p_stem = None;
            self.stems[stem].next = self.p_done;
            self.p_done = Some(stem);
            if let Some(low) = self.lowest_cost_stem()
                && !self.seen(low)
            {
                return Ok(());
            }
        }
        // Reach this point only if queue has been exhausted and there is nothing left to be
        // output.
        self.r_limit = 0;
        Ok(())
    }

    /// `fuzzerEof`: a limit of zero or less means the cursor has nothing more to output.
    fn eof(&self) -> bool {
        self.r_limit <= 0
    }

    /// `fuzzerColumn`
    fn column(&self, col_idx: usize) -> Result<Value> {
        let Some(stem) = self.p_stem else { return Ok(Value::Null) };
        Ok(match col_idx {
            0 => Value::Text(String::from_utf8_lossy(&self.render(stem)).into_owned()),
            1 => Value::Integer(i64::from(self.stems[stem].cost_x)),
            _ => Value::Null,
        })
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.i_rowid)
    }
}
