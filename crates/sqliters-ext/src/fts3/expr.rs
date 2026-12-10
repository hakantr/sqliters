//! The MATCH expression parser of FTS3 (`ext/fts3/fts3_expr.c`). The expression tree is an
//! arena of [`Fts3Expr`] nodes; links are indices (`pParent`, `pLeft`, `pRight`).
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};

use super::tokenizer::Tokenizer;
use super::util::*;

/// `sqlite3_fts3_enable_parentheses`: a variable of the test build (`fts3_enable_parentheses`
/// in the Tcl test files sets it); SQLITE_ENABLE_FTS3_PARENTHESIS only changes its start value.
pub static ENABLE_PARENTHESES: AtomicBool = AtomicBool::new(false);

pub(crate) fn enable_parentheses() -> bool {
    ENABLE_PARENTHESES.load(Ordering::Relaxed)
}

pub(crate) const FTSQUERY_NEAR: u8 = 1;
pub(crate) const FTSQUERY_NOT: u8 = 2;
pub(crate) const FTSQUERY_AND: u8 = 3;
pub(crate) const FTSQUERY_OR: u8 = 4;
pub(crate) const FTSQUERY_PHRASE: u8 = 5;

pub(crate) const SQLITE_FTS3_DEFAULT_NEAR_PARAM: i32 = 10;
pub(crate) const SQLITE_FTS3_MAX_EXPR_DEPTH: i32 = 12;

/// `Fts3PhraseToken`
#[derive(Debug, Clone, Default)]
pub(crate) struct PhraseToken {
    pub z: Vec<u8>,
    pub is_prefix: bool,
    pub b_first: bool,
    /// `pDeferred`: index into `ExprTree::deferred`
    pub deferred: Option<usize>,
    /// `pSegcsr` of a token whose doclist is read incrementally (`Fts3Phrase.bIncr`)
    pub segcsr: Option<Box<super::segment::MultiSegReader>>,
}

/// `Fts3Doclist`
#[derive(Debug, Clone, Default)]
pub(crate) struct Doclist {
    pub a_all: Option<Vec<u8>>,
    /// `pNextDocid` (offset into `a_all`); `None` is NULL
    pub next_docid: Option<usize>,
    pub i_docid: i64,
    /// `nList` of the current docid (the list itself is `Phrase::poslist`)
    pub n_list: usize,
}

/// `Fts3Phrase`
#[derive(Debug, Clone, Default)]
pub(crate) struct Phrase {
    pub tokens: Vec<PhraseToken>,
    pub i_column: i32,
    pub doclist: Doclist,
    /// `iDoclistToken`
    pub i_doclist_token: i32,
    /// the position list of the current row (`doclist.pList`, `nList`): a private copy of
    /// the bytes of the list (with its 0x00 terminator unless trimmed by NEAR)
    pub poslist: Vec<u8>,
    pub has_list: bool,
    /// `pOrPoslist` (offset into `doclist.a_all`) and `iOrDocid`
    pub or_poslist: Option<usize>,
    pub or_docid: i64,
    /// `bIncr`: the doclist is loaded incrementally
    pub b_incr: bool,
    /// for a one-token incremental phrase: where the current position list lives in the
    /// token reader's segment node (`(Fts3SegReader.iIdx, offset)`); `fts3EvalNearTrim()`
    /// edits the list in place there
    pub poslist_src: Option<(i32, usize)>,
}

/// `Fts3Expr`
#[derive(Debug, Clone, Default)]
pub(crate) struct Fts3Expr {
    pub e_type: u8,
    pub n_near: i32,
    pub phrase: Option<Phrase>,
    pub parent: Option<usize>,
    pub left: Option<usize>,
    pub right: Option<usize>,
    pub i_docid: i64,
    pub b_eof: bool,
    pub b_start: bool,
    /// `bDeferred`: the expression is entirely deferred
    pub b_deferred: bool,
    /// `aMI` (3 values per column), `iPhrase`
    pub a_mi: Option<Vec<u32>>,
    pub i_phrase: i32,
}

/// An expression: nodes and the index of the root.
#[derive(Debug, Clone, Default)]
pub(crate) struct ExprTree {
    pub nodes: Vec<Fts3Expr>,
    pub root: Option<usize>,
    /// `pCsr->pDeferred` (fts3_write.c `Fts3DeferredToken`)
    pub deferred: Vec<DeferredToken>,
    /// `pCsr->nRowAvg` and `pCsr->nDoc` (fts3EvalAverageDocsize)
    pub n_row_avg: i32,
    pub n_doc: i64,
}

/// `Fts3DeferredToken` (fts3_write.c:113)
#[derive(Debug, Clone)]
pub(crate) struct DeferredToken {
    /// the phrase node and the token of the phrase (`pToken`)
    pub node: usize,
    pub tok: usize,
    /// the column the token must occur in
    pub i_col: i32,
    /// the doclist of the current row, assembled by `sqlite3Fts3CacheDeferredDoclists`
    pub list: Option<super::table::PendingList>,
}

impl ExprTree {
    fn new_node(&mut self, e: Fts3Expr) -> usize {
        self.nodes.push(e);
        self.nodes.len() - 1
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Rc {
    Ok,
    Done,
    Error,
}

struct ParseContext<'a> {
    tokenizer: &'a dyn Tokenizer,
    az_col: &'a [String],
    b_fts4: bool,
    n_col: usize,
    i_default_col: i32,
    is_not: bool,
    n_nest: i32,
    langid: i32,
}

fn fts3isspace(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// `sqlite3Fts3ReadInt` (fts3.c:437): `None` when the number is too large.
pub(crate) fn read_int(z: &[u8]) -> Option<(i32, usize)> {
    let mut v: u64 = 0;
    let mut i = 0;
    while let Some(&c) = z.get(i) {
        if !c.is_ascii_digit() {
            break;
        }
        v = v * 10 + (c - b'0') as u64;
        if v > 0x7FFFFFFF {
            return None;
        }
        i += 1;
    }
    Some((v as i32, i))
}

/// `findBarredChar` (fts3_expr.c:75)
fn find_barred_char(z: &[u8], n: usize) -> Option<usize> {
    for ii in 0..n {
        let c = b(z, ii);
        if c == b'"' || (enable_parentheses() && (c == b'(' || c == b')')) {
            return Some(ii);
        }
    }
    None
}

impl ParseContext<'_> {
    /// `getNextToken` (fts3_expr.c:90). Returns the status, the new node and the bytes consumed.
    fn get_next_token(&mut self, t: &mut ExprTree, i_col: i32, z: &[u8], n: usize) -> (Rc, Option<usize>, usize) {
        let mut consumed = n;
        let mut ret: Option<usize> = None;
        let mut cur = match self.tokenizer.open(&z[..n.min(z.len())]) {
            Ok(c) => c,
            Err(_) => return (Rc::Error, None, consumed),
        };
        let _ = cur.set_languageid(self.langid);
        match cur.next() {
            Ok(Some(tok)) => {
                let (mut i_start, mut i_end) = (tok.start, tok.end);
                if let Some(barred) = find_barred_char(z, i_end) {
                    drop(cur);
                    return self.get_next_token(t, i_col, z, barred);
                }
                let mut phrase = Phrase { i_column: i_col, ..Default::default() };
                let mut ptok = PhraseToken { z: tok.text.clone(), ..Default::default() };
                if i_end < n && b(z, i_end) == b'*' {
                    ptok.is_prefix = true;
                    i_end += 1;
                }
                loop {
                    if !enable_parentheses() && i_start > 0 && b(z, i_start - 1) == b'-' {
                        self.is_not = true;
                        i_start -= 1;
                    } else if self.b_fts4 && i_start > 0 && b(z, i_start - 1) == b'^' {
                        ptok.b_first = true;
                        i_start -= 1;
                    } else {
                        break;
                    }
                }
                phrase.tokens.push(ptok);
                let idx = t.new_node(Fts3Expr {
                    e_type: FTSQUERY_PHRASE,
                    phrase: Some(phrase),
                    ..Default::default()
                });
                ret = Some(idx);
                consumed = i_end;
            }
            Ok(None) => {
                if n > 0 {
                    if let Some(barred) = find_barred_char(z, n) {
                        consumed = barred;
                    }
                }
            }
            Err(_) => return (Rc::Error, None, consumed),
        }
        (Rc::Ok, ret, consumed)
    }

    /// `getNextString` (fts3_expr.c:164)
    fn get_next_string(&mut self, t: &mut ExprTree, input: &[u8]) -> (Rc, Option<usize>) {
        let mut cur = match self.tokenizer.open(input) {
            Ok(c) => c,
            Err(_) => return (Rc::Error, None),
        };
        let _ = cur.set_languageid(self.langid);
        let mut phrase = Phrase { i_column: self.i_default_col, ..Default::default() };
        loop {
            match cur.next() {
                Ok(Some(tok)) => {
                    let mut pt = PhraseToken { z: tok.text.clone(), ..Default::default() };
                    pt.is_prefix = tok.end < input.len() && input[tok.end] == b'*';
                    pt.b_first = tok.start > 0 && input[tok.start - 1] == b'^';
                    phrase.tokens.push(pt);
                }
                Ok(None) => break,
                Err(_) => return (Rc::Error, None),
            }
        }
        let idx = t.new_node(Fts3Expr { e_type: FTSQUERY_PHRASE, phrase: Some(phrase), ..Default::default() });
        (Rc::Ok, Some(idx))
    }

    /// `getNextNode` (fts3_expr.c:262)
    fn get_next_node(&mut self, t: &mut ExprTree, z: &[u8], n: usize) -> (Rc, Option<usize>, usize) {
        const KEYWORDS: [(&[u8], bool, u8); 4] = [
            (b"OR", false, FTSQUERY_OR),
            (b"AND", true, FTSQUERY_AND),
            (b"NOT", true, FTSQUERY_NOT),
            (b"NEAR", false, FTSQUERY_NEAR),
        ];
        self.is_not = false;
        let mut zi = 0usize;
        let mut n_input = n;
        while n_input > 0 && fts3isspace(b(z, zi)) {
            n_input -= 1;
            zi += 1;
        }
        if n_input == 0 {
            return (Rc::Done, None, 0);
        }
        let zin = &z[zi..];
        for (kz, paren_only, e_type) in KEYWORDS {
            if paren_only && !enable_parentheses() {
                continue;
            }
            let kn = kz.len();
            if n_input >= kn && &zin[..kn] == kz {
                let mut n_near = SQLITE_FTS3_DEFAULT_NEAR_PARAM;
                let mut n_key = kn;
                if e_type == FTSQUERY_NEAR && b(zin, 4) == b'/' && b(zin, 5).is_ascii_digit() {
                    let (v, l) = read_int(&zin[5..]).unwrap_or((0, 0));
                    n_near = v;
                    n_key += 1 + l;
                    if n_near >= 1_000_000_000 {
                        n_near = 1_000_000_000;
                    }
                }
                let c_next = b(zin, n_key);
                if fts3isspace(c_next) || c_next == b'"' || c_next == b'(' || c_next == b')' || c_next == 0 {
                    let idx = t.new_node(Fts3Expr { e_type, n_near, ..Default::default() });
                    return (Rc::Ok, Some(idx), zi + n_key);
                }
            }
        }
        if b(zin, 0) == b'"' {
            let mut ii = 1;
            while ii < n_input && zin[ii] != b'"' {
                ii += 1;
            }
            let consumed = zi + ii + 1;
            if ii == n_input {
                return (Rc::Error, None, consumed);
            }
            let (rc, e) = self.get_next_string(t, &zin[1..ii]);
            return (rc, e, consumed);
        }
        if enable_parentheses() {
            if b(zin, 0) == b'(' {
                self.n_nest += 1;
                if self.n_nest > 1000 {
                    return (Rc::Error, None, 0);
                }
                let (rc, e, n_consumed) = self.expr_parse(t, &zin[1..], n_input - 1);
                return (rc, e, zi + 1 + n_consumed);
            } else if b(zin, 0) == b')' {
                self.n_nest -= 1;
                return (Rc::Done, None, zi + 1);
            }
        }
        let mut i_col = self.i_default_col;
        let mut i_col_len = 0usize;
        for ii in 0..self.n_col {
            let col = self.az_col[ii].as_bytes();
            let n_str = col.len();
            if n_input > n_str
                && b(zin, n_str) == b':'
                && zin[..n_str].eq_ignore_ascii_case(col)
            {
                i_col = ii as i32;
                i_col_len = zi + n_str + 1;
                break;
            }
        }
        let (rc, e, mut consumed) = self.get_next_token(t, i_col, &z[i_col_len.min(z.len())..], n - i_col_len);
        consumed += i_col_len;
        (rc, e, consumed)
    }

    /// `fts3ExprParse` (fts3_expr.c:~370). Returns (rc, expression, consumed).
    fn expr_parse(&mut self, t: &mut ExprTree, z: &[u8], n: usize) -> (Rc, Option<usize>, usize) {
        let mut ret: Option<usize> = None;
        let mut prev: Option<usize> = None;
        let mut not_branch: Option<usize> = None;
        let mut n_in = n;
        let mut zi = 0usize;
        let mut rc = Rc::Ok;
        let mut is_require_phrase = true;
        while rc == Rc::Ok {
            let (r, p, n_byte) = self.get_next_node(t, &z[zi.min(z.len())..], n_in);
            rc = r;
            if rc == Rc::Ok {
                if let Some(mut p) = p {
                    if !enable_parentheses() && t.nodes[p].e_type == FTSQUERY_PHRASE && self.is_not {
                        let not = t.new_node(Fts3Expr { e_type: FTSQUERY_NOT, right: Some(p), ..Default::default() });
                        t.nodes[p].parent = Some(not);
                        if let Some(nb) = not_branch {
                            t.nodes[not].left = Some(nb);
                            t.nodes[nb].parent = Some(not);
                        }
                        not_branch = Some(not);
                        // p = pPrev
                        match prev {
                            Some(pp) => p = pp,
                            None => {
                                // pPrev==0: the C code sets p = pPrev (NULL) and then
                                // `pPrev = p` below
                                prev = None;
                                n_in -= n_byte;
                                zi += n_byte;
                                continue;
                            }
                        }
                    } else {
                        let e_type = t.nodes[p].e_type;
                        let is_phrase = e_type == FTSQUERY_PHRASE || t.nodes[p].left.is_some();
                        if !is_phrase && is_require_phrase {
                            rc = Rc::Error;
                            break;
                        }
                        if is_phrase && !is_require_phrase {
                            let and = t.new_node(Fts3Expr { e_type: FTSQUERY_AND, ..Default::default() });
                            self.insert_binary_operator(t, &mut ret, prev.unwrap(), and);
                            prev = Some(and);
                        }
                        if let Some(pv) = prev {
                            let pt = t.nodes[pv].e_type;
                            if (e_type == FTSQUERY_NEAR && !is_phrase && pt != FTSQUERY_PHRASE)
                                || (e_type != FTSQUERY_PHRASE && is_phrase && pt == FTSQUERY_NEAR)
                            {
                                rc = Rc::Error;
                                break;
                            }
                        }
                        if is_phrase {
                            if ret.is_some() {
                                let pv = prev.unwrap();
                                t.nodes[pv].right = Some(p);
                                t.nodes[p].parent = Some(pv);
                            } else {
                                ret = Some(p);
                            }
                        } else {
                            self.insert_binary_operator(t, &mut ret, prev.unwrap(), p);
                        }
                        is_require_phrase = !is_phrase;
                    }
                    prev = Some(p);
                    n_in -= n_byte;
                    zi += n_byte;
                    continue;
                }
            }
            if rc == Rc::Ok || rc == Rc::Done {
                n_in -= n_byte.min(n_in);
                zi += n_byte;
            }
        }
        if rc == Rc::Done && ret.is_some() && is_require_phrase {
            rc = Rc::Error;
        }
        if rc == Rc::Done {
            rc = Rc::Ok;
            if !enable_parentheses() && not_branch.is_some() {
                match ret {
                    None => rc = Rc::Error,
                    Some(r) => {
                        let mut it = not_branch.unwrap();
                        while let Some(l) = t.nodes[it].left {
                            it = l;
                        }
                        t.nodes[it].left = Some(r);
                        t.nodes[r].parent = Some(it);
                        ret = not_branch;
                    }
                }
            }
        }
        let consumed = n - n_in;
        if rc != Rc::Ok {
            return (rc, None, consumed);
        }
        (rc, ret, consumed)
    }

    /// `insertBinaryOperator` (fts3_expr.c:343)
    fn insert_binary_operator(&self, t: &mut ExprTree, head: &mut Option<usize>, prev: usize, new: usize) {
        let mut split = prev;
        while let Some(par) = t.nodes[split].parent {
            if op_precedence(&t.nodes[par]) <= op_precedence(&t.nodes[new]) {
                split = par;
            } else {
                break;
            }
        }
        if let Some(par) = t.nodes[split].parent {
            t.nodes[par].right = Some(new);
            t.nodes[new].parent = Some(par);
        } else {
            *head = Some(new);
        }
        t.nodes[new].left = Some(split);
        t.nodes[split].parent = Some(new);
    }
}

/// `opPrecedence` (fts3_expr.c:322)
fn op_precedence(p: &Fts3Expr) -> i32 {
    if enable_parentheses() {
        p.e_type as i32
    } else if p.e_type == FTSQUERY_NEAR {
        1
    } else if p.e_type == FTSQUERY_OR {
        2
    } else {
        3
    }
}

/// `fts3ExprParseUnbalanced` (fts3_expr.c:1000): the parse without rebalancing and without
/// the depth check. `Err` carries the tree built so far (C: `*ppExpr` may be set).
pub(crate) fn expr_parse_unbalanced(
    tokenizer: &dyn Tokenizer,
    langid: i32,
    az_col: &[String],
    b_fts4: bool,
    n_col: usize,
    i_default_col: i32,
    z: &[u8],
) -> Result<ExprTree, ExprTree> {
    let mut ctx = ParseContext {
        tokenizer,
        az_col,
        b_fts4,
        n_col,
        i_default_col,
        is_not: false,
        n_nest: 0,
        langid,
    };
    let mut t = ExprTree::default();
    let (rc, e, _n) = ctx.expr_parse(&mut t, z, z.len());
    let mut rc = rc;
    if rc == Rc::Ok && ctx.n_nest != 0 {
        rc = Rc::Error;
    }
    t.root = e;
    if rc != Rc::Ok { Err(t) } else { Ok(t) }
}

/// `sqlite3Fts3ExprParse` (fts3_expr.c:1052). `Err` is the error message C stores in
/// `*pzErr` (`malformed MATCH expression: [%s]` or the depth message).
pub(crate) fn expr_parse(
    tokenizer: &dyn Tokenizer,
    langid: i32,
    az_col: &[String],
    b_fts4: bool,
    n_col: usize,
    i_default_col: i32,
    z: &[u8],
) -> Result<ExprTree, String> {
    let malformed = || format!("malformed MATCH expression: [{}]", String::from_utf8_lossy(z));
    let mut t = expr_parse_unbalanced(tokenizer, langid, az_col, b_fts4, n_col, i_default_col, z)
        .map_err(|_| malformed())?;
    if let Some(r) = t.root {
        // "Rebalance the expression. And check that its depth does not exceed
        // SQLITE_FTS3_MAX_EXPR_DEPTH."
        let rc = expr_balance(&mut t, r, SQLITE_FTS3_MAX_EXPR_DEPTH).and_then(|nr| {
            t.root = Some(nr);
            expr_check_depth(&t, Some(nr), SQLITE_FTS3_MAX_EXPR_DEPTH)
        });
        match rc {
            Ok(()) => {}
            Err(Bal::TooBig) => {
                return Err(format!(
                    "FTS expression tree is too large (maximum depth {SQLITE_FTS3_MAX_EXPR_DEPTH})"
                ));
            }
            Err(Bal::Error) => return Err(malformed()),
        }
    }
    Ok(t)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Bal {
    Error,
    TooBig,
}

/// `fts3ExprCheckDepth` (fts3_expr.c:775)
pub(crate) fn expr_check_depth(t: &ExprTree, p: Option<usize>, n_max_depth: i32) -> Result<(), Bal> {
    if let Some(i) = p {
        if n_max_depth < 0 {
            return Err(Bal::TooBig);
        }
        expr_check_depth(t, t.nodes[i].left, n_max_depth - 1)?;
        expr_check_depth(t, t.nodes[i].right, n_max_depth - 1)?;
    }
    Ok(())
}

/// `fts3ExprBalance` (fts3_expr.c:812): transforms the tree below `root` to an equivalent but
/// more balanced form; returns the new root.
pub(crate) fn expr_balance(t: &mut ExprTree, root: usize, n_max_depth: i32) -> Result<usize, Bal> {
    let e_type = t.nodes[root].e_type;
    if n_max_depth == 0 {
        return Err(Bal::Error);
    }
    let mut p_root = Some(root);
    if e_type == FTSQUERY_AND || e_type == FTSQUERY_OR {
        let mut ap_leaf: Vec<Option<usize>> = vec![None; n_max_depth as usize];
        let mut p_free: Option<usize> = None;
        // "Set $p to point to the left-most leaf in the tree of eType nodes."
        let mut p = root;
        while t.nodes[p].e_type == e_type {
            p = t.nodes[p].left.unwrap();
        }
        // "This loop runs once for each leaf in the tree of eType nodes."
        loop {
            let p_parent = t.nodes[p].parent;
            t.nodes[p].parent = None;
            if let Some(pp) = p_parent {
                t.nodes[pp].left = None;
            }
            // (C also sets pRoot=0 here, fts3_expr.c:852; pRoot is only read on the error
            // path, where the arena frees the nodes)
            let mut pn = Some(expr_balance(t, p, n_max_depth - 1)?);
            let mut i_lvl = 0usize;
            while pn.is_some() && (i_lvl as i32) < n_max_depth {
                match ap_leaf[i_lvl] {
                    None => {
                        ap_leaf[i_lvl] = pn;
                        pn = None;
                    }
                    Some(l) => {
                        let f = p_free.unwrap();
                        let r = pn.unwrap();
                        t.nodes[f].left = Some(l);
                        t.nodes[f].right = Some(r);
                        t.nodes[l].parent = Some(f);
                        t.nodes[r].parent = Some(f);
                        pn = Some(f);
                        p_free = t.nodes[f].parent;
                        t.nodes[f].parent = None;
                        ap_leaf[i_lvl] = None;
                    }
                }
                i_lvl += 1;
            }
            if pn.is_some() {
                return Err(Bal::TooBig);
            }
            // "If that was the last leaf node, break out of the loop"
            let Some(pp) = p_parent else { break };
            // "Set $p to point to the next leaf in the tree of eType nodes"
            p = t.nodes[pp].right.unwrap();
            while t.nodes[p].e_type == e_type {
                p = t.nodes[p].left.unwrap();
            }
            // "Remove pParent from the original tree."
            let pr = t.nodes[pp].right.unwrap();
            t.nodes[pr].parent = t.nodes[pp].parent;
            if let Some(ppp) = t.nodes[pp].parent {
                t.nodes[ppp].left = Some(pr);
            }
            // (C: pRoot = pParent->pRight when pParent is the root, fts3_expr.c:893; see above)
            // "Link pParent into the free node list."
            t.nodes[pp].parent = p_free;
            p_free = Some(pp);
        }
        let mut p: Option<usize> = None;
        for leaf in ap_leaf.iter().take(n_max_depth as usize) {
            if let Some(l) = *leaf {
                match p {
                    None => {
                        p = Some(l);
                        t.nodes[l].parent = None;
                    }
                    Some(cur) => {
                        let f = p_free.unwrap();
                        t.nodes[f].right = Some(cur);
                        t.nodes[f].left = Some(l);
                        t.nodes[l].parent = Some(f);
                        t.nodes[cur].parent = Some(f);
                        p = Some(f);
                        p_free = t.nodes[f].parent;
                        t.nodes[f].parent = None;
                    }
                }
            }
        }
        p_root = p;
    } else if e_type == FTSQUERY_NOT {
        let l = t.nodes[root].left.unwrap();
        let r = t.nodes[root].right.unwrap();
        t.nodes[root].left = None;
        t.nodes[root].right = None;
        t.nodes[l].parent = None;
        t.nodes[r].parent = None;
        let nl = expr_balance(t, l, n_max_depth - 1)?;
        let nr = expr_balance(t, r, n_max_depth - 1)?;
        t.nodes[root].left = Some(nl);
        t.nodes[nl].parent = Some(root);
        t.nodes[root].right = Some(nr);
        t.nodes[nr].parent = Some(root);
    }
    Ok(p_root.unwrap())
}
