//! Query evaluation of FTS3 (`ext/fts3/fts3.c`: `fts3EvalStart`, `fts3EvalNextRow`,
//! `fts3EvalTestExpr`, `fts3EvalNext`). Phrases are loaded whole (`fts3EvalPhraseLoad`: the
//! non-incremental path of `fts3EvalPhraseStart`); the deferred-token optimization of FTS4
//! (`fts3EvalSelectDeferred`) is not ported.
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
fn eval_phrase_merge_token(desc_idx: bool, p: &mut Phrase, i_token: i32, list: Option<Vec<u8>>) {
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
                doclist_phrase_merge(desc_idx, n_diff, &left, &mut right);
                p.doclist.a_all = Some(right);
            }
        }
    }
    if i_token > p.i_doclist_token {
        p.i_doclist_token = i_token;
    }
}

/// `fts3EvalPhraseLoad` (fts3.c:2700) for the phrase of node `idx`.
fn eval_phrase_load(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    langid: i32,
    tree: &mut ExprTree,
    idx: usize,
) -> Result<()> {
    let n_tok = tree.nodes[idx].phrase.as_ref().unwrap().tokens.len();
    tree.nodes[idx].phrase.as_mut().unwrap().i_doclist_token = -1;
    for i_token in 0..n_tok {
        let (tok, i_col) = {
            let p = tree.nodes[idx].phrase.as_ref().unwrap();
            (p.tokens[i_token].clone(), p.i_column)
        };
        let csr = term_seg_reader_cursor(tab, ctx, langid, &tok.z, tok.is_prefix)?;
        let this = term_select(tab, ctx, csr, &tok, i_col)?;
        let desc_idx = tab.b_desc_idx;
        eval_phrase_merge_token(desc_idx, tree.nodes[idx].phrase.as_mut().unwrap(), i_token as i32, this);
    }
    Ok(())
}

/// `fts3EvalStart` (fts3.c:3267)
pub(crate) fn eval_start(
    tab: &mut Fts3Table,
    ctx: &mut dyn VTabHostContext,
    langid: i32,
    tree: &mut ExprTree,
) -> Result<()> {
    for idx in 0..tree.nodes.len() {
        if tree.nodes[idx].e_type == FTSQUERY_PHRASE {
            eval_phrase_load(tab, ctx, langid, tree, idx)?;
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
        poslist.extend_from_slice(&all[list_start..it.min(all.len())]);
        dl.n_list = it - list_start;
        let mut pe = it;
        while pe < all.len() && all[pe] == 0 {
            pe += 1;
        }
        dl.next_docid = Some(pe);
        false
    }

    /// `fts3EvalPhraseNext` (fts3.c:3073) for the non-incremental case. Returns `bEof`.
    fn phrase_next(&self, p: &mut Phrase) -> bool {
        let desc_differs = self.b_desc != self.b_desc_idx;
        if desc_differs && p.doclist.a_all.as_ref().is_some_and(|a| !a.is_empty()) {
            let all = p.doclist.a_all.as_ref().unwrap();
            let mut it = p.doclist.next_docid;
            let mut eof = false;
            let mut n_list = 0i32;
            doclist_prev(self.b_desc_idx, all, &mut it, &mut p.doclist.i_docid, &mut n_list, &mut eof);
            p.doclist.next_docid = it;
            if !eof {
                let s = it.unwrap_or(0);
                let e = (s + n_list as usize).min(all.len());
                p.poslist = all[s.min(all.len())..e].to_vec();
                p.doclist.n_list = n_list as usize;
            }
            eof
        } else {
            let mut dl = std::mem::take(&mut p.doclist);
            let eof = self.dl_phrase_next(&mut dl, &mut p.poslist);
            p.doclist = dl;
            eof
        }
    }

    /// `fts3EvalInvalidatePoslist` (fts3.c:3303)
    fn invalidate_poslist(p: &mut Phrase) {
        p.poslist.clear();
        p.has_list = false;
        p.doclist.n_list = 0;
    }

    /// `fts3EvalNearTrim` (fts3.c:3311). `poslist` is `*paPoslist`, `n_token` is `*pnToken`.
    fn near_trim(n_near: i32, poslist: &mut Vec<u8>, n_token: &mut i32, phrase: &mut Phrase) -> bool {
        let n_param1 = n_near + phrase.tokens.len() as i32;
        let n_param2 = n_near + *n_token;
        let mut out: Vec<u8> = Vec::new();
        let mut p1 = 0usize;
        let mut p2 = 0usize;
        let pl = std::mem::take(poslist);
        let res = poslist_near_merge(&mut out, n_param1, n_param2, &pl, &mut p1, &phrase.poslist, &mut p2);
        if res {
            // nNew = (pOut - pList) - 1 where the output starts at the phrase's own list
            let n_new = out.len().saturating_sub(1);
            out.truncate(n_new);
            phrase.poslist = out;
            phrase.doclist.n_list = n_new;
            *poslist = phrase.poslist.clone();
            *n_token = phrase.tokens.len() as i32;
        } else {
            *poslist = pl;
        }
        res
    }

    /// `fts3EvalNextRow` (fts3.c:3342)
    pub(crate) fn next_row(&self, t: &mut ExprTree, e: usize) {
        if t.nodes[e].b_eof {
            return;
        }
        t.nodes[e].b_start = true;
        match t.nodes[e].e_type {
            FTSQUERY_NEAR | FTSQUERY_AND => {
                let l = t.nodes[e].left.unwrap();
                let r = t.nodes[e].right.unwrap();
                self.next_row(t, l);
                self.next_row(t, r);
                while !t.nodes[l].b_eof && !t.nodes[r].b_eof {
                    let diff = docid_cmp(self.b_desc, t.nodes[l].i_docid, t.nodes[r].i_docid);
                    if diff == 0 {
                        break;
                    }
                    if diff < 0 {
                        self.next_row(t, l);
                    } else {
                        self.next_row(t, r);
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
                            self.next_row(t, r);
                        }
                    }
                    if t.nodes[l].phrase.as_ref().is_some_and(|p| p.doclist.a_all.is_some()) {
                        while !t.nodes[l].b_eof {
                            if let Some(p) = t.nodes[l].phrase.as_mut() {
                                p.poslist.iter_mut().for_each(|x| *x = 0);
                            }
                            self.next_row(t, l);
                        }
                    }
                    t.nodes[r].b_eof = true;
                    t.nodes[l].b_eof = true;
                }
            }
            FTSQUERY_OR => {
                let l = t.nodes[e].left.unwrap();
                let r = t.nodes[e].right.unwrap();
                let mut cmp = docid_cmp(self.b_desc, t.nodes[l].i_docid, t.nodes[r].i_docid);
                if t.nodes[r].b_eof || (!t.nodes[l].b_eof && cmp < 0) {
                    self.next_row(t, l);
                } else if t.nodes[l].b_eof || cmp > 0 {
                    self.next_row(t, r);
                } else {
                    self.next_row(t, l);
                    self.next_row(t, r);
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
                    self.next_row(t, r);
                }
                self.next_row(t, l);
                if !t.nodes[l].b_eof {
                    while !t.nodes[r].b_eof && docid_cmp(self.b_desc, t.nodes[l].i_docid, t.nodes[r].i_docid) > 0 {
                        self.next_row(t, r);
                    }
                }
                t.nodes[e].i_docid = t.nodes[l].i_docid;
                t.nodes[e].b_eof = t.nodes[l].b_eof;
            }
            _ => {
                let mut p = t.nodes[e].phrase.take().unwrap();
                Self::invalidate_poslist(&mut p);
                let eof = self.phrase_next(&mut p);
                p.has_list = !eof;
                t.nodes[e].b_eof = eof;
                t.nodes[e].i_docid = p.doclist.i_docid;
                t.nodes[e].phrase = Some(p);
            }
        }
    }

    /// `fts3EvalNearTest` (fts3.c:3452)
    fn near_test(&self, t: &mut ExprTree, e: usize) -> bool {
        let mut res = true;
        let is_near_root = t.nodes[e].e_type == FTSQUERY_NEAR
            && t.nodes[e].parent.is_none_or(|p| t.nodes[p].e_type != FTSQUERY_NEAR);
        if !is_near_root {
            return true;
        }
        // p = the leftmost phrase
        let mut p = e;
        while let Some(l) = t.nodes[p].left {
            p = l;
        }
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
            res = Self::near_trim(n_near, &mut aposlist, &mut n_token, &mut phrase);
            t.nodes[rr].phrase = Some(phrase);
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
            res = Self::near_trim(n_near, &mut aposlist, &mut n_token, &mut phrase);
            t.nodes[node_with_phrase].phrase = Some(phrase);
            p = t.nodes[pi].left;
        }
        res
    }

    /// `fts3EvalTestExpr` (fts3.c:3495) without deferred tokens.
    pub(crate) fn test_expr(&self, t: &mut ExprTree, e: usize, i_prev_id: i64) -> bool {
        match t.nodes[e].e_type {
            FTSQUERY_NEAR | FTSQUERY_AND => {
                let l = t.nodes[e].left.unwrap();
                let r = t.nodes[e].right.unwrap();
                let hit = self.test_expr(t, l, i_prev_id)
                    && self.test_expr(t, r, i_prev_id)
                    && self.near_test(t, e);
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
                hit
            }
            FTSQUERY_OR => {
                let l = t.nodes[e].left.unwrap();
                let r = t.nodes[e].right.unwrap();
                let h1 = self.test_expr(t, l, i_prev_id);
                let h2 = self.test_expr(t, r, i_prev_id);
                h1 || h2
            }
            FTSQUERY_NOT => {
                let l = t.nodes[e].left.unwrap();
                let r = t.nodes[e].right.unwrap();
                self.test_expr(t, l, i_prev_id) && !self.test_expr(t, r, i_prev_id)
            }
            _ => {
                let n = &t.nodes[e];
                !n.b_eof
                    && n.i_docid == i_prev_id
                    && n.phrase.as_ref().is_some_and(|p| p.doclist.n_list > 0 && p.has_list)
            }
        }
    }

    /// `fts3EvalNext` (fts3.c:3579) minus the statement handling. Returns `(is_eof, docid)`.
    pub(crate) fn eval_next(&self, t: &mut ExprTree) -> (bool, i64) {
        let root = t.root.unwrap();
        loop {
            self.next_row(t, root);
            let eof = t.nodes[root].b_eof;
            let docid = t.nodes[root].i_docid;
            if eof {
                return (true, docid);
            }
            if self.test_expr(t, root, docid) {
                return (false, docid);
            }
        }
    }
}
