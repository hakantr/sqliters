//! Query evaluation of FTS3 (`ext/fts3/fts3.c`: `fts3EvalStart`, `fts3EvalNextRow`,
//! `fts3EvalTestExpr`, `fts3EvalNext`). Phrases are loaded whole (`fts3EvalPhraseLoad`: the
//! non-incremental path of `fts3EvalPhraseStart`); the deferred-token optimization of FTS4
//! (`fts3EvalSelectDeferred`, `sqlite3Fts3DeferToken`) is ported.
#![forbid(unsafe_code)]

use sqliters_types::{Result, VTabHostContext};

use super::expr::*;
use super::segment::*;
use super::table::*;
use super::util::*;

/// `fts3TermSegReaderCursor` (fts3.c:1839)
fn term_seg_reader_cursor(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    langid: i32,
    term: &[u8],
    is_prefix: bool,
) -> Result<MultiSegReader> {
    let mut csr = MultiSegReader::default();
    let mut found = false;
    if is_prefix {
        for i in 1..tab.n_index() {
            if tab.indexes[i].n_prefix as usize == term.len() {
                found = true;
                seg_reader_cursor(tab, ctx, langid, i, FTS3_SEGCURSOR_ALL, Some(term), false, false, &mut csr)?;
                csr.b_lookup = true;
                break;
            }
        }
        if !found {
            for i in 1..tab.n_index() {
                if tab.indexes[i].n_prefix as usize == term.len() + 1 {
                    found = true;
                    seg_reader_cursor(tab, ctx, langid, i, FTS3_SEGCURSOR_ALL, Some(term), true, false, &mut csr)?;
                    // fts3SegReaderCursorAddZero
                    seg_reader_cursor(tab, ctx, langid, 0, FTS3_SEGCURSOR_ALL, Some(term), false, false, &mut csr)?;
                    break;
                }
            }
        }
    }
    if !found {
        seg_reader_cursor(tab, ctx, langid, 0, FTS3_SEGCURSOR_ALL, Some(term), is_prefix, false, &mut csr)?;
        csr.b_lookup = !is_prefix;
    }
    Ok(csr)
}

/// `fts3TermSelectMerge` / `fts3TermSelectFinishMerge` (fts3.c:1654-1730)
struct TermSelect {
    out: [Option<Vec<u8>>; 16],
}

impl TermSelect {
    fn merge(&mut self, desc: bool, doclist: &[u8]) -> Result<()> {
        if self.out[0].is_none() {
            self.out[0] = Some(doclist.to_vec());
            return Ok(());
        }
        let mut merge = doclist.to_vec();
        for i_out in 0..16 {
            match self.out[i_out].take() {
                None => {
                    self.out[i_out] = Some(merge);
                    return Ok(());
                }
                Some(existing) => {
                    merge = doclist_or_merge(desc, &merge, &existing).map_err(|_| corrupt())?;
                    if i_out + 1 == 16 {
                        self.out[i_out] = Some(merge);
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    fn finish(&mut self, desc: bool) -> Result<Option<Vec<u8>>> {
        let mut acc: Option<Vec<u8>> = None;
        for i in 0..16 {
            if let Some(cur) = self.out[i].take() {
                acc = Some(match acc {
                    None => cur,
                    Some(a) => doclist_or_merge(desc, &cur, &a).map_err(|_| corrupt())?,
                });
            }
        }
        Ok(acc)
    }
}

/// `fts3TermSelect` (fts3.c:1891)
fn term_select(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    mut csr: MultiSegReader,
    tok: &PhraseToken,
    i_column: i32,
) -> Result<Option<Vec<u8>>> {
    let flags = FTS3_SEGMENT_IGNORE_EMPTY
        | FTS3_SEGMENT_REQUIRE_POS
        | if tok.is_prefix { FTS3_SEGMENT_PREFIX } else { 0 }
        | if tok.b_first { FTS3_SEGMENT_FIRST } else { 0 }
        | if (i_column as usize) < tab.az_column.len() { FTS3_SEGMENT_COLUMN_FILTER } else { 0 };
    let filter = SegFilter { z_term: Some(tok.z.clone()), flags, i_col: i_column };
    seg_reader_start_filter(tab, ctx, &mut csr, filter)?;
    let mut tsc = TermSelect { out: Default::default() };
    let desc = tab.b_desc_idx;
    while seg_reader_step(tab, ctx, &mut csr)? {
        let dl = std::mem::take(&mut csr.a_doclist);
        tsc.merge(desc, &dl)?;
    }
    tsc.finish(desc)
}

/// `fts3EvalPhraseMergeToken` (fts3.c:2650)
fn eval_phrase_merge_token(desc_idx: bool, p: &mut Phrase, i_token: i32, list: Option<Vec<u8>>) -> Result<()> {
    match list {
        None => p.doclist.a_all = None,
        Some(list) => {
            if p.i_doclist_token < 0 {
                p.doclist.a_all = Some(list);
            } else if p.doclist.a_all.is_none() {
                // free(pList)
            } else {
                let (left, mut right, n_diff);
                if p.i_doclist_token < i_token {
                    left = p.doclist.a_all.take().unwrap();
                    right = list;
                    n_diff = i_token - p.i_doclist_token;
                } else {
                    right = p.doclist.a_all.take().unwrap();
                    left = list;
                    n_diff = p.i_doclist_token - i_token;
                }
                doclist_phrase_merge(desc_idx, n_diff, &left, &mut right).map_err(|()| corrupt())?;
                p.doclist.a_all = Some(right);
            }
        }
    }
    if i_token > p.i_doclist_token {
        p.i_doclist_token = i_token;
    }
    Ok(())
}

/// `fts3EvalPhraseLoad` (fts3.c:4442) for the phrase of node `idx`: the tokens that still have a
/// segment reader (`pSegcsr`) are loaded; deferred tokens have none.
fn eval_phrase_load(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    tree: &mut ExprTree,
    idx: usize,
    readers: &mut [Option<MultiSegReader>],
) -> Result<()> {
    let n_tok = tree.nodes[idx].phrase.as_ref().unwrap().tokens.len();
    for i_token in 0..n_tok {
        let Some(csr) = readers[i_token].take() else { continue };
        let (tok, i_col) = {
            let p = tree.nodes[idx].phrase.as_ref().unwrap();
            (p.tokens[i_token].clone(), p.i_column)
        };
        let this = term_select(tab, ctx, csr, &tok, i_col)?;
        let desc_idx = tab.b_desc_idx;
        eval_phrase_merge_token(desc_idx, tree.nodes[idx].phrase.as_mut().unwrap(), i_token as i32, this)?;
    }
    Ok(())
}

/// How many bytes after a position list stay visible in `Phrase::poslist` (C's pointer
/// into the doclist buffer lets a reader run on past the 0x00 terminator).
pub(crate) const POSLIST_TAIL: usize = 64;

/// `FTS3_BUFFER_PADDING` (fts3Int.h)
const FTS3_BUFFER_PADDING: usize = 8;

/// `MAX_INCR_PHRASE_TOKENS` (fts3Int.h)
const MAX_INCR_PHRASE_TOKENS: usize = 4;

/// `fts3EvalPhraseStart` (fts3.c:4599): decides whether the doclists of the phrase of node
/// `idx` are read incrementally (the readers move into the tokens' `segcsr`) or loaded whole.
/// `readers` are the phrase's token readers (`pSegcsr`); `b_desc` is `pCsr->bDesc`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_phrase_start(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    tree: &mut ExprTree,
    idx: usize,
    b_desc: bool,
    b_opt_ok: bool,
    readers: &mut [Option<MultiSegReader>],
) -> Result<()> {
    let (n_tok, i_column) = {
        let p = tree.nodes[idx].phrase.as_ref().unwrap();
        (p.tokens.len(), p.i_column)
    };
    let mut incr_ok = b_opt_ok
        && b_desc == tab.b_desc_idx
        && n_tok <= MAX_INCR_PHRASE_TOKENS
        && n_tok > 0
        && !tab.b_no_incr_doclist;
    let mut have_incr = false;
    {
        let p = tree.nodes[idx].phrase.as_ref().unwrap();
        let mut i = 0;
        while incr_ok && i < n_tok {
            let reader = readers[i].as_ref();
            if p.tokens[i].b_first || reader.is_some_and(|c| !c.b_lookup) {
                incr_ok = false;
            }
            if reader.is_some() {
                have_incr = true;
            }
            i += 1;
        }
    }
    if incr_ok && have_incr {
        // Use the incremental approach.
        let i_col = if i_column as usize >= tab.az_column.len() { -1 } else { i_column };
        let mut res = Ok(());
        for i_token in 0..n_tok {
            if let Some(mut csr) = readers[i_token].take() {
                if res.is_ok() {
                    let z = tree.nodes[idx].phrase.as_ref().unwrap().tokens[i_token].z.clone();
                    res = msr_incr_start(tab, ctx, &mut csr, i_col, &z);
                }
                tree.nodes[idx].phrase.as_mut().unwrap().tokens[i_token].segcsr = Some(Box::new(csr));
            }
        }
        tree.nodes[idx].phrase.as_mut().unwrap().b_incr = true;
        res
    } else {
        // Load the full doclist for the phrase into memory.
        tree.nodes[idx].phrase.as_mut().unwrap().b_incr = false;
        eval_phrase_load(tab, ctx, tree, idx, readers)
    }
}

/// The part of `fts3EvalRestart` (fts3.c:5876) for a phrase that reads incrementally: restart
/// every token reader, then `fts3EvalPhraseStart(pCsr, 0, pPhrase)`.
pub(crate) fn eval_restart_incr(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    tree: &mut ExprTree,
    idx: usize,
    b_desc: bool,
) -> Result<()> {
    let mut readers: Vec<Option<MultiSegReader>> = Vec::new();
    for tok in tree.nodes[idx].phrase.as_mut().unwrap().tokens.iter_mut() {
        if let Some(mut csr) = tok.segcsr.take() {
            msr_incr_restart(&mut csr);
            readers.push(Some(*csr));
        } else {
            readers.push(None);
        }
    }
    eval_phrase_start(tab, ctx, tree, idx, b_desc, false, &mut readers)
}

/// `Fts3TokenAndCost` (fts3.c:5041)
struct TokenAndCost {
    node: usize,
    i_token: usize,
    p_root: Option<usize>,
    n_ovfl: i32,
    i_col: i32,
    /// `pToken` is not yet NULL
    live: bool,
}

/// `sqlite3Fts3MsrOvfl` (fts3_write.c:1584): calls `sqlite3Fts3ReadBlock(p, jj, 0, &nBlob, 0)`
/// so only the blob length is inspected via `sqlite3_blob_bytes()` without reading overflow pages.
fn msr_ovfl(tab: &mut Fts3Table, ctx: &mut dyn VTabHostContext, msr: &MultiSegReader) -> Result<i32> {
    let pgsz = tab.n_pgsz as i64;
    let mut n_ovfl = 0i64;
    let mut blob = None;
    let mut res = Ok(());
    'outer: for seg in &msr.segs {
        if !seg.is_pending() && !seg.root_only {
            for jj in seg.i_start_block..=seg.i_leaf_end_block {
                match tab.read_block_len(ctx, &mut blob, jj) {
                    Ok(len) => {
                        let n_blob = len as i64;
                        if n_blob + 35 > pgsz {
                            n_ovfl += (n_blob + 34) / pgsz;
                        }
                    }
                    Err(e) => {
                        res = Err(e);
                        break 'outer;
                    }
                }
            }
        }
    }
    if let Some(b) = blob {
        let _ = ctx.blob_close(b);
    }
    res?;
    Ok(n_ovfl as i32)
}

/// `fts3EvalTokenCosts` (fts3.c:5061)
#[allow(clippy::too_many_arguments)]
fn eval_token_costs(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    tree: &ExprTree,
    readers: &[Vec<Option<MultiSegReader>>],
    p_root: Option<usize>,
    e: usize,
    tc: &mut Vec<TokenAndCost>,
    ors: &mut Vec<usize>,
) -> Result<()> {
    let n = &tree.nodes[e];
    if n.e_type == FTSQUERY_PHRASE {
        let ph = n.phrase.as_ref().unwrap();
        for i in 0..ph.tokens.len() {
            let n_ovfl = msr_ovfl(tab, ctx, readers[e][i].as_ref().unwrap())?;
            tc.push(TokenAndCost { node: e, i_token: i, p_root, n_ovfl, i_col: ph.i_column, live: true });
        }
    } else if n.e_type != FTSQUERY_NOT {
        let (l, r) = (n.left.unwrap(), n.right.unwrap());
        let mut root = p_root;
        if n.e_type == FTSQUERY_OR {
            root = Some(l);
            ors.push(l);
        }
        eval_token_costs(tab, ctx, tree, readers, root, l, tc, ors)?;
        if n.e_type == FTSQUERY_OR {
            root = Some(r);
            ors.push(r);
        }
        eval_token_costs(tab, ctx, tree, readers, root, r, tc, ors)?;
    }
    Ok(())
}

/// `fts3EvalAverageDocsize` (fts3.c:5127)
fn eval_average_docsize(tab: &mut Fts3Table, ctx: &mut dyn VTabHostContext, tree: &mut ExprTree) -> Result<i32> {
    if tree.n_row_avg == 0 {
        let a = super::aux::select_doctotal(tab, ctx)?;
        let end = a.len();
        let mut n_doc = 0i64;
        let mut n_byte = 0i64;
        let mut p = 0usize;
        if !a.is_empty() {
            let (v, n) = super::aux::varint_bounded(&a, p, end);
            n_doc = v;
            p += n;
            while p < end {
                let (v, n) = super::aux::varint_bounded(&a, p, end);
                n_byte = v;
                p += n;
            }
        }
        // fts3.c:5146 (C d0c118d): non-positive totals are corruption (a corrupt %_stat
        // record may hold negative varints), and the average is computed in u64.
        if n_doc <= 0 || n_byte <= 0 {
            return Err(corrupt());
        }
        tree.n_doc = n_doc;
        let pgsz = tab.n_pgsz as u64;
        let avg = (n_byte as u64 / n_doc as u64).wrapping_add(pgsz) / pgsz;
        let avg = avg as i32;
        if avg <= 0 {
            return Err(corrupt());
        }
        tree.n_row_avg = avg;
    }
    Ok(tree.n_row_avg)
}

/// `fts3DoclistCountDocids` (fts3.c:3288)
fn doclist_count_docids(a: &[u8]) -> i32 {
    let mut n = 0;
    let mut p = 0usize;
    while p < a.len() {
        n += 1;
        while p < a.len() && a[p] & 0x80 != 0 {
            p += 1;
        }
        p += 1;
        poslist_copy(None, a, &mut p);
    }
    n
}

/// `fts3EvalSelectDeferred` (fts3.c:5170) with `sqlite3Fts3DeferToken` (fts3_write.c:5649)
fn eval_select_deferred(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    tree: &mut ExprTree,
    readers: &mut [Vec<Option<MultiSegReader>>],
    p_root: Option<usize>,
    tc: &mut [TokenAndCost],
) -> Result<()> {
    // Tokens are never deferred for content=xxx tables.
    if tab.content_tbl.is_some() {
        return Ok(());
    }
    let mut n_ovfl = 0i32;
    let mut n_token = 0usize;
    for t in tc.iter() {
        if t.p_root == p_root {
            n_ovfl += t.n_ovfl;
            n_token += 1;
        }
    }
    if n_ovfl == 0 || n_token < 2 {
        return Ok(());
    }
    let n_doc_size = eval_average_docsize(tab, ctx, tree)?;
    let mut n_min_est = 0i32;
    let mut n_load4 = 1i32;
    for ii in 0..n_token {
        // the cheapest remaining token
        let mut pi: Option<usize> = None;
        for (i, t) in tc.iter().enumerate() {
            if t.live && t.p_root == p_root && pi.is_none_or(|q| t.n_ovfl < tc[q].n_ovfl) {
                pi = Some(i);
            }
        }
        let pi = pi.unwrap();
        let (node, i_token, t_ovfl, i_col) = (tc[pi].node, tc[pi].i_token, tc[pi].n_ovfl, tc[pi].i_col);
        if ii > 0
            && t_ovfl as i64
                >= ((n_min_est as i64 + (n_load4 / 4) as i64 - 1) / (n_load4 / 4) as i64) * n_doc_size as i64
        {
            let id = tree.deferred.len();
            tree.deferred.push(DeferredToken { node, tok: i_token, i_col, list: None });
            tree.nodes[node].phrase.as_mut().unwrap().tokens[i_token].deferred = Some(id);
            readers[node][i_token] = None;
        } else {
            if ii < 12 {
                n_load4 = n_load4.wrapping_mul(4);
            }
            let n_tokens_in_phrase = tree.nodes[node].phrase.as_ref().unwrap().tokens.len();
            if ii == 0 || (n_tokens_in_phrase > 1 && ii != n_token - 1) {
                let csr = readers[node][i_token].take().unwrap();
                let tok = tree.nodes[node].phrase.as_ref().unwrap().tokens[i_token].clone();
                let list = term_select(tab, ctx, csr, &tok, i_col)?;
                let desc_idx = tab.b_desc_idx;
                eval_phrase_merge_token(desc_idx, tree.nodes[node].phrase.as_mut().unwrap(), i_token as i32, list)?;
                let all = tree.nodes[node].phrase.as_ref().unwrap().doclist.a_all.as_deref().unwrap_or(&[]);
                let n_count = doclist_count_docids(all);
                if ii == 0 || n_count < n_min_est {
                    n_min_est = n_count;
                }
            }
        }
        tc[pi].live = false;
    }
    Ok(())
}

/// The `bDeferred` part of `fts3EvalStartReaders` (fts3.c:4996)
fn eval_mark_deferred(tree: &mut ExprTree, e: usize) {
    if tree.nodes[e].e_type == FTSQUERY_PHRASE {
        let ph = tree.nodes[e].phrase.as_ref().unwrap();
        if !ph.tokens.is_empty() {
            tree.nodes[e].b_deferred = ph.tokens.iter().all(|t| t.deferred.is_some());
        }
    } else {
        let (l, r) = (tree.nodes[e].left.unwrap(), tree.nodes[e].right.unwrap());
        eval_mark_deferred(tree, l);
        eval_mark_deferred(tree, r);
        tree.nodes[e].b_deferred = tree.nodes[l].b_deferred && tree.nodes[r].b_deferred;
    }
}

/// `fts3EvalStart` (fts3.c:5301)
pub(crate) fn eval_start(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    langid: i32,
    b_desc: bool,
    tree: &mut ExprTree,
) -> Result<()> {
    // fts3EvalAllocateReaders
    let mut readers: Vec<Vec<Option<MultiSegReader>>> = Vec::with_capacity(tree.nodes.len());
    let mut n_token = 0usize;
    for idx in 0..tree.nodes.len() {
        let mut v = Vec::new();
        if tree.nodes[idx].e_type == FTSQUERY_PHRASE {
            let toks = tree.nodes[idx].phrase.as_ref().unwrap().tokens.clone();
            n_token += toks.len();
            for t in &toks {
                v.push(Some(term_seg_reader_cursor(tab, ctx, langid, &t.z, t.is_prefix)?));
            }
            tree.nodes[idx].phrase.as_mut().unwrap().i_doclist_token = -1;
        }
        readers.push(v);
    }
    // Determine which, if any, tokens in the expression should be deferred.
    if n_token > 1 && tab.b_fts4 {
        let mut tc: Vec<TokenAndCost> = Vec::new();
        let mut ors: Vec<usize> = Vec::new();
        let root = tree.root.unwrap();
        eval_token_costs(tab, ctx, tree, &readers, None, root, &mut tc, &mut ors)?;
        eval_select_deferred(tab, ctx, tree, &mut readers, None, &mut tc)?;
        for o in ors {
            eval_select_deferred(tab, ctx, tree, &mut readers, Some(o), &mut tc)?;
        }
    }
    if let Some(root) = tree.root {
        eval_mark_deferred(tree, root);
    }
    for idx in 0..tree.nodes.len() {
        if tree.nodes[idx].e_type == FTSQUERY_PHRASE {
            eval_phrase_start(tab, ctx, tree, idx, b_desc, true, &mut readers[idx])?;
        }
    }
    Ok(())
}

/// The cursor-side state `fts3EvalNextRow` and friends need.
pub(crate) struct Eval {
    /// `pCsr->bDesc`
    pub b_desc: bool,
    /// `pTab->bDescIdx`
    pub b_desc_idx: bool,
}

/// `TokenDoclist` (fts3.c:4796)
#[derive(Default, Clone)]
struct TokenDoclist {
    b_ignore: bool,
    i_docid: i64,
    list: Vec<u8>,
    n_list: usize,
}

fn docid_cmp(desc: bool, i1: i64, i2: i64) -> i32 {
    let c = if i1 > i2 { 1 } else if i1 == i2 { 0 } else { -1 };
    if desc { -c } else { c }
}

impl Eval {
    /// `fts3EvalDlPhraseNext` (fts3.c:2926)
    fn dl_phrase_next(&self, dl: &mut Doclist, poslist: &mut Vec<u8>) -> bool {
        let Some(all) = dl.a_all.as_ref() else { return true };
        let iter = dl.next_docid.unwrap_or(0);
        if iter >= all.len() {
            return true;
        }
        let (delta, n) = get_varint(all, iter);
        if !self.b_desc_idx || dl.next_docid.is_none() {
            dl.i_docid = dl.i_docid.wrapping_add(delta);
        } else {
            dl.i_docid = dl.i_docid.wrapping_sub(delta);
        }
        let list_start = iter + n;
        let mut it = list_start;
        poslist_copy(None, all, &mut it);
        poslist.clear();
        // the list as the doclist buffer holds it: a corrupt column header can make a reader
        // run on into the bytes that follow (C reads the buffer itself)
        poslist.extend_from_slice(&all[list_start..(it + POSLIST_TAIL).min(all.len())]);
        dl.n_list = it - list_start;
        let mut pe = it;
        while pe < all.len() && all[pe] == 0 {
            pe += 1;
        }
        dl.next_docid = Some(pe);
        false
    }

    /// `incrPhraseTokenNext` (fts3.c:4825)
    fn incr_phrase_token_next(&self, p: &mut Phrase, i_token: usize, a: &mut TokenDoclist, eof: &mut bool) {
        if p.i_doclist_token == i_token as i32 {
            let mut dl = std::mem::take(&mut p.doclist);
            let mut list = Vec::new();
            *eof = self.dl_phrase_next(&mut dl, &mut list);
            a.n_list = dl.n_list;
            a.i_docid = dl.i_docid;
            a.list = list;
            p.doclist = dl;
        } else if let Some(csr) = p.tokens[i_token].segcsr.as_mut() {
            match msr_incr_next(self.b_desc_idx, csr) {
                Some(e) => {
                    a.i_docid = e.i_docid;
                    a.list = e.list;
                    a.n_list = e.n_list;
                }
                None => {
                    a.list = Vec::new();
                    *eof = true;
                }
            }
        } else {
            a.b_ignore = true;
        }
    }

    /// `fts3EvalIncrPhraseNext` (fts3.c:4865). Returns `bEof`.
    fn incr_phrase_next(&self, p: &mut Phrase) -> Result<bool> {
        let n_token = p.tokens.len();
        let mut b_eof = false;
        if n_token == 1 {
            match p.tokens[0].segcsr.as_mut().and_then(|c| msr_incr_next(self.b_desc_idx, c)) {
                Some(e) => {
                    p.doclist.i_docid = e.i_docid;
                    p.poslist = e.list;
                    p.doclist.n_list = e.n_list;
                    p.poslist_src = e.src;
                }
                None => {
                    p.poslist.clear();
                    p.poslist_src = None;
                    b_eof = true;
                }
            }
            return Ok(b_eof);
        }
        let mut a: Vec<TokenDoclist> = vec![TokenDoclist::default(); n_token];
        while !b_eof {
            let mut b_max_set = false;
            let mut i_max = 0i64;
            // Advance the iterator for each token in the phrase once.
            let mut i = 0;
            while i < n_token && !b_eof {
                let mut ai = std::mem::take(&mut a[i]);
                self.incr_phrase_token_next(p, i, &mut ai, &mut b_eof);
                if !ai.b_ignore && (!b_max_set || docid_cmp(self.b_desc, i_max, ai.i_docid) < 0) {
                    i_max = ai.i_docid;
                    b_max_set = true;
                }
                a[i] = ai;
                i += 1;
            }
            // Keep advancing iterators until they all point to the same document
            let mut i = 0;
            while i < n_token {
                while !b_eof && !a[i].b_ignore && docid_cmp(self.b_desc, a[i].i_docid, i_max) < 0 {
                    let mut ai = std::mem::take(&mut a[i]);
                    self.incr_phrase_token_next(p, i, &mut ai, &mut b_eof);
                    a[i] = ai;
                    if docid_cmp(self.b_desc, a[i].i_docid, i_max) > 0 {
                        i_max = a[i].i_docid;
                        i = 0;
                    }
                }
                i += 1;
            }
            // Check if the current entries really are a phrase match
            if !b_eof {
                let last = &a[n_token - 1];
                let n_byte = last.n_list;
                let mut a_doclist: Vec<u8> = last.list.iter().copied().take(n_byte + 1).collect();
                a_doclist.resize(n_byte + 1, 0);
                a_doclist.resize(n_byte + 1 + FTS3_BUFFER_PADDING, 0);
                let mut n_list = 0usize;
                let mut i = 0;
                while i < n_token - 1 {
                    if !a[i].b_ignore {
                        let n_dist = (n_token - 1 - i) as i32;
                        let (mut p1, mut p2) = (0usize, 0usize);
                        let mut out = Vec::new();
                        let right = a_doclist.clone();
                        let res = poslist_phrase_merge(
                            &mut out,
                            n_byte + 1,
                            n_dist,
                            false,
                            true,
                            &a[i].list,
                            &mut p1,
                            &right,
                            &mut p2,
                        )
                        .map_err(|()| corrupt())?;
                        if !res {
                            break;
                        }
                        // the output overwrites the start of the buffer (pOut == aDoclist)
                        n_list = out.len();
                        if a_doclist.len() < out.len() {
                            a_doclist.resize(out.len(), 0);
                        }
                        a_doclist[..out.len()].copy_from_slice(&out);
                    }
                    i += 1;
                }
                if i == n_token - 1 {
                    p.doclist.i_docid = i_max;
                    p.poslist_src = None;
                    p.poslist = a_doclist;
                    p.doclist.n_list = n_list;
                    break;
                }
            }
        }
        Ok(b_eof)
    }

    /// `fts3EvalPhraseNext` (fts3.c:4963). Returns `bEof`.
    fn phrase_next(&self, p: &mut Phrase) -> Result<bool> {
        let desc_differs = self.b_desc != self.b_desc_idx;
        if p.b_incr {
            self.incr_phrase_next(p)
        } else if desc_differs && p.doclist.a_all.as_ref().is_some_and(|a| !a.is_empty()) {
            let all = p.doclist.a_all.as_ref().unwrap();
            let mut it = p.doclist.next_docid;
            let mut eof = false;
            let mut n_list = 0i32;
            doclist_prev(self.b_desc_idx, all, &mut it, &mut p.doclist.i_docid, &mut n_list, &mut eof);
            p.doclist.next_docid = it;
            if !eof {
                let s = it.unwrap_or(0);
                let e = (s + n_list as usize + POSLIST_TAIL).min(all.len());
                p.poslist = all[s.min(all.len())..e].to_vec();
                p.doclist.n_list = n_list as usize;
            }
            Ok(eof)
        } else {
            let mut dl = std::mem::take(&mut p.doclist);
            let eof = self.dl_phrase_next(&mut dl, &mut p.poslist);
            p.doclist = dl;
            Ok(eof)
        }
    }

    /// `fts3EvalInvalidatePoslist` (fts3.c:3303)
    fn invalidate_poslist(p: &mut Phrase) {
        p.poslist.clear();
        p.has_list = false;
        p.doclist.n_list = 0;
    }

    /// The in-place edit of `fts3EvalNearTrim()`: a one-token incremental phrase's position
    /// list lives in the node of its segment reader, so the bytes are written back there
    /// (a later restart of the phrase reads the edited list).
    fn poke_phrase_list(phrase: &mut Phrase, bytes: &[u8]) {
        if phrase.b_incr
            && phrase.tokens.len() == 1
            && let Some((i_idx, off)) = phrase.poslist_src
            && let Some(csr) = phrase.tokens[0].segcsr.as_mut()
        {
            csr.poke_node(i_idx, off, bytes);
        }
    }

    /// `fts3EvalNearTrim` (fts3.c:5509, trunk d829805).
    fn near_trim(
        n_near: i32,
        max_tmp: usize,
        poslist: &mut Vec<u8>,
        n_token: &mut i32,
        phrase: &mut Phrase,
    ) -> Result<bool> {
        let n_param1 = n_near + phrase.tokens.len() as i32;
        let n_param2 = n_near + *n_token;
        let mut out: Vec<u8> = Vec::new();
        let mut p1 = 0usize;
        let mut p2 = 0usize;
        let pl = std::mem::take(poslist);
        let old_n_list = phrase.doclist.n_list;
        let res = poslist_near_merge(
            &mut out,
            max_tmp,
            n_param1,
            n_param2,
            &pl,
            &mut p1,
            &phrase.poslist,
            &mut p2,
        )
        .map_err(|()| corrupt())?;
        if res {
            // nNew = (pOut - pList) - 1 where the output starts at the phrase's own list
            let n_new = out.len().saturating_sub(1);
            out.truncate(n_new);
            // memset(&pList[nNew], 0, nList-nNew): the edit is made in the list's own memory
            let mut edited = out.clone();
            edited.resize(old_n_list.max(n_new), 0);
            Self::poke_phrase_list(phrase, &edited);
            phrase.poslist = out;
            phrase.doclist.n_list = n_new;
            *poslist = phrase.poslist.clone();
            *n_token = phrase.tokens.len() as i32;
        } else {
            *poslist = pl;
        }
        Ok(res)
    }

    /// `fts3EvalNextRow` (fts3.c:3342)
    pub(crate) fn next_row(&self, t: &mut ExprTree, e: usize) -> Result<()> {
        if t.nodes[e].b_eof {
            return Ok(());
        }
        t.nodes[e].b_start = true;
        match t.nodes[e].e_type {
            FTSQUERY_NEAR | FTSQUERY_AND => {
                let l = t.nodes[e].left.unwrap();
                let r = t.nodes[e].right.unwrap();
                if t.nodes[l].b_deferred {
                    // LHS is entirely deferred: assume it matches every row.
                    self.next_row(t, r)?;
                    t.nodes[e].i_docid = t.nodes[r].i_docid;
                    t.nodes[e].b_eof = t.nodes[r].b_eof;
                } else if t.nodes[r].b_deferred {
                    self.next_row(t, l)?;
                    t.nodes[e].i_docid = t.nodes[l].i_docid;
                    t.nodes[e].b_eof = t.nodes[l].b_eof;
                } else {
                self.next_row(t, l)?;
                self.next_row(t, r)?;
                while !t.nodes[l].b_eof && !t.nodes[r].b_eof {
                    let diff = docid_cmp(self.b_desc, t.nodes[l].i_docid, t.nodes[r].i_docid);
                    if diff == 0 {
                        break;
                    }
                    if diff < 0 {
                        self.next_row(t, l)?;
                    } else {
                        self.next_row(t, r)?;
                    }
                }
                t.nodes[e].i_docid = t.nodes[l].i_docid;
                t.nodes[e].b_eof = t.nodes[l].b_eof || t.nodes[r].b_eof;
                if t.nodes[e].e_type == FTSQUERY_NEAR && t.nodes[e].b_eof {
                    if t.nodes[r].phrase.as_ref().is_some_and(|p| p.doclist.a_all.is_some()) {
                        while !t.nodes[r].b_eof {
                            if let Some(p) = t.nodes[r].phrase.as_mut() {
                                p.poslist.iter_mut().for_each(|x| *x = 0);
                            }
                            self.next_row(t, r)?;
                        }
                    }
                    if t.nodes[l].phrase.as_ref().is_some_and(|p| p.doclist.a_all.is_some()) {
                        while !t.nodes[l].b_eof {
                            if let Some(p) = t.nodes[l].phrase.as_mut() {
                                p.poslist.iter_mut().for_each(|x| *x = 0);
                            }
                            self.next_row(t, l)?;
                        }
                    }
                    t.nodes[r].b_eof = true;
                    t.nodes[l].b_eof = true;
                }
                }
            }
            FTSQUERY_OR => {
                let l = t.nodes[e].left.unwrap();
                let r = t.nodes[e].right.unwrap();
                let mut cmp = docid_cmp(self.b_desc, t.nodes[l].i_docid, t.nodes[r].i_docid);
                if t.nodes[r].b_eof || (!t.nodes[l].b_eof && cmp < 0) {
                    self.next_row(t, l)?;
                } else if t.nodes[l].b_eof || cmp > 0 {
                    self.next_row(t, r)?;
                } else {
                    self.next_row(t, l)?;
                    self.next_row(t, r)?;
                }
                t.nodes[e].b_eof = t.nodes[l].b_eof && t.nodes[r].b_eof;
                cmp = docid_cmp(self.b_desc, t.nodes[l].i_docid, t.nodes[r].i_docid);
                if t.nodes[r].b_eof || (!t.nodes[l].b_eof && cmp < 0) {
                    t.nodes[e].i_docid = t.nodes[l].i_docid;
                } else {
                    t.nodes[e].i_docid = t.nodes[r].i_docid;
                }
            }
            FTSQUERY_NOT => {
                let l = t.nodes[e].left.unwrap();
                let r = t.nodes[e].right.unwrap();
                if !t.nodes[r].b_start {
                    self.next_row(t, r)?;
                }
                self.next_row(t, l)?;
                if !t.nodes[l].b_eof {
                    while !t.nodes[r].b_eof && docid_cmp(self.b_desc, t.nodes[l].i_docid, t.nodes[r].i_docid) > 0 {
                        self.next_row(t, r)?;
                    }
                }
                t.nodes[e].i_docid = t.nodes[l].i_docid;
                t.nodes[e].b_eof = t.nodes[l].b_eof;
            }
            _ => {
                let mut p = t.nodes[e].phrase.take().unwrap();
                Self::invalidate_poslist(&mut p);
                let eof = self.phrase_next(&mut p)?;
                p.has_list = !eof;
                t.nodes[e].b_eof = eof;
                t.nodes[e].i_docid = p.doclist.i_docid;
                t.nodes[e].phrase = Some(p);
            }
        }
        Ok(())
    }

    /// `fts3EvalNearTest` (fts3.c:5755, trunk d829805)
    fn near_test(&self, t: &mut ExprTree, e: usize) -> Result<bool> {
        let mut res = true;
        let is_near_root = t.nodes[e].e_type == FTSQUERY_NEAR
            && t.nodes[e].parent.is_none_or(|p| t.nodes[p].e_type != FTSQUERY_NEAR);
        if !is_near_root {
            return Ok(true);
        }
        // Compute nTmp (maximum poslist size across all phrases in the NEAR chain)
        let mut n_tmp = 0usize;
        let mut p = e;
        while let Some(l) = t.nodes[p].left {
            let r = t.nodes[p].right.unwrap();
            let sz = t.nodes[r].phrase.as_ref().map_or(0, |ph| ph.doclist.n_list);
            if sz > n_tmp {
                n_tmp = sz;
            }
            p = l;
        }
        let sz = t.nodes[p].phrase.as_ref().map_or(0, |ph| ph.doclist.n_list);
        if sz > n_tmp {
            n_tmp = sz;
        }
        let max_tmp = n_tmp * 2 + FTS3_VARINT_MAX;
        let mut aposlist = t.nodes[p].phrase.as_ref().unwrap().poslist.clone();
        let mut n_token = t.nodes[p].phrase.as_ref().unwrap().tokens.len() as i32;
        let mut q = t.nodes[p].parent;
        while res {
            let Some(qi) = q else { break };
            if t.nodes[qi].e_type != FTSQUERY_NEAR {
                break;
            }
            let n_near = t.nodes[qi].n_near;
            let rr = t.nodes[qi].right.unwrap();
            let mut phrase = t.nodes[rr].phrase.take().unwrap();
            let r = Self::near_trim(n_near, max_tmp, &mut aposlist, &mut n_token, &mut phrase);
            t.nodes[rr].phrase = Some(phrase);
            res = r?;
            q = t.nodes[qi].parent;
        }
        let er = t.nodes[e].right.unwrap();
        let mut aposlist = t.nodes[er].phrase.as_ref().unwrap().poslist.clone();
        let mut n_token = t.nodes[er].phrase.as_ref().unwrap().tokens.len() as i32;
        let mut p = t.nodes[e].left;
        while let Some(pi) = p {
            if !res {
                break;
            }
            let par = t.nodes[pi].parent.unwrap();
            let n_near = t.nodes[par].n_near;
            let node_with_phrase = if t.nodes[pi].e_type == FTSQUERY_NEAR { t.nodes[pi].right.unwrap() } else { pi };
            let mut phrase = t.nodes[node_with_phrase].phrase.take().unwrap();
            let r = Self::near_trim(n_near, max_tmp, &mut aposlist, &mut n_token, &mut phrase);
            t.nodes[node_with_phrase].phrase = Some(phrase);
            res = r?;
            p = t.nodes[pi].left;
        }
        Ok(res)
    }

    /// `fts3EvalDeferredPhrase` (fts3.c:4574, trunk d829805)
    fn deferred_phrase(t: &mut ExprTree, e: usize, i_prev_id: i64) -> Result<()> {
        let n_tok = t.nodes[e].phrase.as_ref().unwrap().tokens.len();
        let mut aposlist: Option<Vec<u8>> = None;
        let mut i_prev: i32 = -1;
        for i_token in 0..n_tok {
            let Some(d) = t.nodes[e].phrase.as_ref().unwrap().tokens[i_token].deferred else { continue };
            // sqlite3Fts3DeferredTokenList (fts3_write.c:5619)
            let list: Option<Vec<u8>> = t.deferred[d].list.as_ref().map(|pl| {
                let (_, skip) = get_varint(&pl.data, 0);
                pl.data[skip.min(pl.data.len())..].to_vec()
            });
            let Some(list) = list else {
                Self::invalidate_poslist(t.nodes[e].phrase.as_mut().unwrap());
                return Ok(());
            };
            match aposlist.take() {
                None => aposlist = Some(list),
                Some(prev) => {
                    let mut out = Vec::new();
                    let (mut p1, mut p2) = (0usize, 0usize);
                    let r = poslist_phrase_merge(
                        &mut out,
                        list.len(),
                        i_token as i32 - i_prev,
                        false,
                        true,
                        &prev,
                        &mut p1,
                        &list,
                        &mut p2,
                    );
                    if r.is_err() || out.is_empty() {
                        Self::invalidate_poslist(t.nodes[e].phrase.as_mut().unwrap());
                        return r.map(|_| ()).map_err(|()| corrupt());
                    }
                    aposlist = Some(out);
                }
            }
            i_prev = i_token as i32;
        }
        if i_prev >= 0 {
            let apos = aposlist.unwrap_or_default();
            let ph = t.nodes[e].phrase.as_mut().unwrap();
            let n_max_undeferred = ph.i_doclist_token;
            if n_max_undeferred < 0 {
                ph.doclist.n_list = apos.len();
                ph.poslist = apos;
                ph.doclist.i_docid = i_prev_id;
                ph.has_list = true;
            } else {
                let n_alloc = ph.doclist.n_list + apos.len() + 2;
                let (a1, a2, dist) = if n_max_undeferred > i_prev {
                    (apos, ph.poslist.clone(), n_max_undeferred - i_prev)
                } else {
                    (ph.poslist.clone(), apos, i_prev - n_max_undeferred)
                };
                let mut out = Vec::new();
                let (mut p1, mut p2) = (0usize, 0usize);
                let ok = poslist_phrase_merge(&mut out, n_alloc, dist, false, true, &a1, &mut p1, &a2, &mut p2)
                    .map_err(|()| corrupt())?;
                if ok {
                    ph.doclist.n_list = out.len();
                    ph.poslist = out;
                    ph.has_list = true;
                } else {
                    Self::invalidate_poslist(ph);
                }
            }
        }
        Ok(())
    }

    /// `fts3EvalTestExpr` (fts3.c:5754, trunk b9551f9 & d829805).
    pub(crate) fn test_expr(&self, t: &mut ExprTree, e: usize, i_prev_id: i64) -> Result<bool> {
        match t.nodes[e].e_type {
            FTSQUERY_NEAR | FTSQUERY_AND => {
                let l = t.nodes[e].left.unwrap();
                let r = t.nodes[e].right.unwrap();
                let hit = self.test_expr(t, l, i_prev_id)?
                    && self.test_expr(t, r, i_prev_id)?
                    && self.near_test(t, e)?;
                if !hit
                    && t.nodes[e].e_type == FTSQUERY_NEAR
                    && t.nodes[e].parent.is_none_or(|p| t.nodes[p].e_type != FTSQUERY_NEAR)
                {
                    let mut p = e;
                    while t.nodes[p].phrase.is_none() {
                        let pr = t.nodes[p].right.unwrap();
                        if t.nodes[pr].i_docid == i_prev_id {
                            if let Some(ph) = t.nodes[pr].phrase.as_mut() {
                                Self::invalidate_poslist(ph);
                            }
                        }
                        p = t.nodes[p].left.unwrap();
                    }
                    if t.nodes[p].i_docid == i_prev_id {
                        if let Some(ph) = t.nodes[p].phrase.as_mut() {
                            Self::invalidate_poslist(ph);
                        }
                    }
                }
                Ok(hit)
            }
            FTSQUERY_OR => {
                let l = t.nodes[e].left.unwrap();
                let r = t.nodes[e].right.unwrap();
                let h1 = self.test_expr(t, l, i_prev_id)?;
                let h2 = self.test_expr(t, r, i_prev_id)?;
                Ok(h1 || h2)
            }
            FTSQUERY_NOT => {
                let l = t.nodes[e].left.unwrap();
                let r = t.nodes[e].right.unwrap();
                Ok(self.test_expr(t, l, i_prev_id)? && !self.test_expr(t, r, i_prev_id)?)
            }
            _ => {
                // fts3.c:5757 (trunk b9551f9): require !b_eof before matching i_docid.
                if !t.deferred.is_empty()
                    && (t.nodes[e].b_deferred
                        || (!t.nodes[e].b_eof
                            && t.nodes[e].i_docid == i_prev_id
                            && t.nodes[e].phrase.as_ref().is_some_and(|p| p.has_list)))
                {
                    // fts3EvalDeferredPhrase
                    if t.nodes[e].b_deferred {
                        Self::invalidate_poslist(t.nodes[e].phrase.as_mut().unwrap());
                    }
                    Self::deferred_phrase(t, e, i_prev_id)?;
                    t.nodes[e].i_docid = i_prev_id;
                    return Ok(t.nodes[e].phrase.as_ref().unwrap().has_list);
                }
                let n = &t.nodes[e];
                Ok(!n.b_eof
                    && n.i_docid == i_prev_id
                    && n.phrase.as_ref().is_some_and(|p| p.doclist.n_list > 0 && p.has_list))
            }
        }
    }
}
