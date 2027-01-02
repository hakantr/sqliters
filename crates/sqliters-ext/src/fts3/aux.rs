//! The auxiliary functions of FTS3: `snippet()`, `offsets()`, `matchinfo()` and `optimize()`
//! (`ext/fts3/fts3_snippet.c`, and `fts3FindFunctionMethod`, `fts3FunctionArg`,
//! `fts3SnippetFunc`, `fts3OffsetsFunc`, `fts3OptimizeFunc`, `fts3MatchinfoFunc` of fts3.c)
//! with `sqlite3Fts3EvalPhrasePoslist` and `sqlite3Fts3EvalPhraseStats` (fts3.c).
//!
//! `fts3ColumnMethod` hands the cursor to SQL as the typed pointer `"fts3cursor"` of the hidden
//! column (`sqlite3_result_pointer()`); the functions find it again with
//! `sqlite3_value_pointer(.., "fts3cursor")`, here a downcast to the shared cursor.
#![forbid(unsafe_code)]

use super::*;

use sqliters_types::{RuntimeValue, VTabScalarFunction};

use super::expr::{FTSQUERY_NEAR, FTSQUERY_NOT, FTSQUERY_OR, FTSQUERY_PHRASE};
use super::segment::{doclist_next, doclist_prev};
use super::tokenizer::{Tokenizer, TokenizerCursor};
use super::util::*;

/// The tag of the typed pointer of the hidden column.
pub(crate) const CURSOR_TAG: &str = "fts3cursor";

pub(crate) type CsrArc = Arc<Mutex<Fts3Csr>>;

const FTS3_MATCHINFO_NPHRASE: u8 = b'p';
const FTS3_MATCHINFO_NCOL: u8 = b'c';
const FTS3_MATCHINFO_NDOC: u8 = b'n';
const FTS3_MATCHINFO_AVGLENGTH: u8 = b'a';
const FTS3_MATCHINFO_LENGTH: u8 = b'l';
const FTS3_MATCHINFO_LCS: u8 = b's';
const FTS3_MATCHINFO_HITS: u8 = b'x';
const FTS3_MATCHINFO_LHITS: u8 = b'y';
const FTS3_MATCHINFO_LHITS_BM: u8 = b'b';
const FTS3_MATCHINFO_DEFAULT: &[u8] = b"pcx";

fn nomem() -> SqliteError {
    SqliteError::new(ErrorCode::NoMem, "out of memory")
}

/// `fts3FindFunctionMethod` (fts3.c:3907): the four overloaded functions. The function runs
/// with the host context of the table (it reads the shadow tables).
pub(crate) fn find_function(st: &Arc<Mutex<Fts3Table>>, name: &str) -> Option<VTabScalarFunction> {
    let (db, tbl) = {
        let p = lock(st);
        (p.db.clone(), p.name.clone())
    };
    match name {
        "snippet" => Some(VTabScalarFunction::new_with_host(1, &db, &tbl, snippet_func)),
        "offsets" => Some(VTabScalarFunction::new_with_host(1, &db, &tbl, offsets_func)),
        "optimize" => Some(VTabScalarFunction::new_with_host(1, &db, &tbl, optimize_func)),
        "matchinfo" => Some(VTabScalarFunction::new_with_host(1, &db, &tbl, matchinfo_func)),
        _ => None,
    }
}

/// `fts3FunctionArg` (fts3.c:3745)
fn function_arg(func: &str, v: &RuntimeValue) -> Result<CsrArc> {
    match v.pointer().and_then(|p| p.downcast_ref::<CsrArc>(CURSOR_TAG)) {
        Some(c) => Ok(Arc::clone(c)),
        None => Err(err(format!("illegal first argument to {func}"))),
    }
}

fn lock_csr(c: &CsrArc) -> MutexGuard<'_, Fts3Csr> {
    c.lock().unwrap_or_else(|e| e.into_inner())
}

fn text_result(v: Option<Vec<u8>>) -> RuntimeValue {
    match v {
        None => RuntimeValue::plain(Value::Null),
        Some(b) => RuntimeValue::from_utf8_text(b),
    }
}

/// The bytes up to the first NUL (a C string).
fn cstr(z: &[u8]) -> &[u8] {
    match z.iter().position(|&c| c == 0) {
        Some(i) => &z[..i],
        None => z,
    }
}

/// `fts3SnippetFunc` (fts3.c:3779)
fn snippet_func(ctx: &mut dyn VTabHostContext, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let n_val = args.len();
    if n_val > 6 {
        return Err(err("wrong number of arguments to function snippet()"));
    }
    let csr_arc = function_arg("snippet", &args[0])?;
    let mut csr = lock_csr(&csr_arc);
    let n_column = lock(&csr.st).az_column.len() as i64;
    let mut z_start: Option<Vec<u8>> = Some(b"<b>".to_vec());
    let mut z_end: Option<Vec<u8>> = Some(b"</b>".to_vec());
    let mut z_ellipsis: Option<Vec<u8>> = Some(b"<b>...</b>".to_vec());
    let mut i_col: i64 = -1;
    let mut n_token: i64 = 15;
    let text = |v: &RuntimeValue| value_text_bytes(&v.value);
    if n_val >= 6 {
        n_token = value_int64(&args[5].value);
    }
    if n_val >= 5 {
        i_col = value_int64(&args[4].value);
    }
    if n_val >= 4 {
        z_ellipsis = text(&args[3]);
    }
    if n_val >= 3 {
        z_end = text(&args[2]);
    }
    if n_val >= 2 {
        z_start = text(&args[1]);
    }
    let (Some(z_start), Some(z_end), Some(z_ellipsis)) = (z_start, z_end, z_ellipsis) else {
        return Err(nomem());
    };
    if n_token == 0 || i_col >= n_column {
        return Ok(RuntimeValue::plain(Value::Text(String::new())));
    }
    csr.cursor_seek(ctx)?;
    if i_col < 0 {
        i_col = -1;
    }
    let n_token = n_token.clamp(-64, 64) as i32;
    let r = snippet(&mut csr, ctx, cstr(&z_start), cstr(&z_end), cstr(&z_ellipsis), i_col as i32, n_token)?;
    Ok(text_result(r))
}

/// `fts3OffsetsFunc` (fts3.c:3828)
fn offsets_func(ctx: &mut dyn VTabHostContext, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let csr_arc = function_arg("offsets", &args[0])?;
    let mut csr = lock_csr(&csr_arc);
    csr.cursor_seek(ctx)?;
    let r = offsets(&mut csr, ctx)?;
    Ok(text_result(r))
}

/// `fts3OptimizeFunc` (fts3.c:3855) with `sqlite3Fts3Optimize` (fts3_write.c:3866). The
/// SAVEPOINT / RELEASE statements call back into the table's xSavepoint / xRelease (the
/// table is re-entered, as in C), so its state is not locked while they run.
fn optimize_func(ctx: &mut dyn VTabHostContext, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let csr_arc = function_arg("optimize", &args[0])?;
    let csr = lock_csr(&csr_arc);
    let st = Arc::clone(&csr.st);
    drop(csr);
    let exec = |ctx: &mut dyn VTabHostContext, sql: &str| ctx.execute_sql_counted(sql, &[]).map(|_| ()).map_err(super::table::bare_rc);
    exec(ctx, "SAVEPOINT fts3")?;
    let r = {
        let mut p = lock(&st);
        super::segment::do_optimize(&mut p, ctx)
    };
    let done = match r {
        Ok(done) => {
            exec(ctx, "RELEASE fts3")?;
            done
        }
        Err(e) => {
            let _ = exec(ctx, "ROLLBACK TO fts3");
            let _ = exec(ctx, "RELEASE fts3");
            return Err(e);
        }
    };
    match done {
        true => Ok(RuntimeValue::plain(Value::Text("Index already optimal".to_owned()))),
        false => Ok(RuntimeValue::plain(Value::Text("Index optimized".to_owned()))),
    }
}

/// `fts3MatchinfoFunc` (fts3.c:3896)
fn matchinfo_func(ctx: &mut dyn VTabHostContext, args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let csr_arc = function_arg("matchinfo", &args[0])?;
    let mut csr = lock_csr(&csr_arc);
    let z_arg = if args.len() > 1 { value_text_bytes(&args[1].value) } else { None };
    let b = matchinfo(&mut csr, ctx, z_arg)?;
    Ok(RuntimeValue::plain(Value::Blob(b)))
}

// ---- expression helpers -------------------------------------------------------------------

/// `sqlite3Fts3ExprIterate`: the phrase nodes in order, except those below the right-hand
/// side of a NOT.
fn phrase_nodes(tree: &ExprTree) -> Vec<usize> {
    fn walk(tree: &ExprTree, e: usize, out: &mut Vec<usize>) {
        let n = &tree.nodes[e];
        if n.e_type != FTSQUERY_PHRASE {
            if let Some(l) = n.left {
                walk(tree, l, out);
            }
            if n.e_type != FTSQUERY_NOT {
                if let Some(r) = n.right {
                    walk(tree, r, out);
                }
            }
        } else {
            out.push(e);
        }
    }
    let mut out = Vec::new();
    if let Some(root) = tree.root {
        walk(tree, root, &mut out);
    }
    out
}

/// `fts3GetDeltaPosition` (fts3_snippet.c:226)
fn get_delta_position(a: &[u8], p: &mut usize, pos: &mut i64) {
    let (v, n) = get_varint32(a, *p);
    *p += n;
    *pos += (v as i64) - 2;
}

/// `fts3EvalRestart` (fts3.c:5876): restart iteration for expression `e` so that the next
/// `fts3EvalNextRow()` visits the first row. Incremental phrases are restarted as ordinary
/// (whole-doclist) phrases.
fn eval_restart(csr: &mut Fts3Csr, ctx: &mut dyn VTabHostContext, e: Option<usize>) -> Result<()> {
    let Some(e) = e else { return Ok(()) };
    let mut res = Ok(());
    if csr.tree.nodes[e].phrase.is_some() {
        {
            let p = csr.tree.nodes[e].phrase.as_mut().unwrap();
            p.poslist.clear();
            p.has_list = false;
            p.doclist.n_list = 0;
        }
        if csr.tree.nodes[e].phrase.as_ref().unwrap().b_incr {
            let st = Arc::clone(&csr.st);
            let mut tab = lock(&st);
            tab.b_lock += 1;
            res = eval_restart_incr(&mut tab, ctx, &mut csr.tree, e, csr.b_desc);
            tab.b_lock -= 1;
        }
        let p = csr.tree.nodes[e].phrase.as_mut().unwrap();
        p.doclist.next_docid = None;
        p.doclist.i_docid = 0;
        p.or_poslist = None;
        p.or_docid = 0;
    }
    let n = &mut csr.tree.nodes[e];
    n.i_docid = 0;
    n.b_eof = false;
    n.b_start = false;
    let (l, r) = (n.left, n.right);
    res?;
    eval_restart(csr, ctx, l)?;
    eval_restart(csr, ctx, r)
}

/// `sqlite3Fts3MsrCancel` (fts3.c:5917): restart the incremental phrase node `e` as a
/// regular phrase query.
fn msr_cancel(csr: &mut Fts3Csr, ctx: &mut dyn VTabHostContext, e: usize) -> Result<()> {
    if !csr.tree.nodes[e].b_eof {
        let i_docid = csr.tree.nodes[e].i_docid;
        eval_restart(csr, ctx, Some(e))?;
        let st = Arc::clone(&csr.st);
        let (b_desc_idx, b_desc) = (lock(&st).b_desc_idx, csr.b_desc);
        let ev = Eval { b_desc, b_desc_idx };
        loop {
            ev.next_row(&mut csr.tree, e)?;
            if csr.tree.nodes[e].b_eof {
                return Err(corrupt());
            }
            if csr.tree.nodes[e].i_docid == i_docid {
                break;
            }
        }
    }
    Ok(())
}

/// The range of the column list that starts at `start` of `buf`, with its terminator.
fn column_list_range(buf: &[u8], start: usize) -> std::ops::Range<usize> {
    let mut p = start;
    let _ = columnlist_copy(None, 0, buf, &mut p);
    start.min(buf.len())..(p + 1).min(buf.len())
}

/// A position list of one column of the current row: `buf[range]` (ends with 0x00 or 0x01).
type Poslist = Vec<u8>;

/// `sqlite3Fts3EvalPhrasePoslist` (fts3.c:6144): the position list of the phrase node `e` in
/// column `i_col` of the current row (`Fts3Cursor.iPrevId`), if any.
fn eval_phrase_poslist(csr: &mut Fts3Csr, ctx: &mut dyn VTabHostContext, e: usize, i_col: usize) -> Result<Option<Poslist>> {
    let (n_col, b_desc_idx) = {
        let p = lock(&csr.st);
        (p.az_column.len(), p.b_desc_idx)
    };
    let i_prev_id = csr.i_prev_id;
    let b_desc = csr.b_desc;
    let ph_col = csr.tree.nodes[e].phrase.as_ref().unwrap().i_column;
    // "If this phrase is applies specifically to some column other than column iCol"
    if (ph_col as usize) < n_col && ph_col as usize != i_col {
        return Ok(None);
    }
    let i_docid = csr.tree.nodes[e].i_docid;
    // pIter = pPhrase->doclist.pList
    enum Src {
        Own,
        Or,
    }
    let mut it: Option<(Src, usize)> = {
        let ph = csr.tree.nodes[e].phrase.as_ref().unwrap();
        if ph.has_list { Some((Src::Own, 0)) } else { None }
    };
    if i_docid != i_prev_id || csr.tree.nodes[e].b_eof {
        let mut b_or = false;
        let mut b_tree_eof = false;
        let mut p_near = e;
        let mut p = csr.tree.nodes[e].parent;
        while let Some(pi) = p {
            let n = &csr.tree.nodes[pi];
            if n.e_type == FTSQUERY_OR {
                b_or = true;
            }
            if n.e_type == FTSQUERY_NEAR {
                p_near = pi;
            }
            if n.b_eof {
                b_tree_eof = true;
            }
            p = n.parent;
        }
        if !b_or {
            return Ok(None);
        }
        let mut p_run = p_near;
        while csr.tree.nodes[p_run].b_deferred {
            p_run = csr.tree.nodes[p_run].parent.unwrap();
        }
        let ev = Eval { b_desc, b_desc_idx };
        // "This is the descendent of an OR node. In this case we cannot use an incremental
        // phrase. Load the entire doclist for the phrase into memory in this case."
        if csr.tree.nodes[e].phrase.as_ref().unwrap().b_incr {
            let b_eof_save = csr.tree.nodes[p_run].b_eof;
            eval_restart(csr, ctx, Some(p_run))?;
            while !csr.tree.nodes[p_run].b_eof {
                ev.next_row(&mut csr.tree, p_run)?;
                if !b_eof_save && csr.tree.nodes[p_run].i_docid == i_docid {
                    break;
                }
            }
            if csr.tree.nodes[p_run].b_eof != b_eof_save {
                return Err(corrupt());
            }
        }
        if b_tree_eof {
            while !csr.tree.nodes[p_run].b_eof {
                ev.next_row(&mut csr.tree, p_run)?;
            }
        }
        let mut b_match = true;
        let mut pn = Some(p_near);
        while let Some(pi) = pn {
            let mut p_test = pi;
            if csr.tree.nodes[p_test].e_type == FTSQUERY_NEAR {
                p_test = csr.tree.nodes[p_test].right.unwrap();
            }
            let ph = csr.tree.nodes[p_test].phrase.as_mut().unwrap();
            let mut iter = ph.or_poslist;
            let mut docid = ph.or_docid;
            let mut b_eof;
            let n_all = ph.doclist.a_all.as_ref().map_or(0, |a| a.len());
            let empty = Vec::new();
            let all: &[u8] = ph.doclist.a_all.as_ref().unwrap_or(&empty);
            let cmp = |i1: i64, i2: i64| -> i32 {
                let c = if i1 > i2 { 1 } else if i1 == i2 { 0 } else { -1 };
                if b_desc_idx { -c } else { c }
            };
            if b_desc == b_desc_idx {
                b_eof = n_all == 0 || iter.is_some_and(|i| i >= n_all);
                while (iter.is_none() || cmp(docid, i_prev_id) < 0) && !b_eof {
                    doclist_next(b_desc_idx, all, &mut iter, &mut docid, &mut b_eof);
                }
            } else {
                b_eof = n_all == 0 || iter.is_some_and(|i| i == 0);
                while (iter.is_none() || cmp(docid, i_prev_id) > 0) && !b_eof {
                    let mut dummy = 0;
                    doclist_prev(b_desc_idx, all, &mut iter, &mut docid, &mut dummy, &mut b_eof);
                }
            }
            ph.or_poslist = iter;
            ph.or_docid = docid;
            if b_eof || docid != i_prev_id {
                b_match = false;
            }
            pn = csr.tree.nodes[pi].left;
        }
        it = if b_match {
            csr.tree.nodes[e].phrase.as_ref().unwrap().or_poslist.map(|o| (Src::Or, o))
        } else {
            None
        };
    }
    let Some((src, start)) = it else { return Ok(None) };
    let ph = csr.tree.nodes[e].phrase.as_ref().unwrap();
    let buf: &[u8] = match src {
        Src::Own => &ph.poslist,
        Src::Or => ph.doclist.a_all.as_deref().unwrap_or(&[]),
    };
    let mut p = start;
    let mut i_this: i32 = 0;
    if b(buf, p) == 0x01 {
        p += 1;
        let (v, n) = get_varint32(buf, p);
        p += n;
        i_this = v;
    }
    while i_this < i_col as i32 {
        let _ = columnlist_copy(None, 0, buf, &mut p);
        if b(buf, p) == 0x00 {
            return Ok(None);
        }
        p += 1;
        let (v, n) = get_varint32(buf, p);
        p += n;
        i_this = v;
    }
    if b(buf, p) == 0x00 {
        return Ok(None);
    }
    if i_col as i32 == i_this {
        let r = column_list_range(buf, p);
        Ok(Some(buf[r].to_vec()))
    } else {
        Ok(None)
    }
}

/// `fts3EvalUpdateCounts` (`fts3.c:6065`, trunk `7c0e32e`): phrases on the RHS of a NOT
/// have `a_mi == None` and do not require statistics.
fn eval_update_counts(tree: &mut ExprTree, e: Option<usize>, n_col: usize) {
    let Some(e) = e else { return };
    if tree.nodes[e].a_mi.is_some()
        && let Some(ph) = tree.nodes[e].phrase.as_ref()
        && ph.has_list
    {
        let pl = ph.poslist.clone();
        let mut counts: Vec<(usize, u32)> = Vec::new();
        let mut i_col: i32 = 0;
        let mut p = 0usize;
        loop {
            let mut c = 0u8;
            let mut cnt = 0u32;
            while 0xFE & (b(&pl, p) | c) != 0 {
                if c & 0x80 == 0 {
                    cnt += 1;
                }
                c = b(&pl, p) & 0x80;
                p += 1;
            }
            counts.push((i_col as usize, cnt));
            if b(&pl, p) == 0x00 {
                break;
            }
            p += 1;
            let (v, n) = get_varint32(&pl, p);
            p += n;
            i_col = v;
            if i_col as usize >= n_col || i_col < 0 {
                break;
            }
        }
        if let Some(mi) = tree.nodes[e].a_mi.as_mut() {
            for (c, cnt) in counts {
                if c * 3 + 2 < mi.len() {
                    mi[c * 3 + 1] += cnt;
                    mi[c * 3 + 2] += u32::from(cnt > 0);
                }
            }
        }
    }
    let (l, r) = (tree.nodes[e].left, tree.nodes[e].right);
    eval_update_counts(tree, l, n_col);
    eval_update_counts(tree, r, n_col);
}

/// `fts3EvalGatherStats` (`fts3.c:6143`, trunk `b0034c7`)
fn eval_gather_stats(csr: &mut Fts3Csr, ctx: &mut dyn VTabHostContext, e: usize) -> Result<()> {
    if csr.tree.nodes[e].a_mi.is_some() {
        return Ok(());
    }
    let (n_col, b_desc_idx) = {
        let p = lock(&csr.st);
        (p.az_column.len(), p.b_desc_idx)
    };
    let ev = Eval { b_desc: csr.b_desc, b_desc_idx };
    let i_prev_id = csr.i_prev_id;
    // Find the root of the NEAR expression (or `e` itself).
    let mut p_near = e;
    while let Some(par) = csr.tree.nodes[p_near].parent {
        if csr.tree.nodes[par].e_type == FTSQUERY_NEAR {
            p_near = par;
        } else {
            break;
        }
    }
    // If the NEAR expression consists entirely of deferred tokens, iterate through the
    // rows visited by the closest ancestor that is not entirely deferred.
    let mut p_root = p_near;
    while let Some(par) = csr.tree.nodes[p_root].parent {
        if csr.tree.nodes[p_root].b_deferred {
            p_root = par;
        } else {
            break;
        }
    }
    let i_docid = csr.tree.nodes[p_root].i_docid;
    let b_eof = csr.tree.nodes[p_root].b_eof;
    // fts3AllocateMSI: allocate `a_mi` only for phrases within `p_near`.
    let mut stack = vec![p_near];
    while let Some(x) = stack.pop() {
        let n = &mut csr.tree.nodes[x];
        if n.e_type == FTSQUERY_PHRASE {
            n.a_mi = Some(vec![0u32; n_col * 3]);
        }
        // sqlite3Fts3ExprIterate skips the right of a NOT
        if n.e_type != FTSQUERY_PHRASE {
            if n.e_type != FTSQUERY_NOT {
                stack.extend(n.right);
            }
            stack.extend(n.left);
        }
    }
    eval_restart(csr, ctx, Some(p_root))?;
    let mut is_eof = false;
    while !is_eof {
        ev.next_row(&mut csr.tree, p_root)?;
        is_eof = csr.tree.nodes[p_root].b_eof;
        csr.require_seek = true;
        csr.i_prev_id = csr.tree.nodes[p_root].i_docid;
        let mut b_miss = false;
        if !is_eof && p_near != e {
            b_miss = csr.eval_test_deferred_expr(ctx, p_near)?;
        }
        if !is_eof && !b_miss {
            eval_update_counts(&mut csr.tree, Some(p_near), n_col);
        }
    }
    csr.i_prev_id = i_prev_id;
    if b_eof {
        csr.tree.nodes[p_root].b_eof = b_eof;
    } else {
        eval_restart(csr, ctx, Some(p_root))?;
        loop {
            ev.next_row(&mut csr.tree, p_root)?;
            if csr.tree.nodes[p_root].b_eof {
                return Err(corrupt());
            }
            if csr.tree.nodes[p_root].i_docid == i_docid {
                break;
            }
        }
    }
    Ok(())
}

// ---- snippet ------------------------------------------------------------------------------

#[derive(Default, Clone)]
struct SnippetPhrase {
    n_token: i32,
    buf: Vec<u8>,
    i_head: i64,
    p_head: Option<usize>,
    i_tail: i64,
    p_tail: Option<usize>,
}

#[derive(Default, Clone, Copy)]
struct SnippetFragment {
    i_col: i32,
    i_pos: i32,
    covered: u64,
    hlmask: u64,
}

/// `fts3SnippetAdvance` (fts3_snippet.c:350)
fn snippet_advance(buf: &[u8], pp: &mut Option<usize>, pi: &mut i64, i_next: i32) {
    if let Some(mut p) = *pp {
        let mut i = *pi;
        while i < i_next as i64 {
            if b(buf, p) & 0xFE == 0 {
                i = -1;
                *pp = None;
                *pi = i;
                return;
            }
            get_delta_position(buf, &mut p, &mut i);
        }
        *pp = Some(p);
        *pi = i;
    }
}

struct SnippetIter {
    n_snippet: i32,
    a_phrase: Vec<SnippetPhrase>,
    i_current: i32,
}

/// `fts3SnippetNextCandidate` (fts3_snippet.c:375). True at the end.
fn snippet_next_candidate(it: &mut SnippetIter) -> bool {
    if it.i_current < 0 {
        it.i_current = 0;
        let n = it.n_snippet;
        for ph in &mut it.a_phrase {
            let buf = std::mem::take(&mut ph.buf);
            snippet_advance(&buf, &mut ph.p_head, &mut ph.i_head, n);
            ph.buf = buf;
        }
    } else {
        let mut i_end: i64 = 0x7FFFFFFF;
        for ph in &it.a_phrase {
            if ph.p_head.is_some() && ph.i_head < i_end {
                i_end = ph.i_head;
            }
        }
        if i_end == 0x7FFFFFFF {
            return true;
        }
        let i_start = i_end - it.n_snippet as i64 + 1;
        it.i_current = i_start as i32;
        for ph in &mut it.a_phrase {
            let buf = std::mem::take(&mut ph.buf);
            snippet_advance(&buf, &mut ph.p_head, &mut ph.i_head, (i_end + 1) as i32);
            snippet_advance(&buf, &mut ph.p_tail, &mut ph.i_tail, i_start as i32);
            ph.buf = buf;
        }
    }
    false
}

fn shl64(one: u64, n: i64) -> u64 {
    if (0..64).contains(&n) { one << n } else { 0 }
}

/// `fts3SnippetDetails` (fts3_snippet.c:419): `(iToken, iScore, mCover, mHighlight)`.
fn snippet_details(it: &SnippetIter, m_covered: u64) -> (i32, i32, u64, u64) {
    let i_start = it.i_current;
    let mut i_score = 0;
    let mut m_cover = 0u64;
    let mut m_highlight = 0u64;
    for (i, ph) in it.a_phrase.iter().enumerate() {
        if let Some(mut p) = ph.p_tail {
            let mut i_csr = ph.i_tail;
            while i_csr < (i_start + it.n_snippet) as i64 && i_csr >= i_start as i64 {
                let m_phrase = shl64(1, (i % 64) as i64);
                let m_pos = shl64(1, i_csr - i_start as i64);
                if (m_cover | m_covered) & m_phrase != 0 {
                    i_score += 1;
                } else {
                    i_score += 1000;
                }
                m_cover |= m_phrase;
                let mut j = 0;
                while j < ph.n_token && j < it.n_snippet {
                    m_highlight |= if j < 64 { m_pos >> j } else { 0 };
                    j += 1;
                }
                if b(&ph.buf, p) & 0xFE == 0 {
                    break;
                }
                get_delta_position(&ph.buf, &mut p, &mut i_csr);
            }
        }
    }
    (i_start, i_score, m_cover, m_highlight)
}

/// `fts3BestSnippet` (fts3_snippet.c:518): the best fragment of column `i_col` and its score.
fn best_snippet(
    n_snippet: i32,
    csr: &mut Fts3Csr,
    ctx: &mut dyn VTabHostContext,
    i_col: i32,
    m_covered: u64,
    pm_seen: &mut u64,
    frag: &mut SnippetFragment,
) -> Result<i32> {
    let nodes = phrase_nodes(&csr.tree);
    let n_list = nodes.len();
    let mut it = SnippetIter { n_snippet, a_phrase: vec![SnippetPhrase::default(); n_list], i_current: -1 };
    // "Iterate through the expression twice"
    for _ in 0..2 {
        for (i, &e) in nodes.iter().enumerate() {
            let n_token = csr.tree.nodes[e].phrase.as_ref().unwrap().tokens.len() as i32;
            let mut sp = SnippetPhrase { n_token, ..Default::default() };
            if let Some(list) = eval_phrase_poslist(csr, ctx, e, i_col as usize)? {
                let mut p = 0usize;
                let mut i_first: i64 = 0;
                get_delta_position(&list, &mut p, &mut i_first);
                if i_first < 0 {
                    return Err(corrupt());
                }
                sp.p_head = Some(p);
                sp.p_tail = Some(p);
                sp.i_head = i_first;
                sp.i_tail = i_first;
                sp.buf = list;
            }
            it.a_phrase[i] = sp;
        }
    }
    for (i, ph) in it.a_phrase.iter().enumerate() {
        if ph.p_head.is_some() {
            *pm_seen |= shl64(1, (i % 64) as i64);
        }
    }
    let mut i_best_score = -1;
    frag.i_col = i_col;
    while !snippet_next_candidate(&mut it) {
        let (i_pos, i_score, m_cover, m_highlight) = snippet_details(&it, m_covered);
        if i_score > i_best_score {
            frag.i_pos = i_pos;
            frag.hlmask = m_highlight;
            frag.covered = m_cover;
            i_best_score = i_score;
        }
    }
    Ok(i_best_score)
}

/// `fts3StringAppend`: the buffer exists once something was appended.
fn string_append(out: &mut Option<Vec<u8>>, z: &[u8]) {
    out.get_or_insert_with(Vec::new).extend_from_slice(z);
}

/// `sqlite3Fts3OpenTokenizer` (fts3_tokenizer.c)
fn open_tokenizer<'a>(
    tok: &'a Arc<dyn Tokenizer>,
    langid: i32,
    z: &[u8],
) -> Result<Box<dyn TokenizerCursor + 'a>> {
    let mut cur = tok.open(z)?;
    if tok.version() >= 1 {
        cur.set_languageid(langid)?;
    }
    Ok(cur)
}

/// `fts3SnippetShift` (fts3_snippet.c:660)
fn snippet_shift(
    tok: &Arc<dyn Tokenizer>,
    langid: i32,
    n_snippet: i32,
    doc: &[u8],
    pi_pos: &mut i32,
    p_hlmask: &mut u64,
) -> Result<()> {
    let hlmask = *p_hlmask;
    if hlmask != 0 {
        let mut n_left = 0;
        while hlmask & shl64(1, n_left) == 0 {
            n_left += 1;
        }
        let mut n_right = 0i64;
        while hlmask & shl64(1, n_snippet as i64 - 1 - n_right) == 0 {
            n_right += 1;
        }
        let n_desired = (n_left - n_right) / 2;
        if n_desired > 0 {
            let mut cur = open_tokenizer(tok, langid, doc)?;
            let mut i_current = 0i32;
            let mut done = false;
            while i_current < n_snippet + n_desired as i32 {
                match cur.next()? {
                    Some(t) => i_current = t.position,
                    None => {
                        done = true;
                        break;
                    }
                }
            }
            let n_shift = i32::from(done) + i_current - n_snippet;
            if n_shift > 0 {
                *pi_pos += n_shift;
                *p_hlmask = hlmask >> n_shift;
            }
        }
    }
    Ok(())
}

/// `fts3SnippetText` (fts3_snippet.c:733)
fn snippet_text(
    csr: &Fts3Csr,
    tok: &Arc<dyn Tokenizer>,
    frag: &SnippetFragment,
    i_fragment: i32,
    is_last: bool,
    n_snippet: i32,
    z_open: &[u8],
    z_close: &[u8],
    z_ellipsis: &[u8],
    out: &mut Option<Vec<u8>>,
) -> Result<()> {
    let mut i_pos = frag.i_pos;
    let mut hlmask = frag.hlmask;
    let i_col = frag.i_col as usize + 1;
    let doc = match csr.cur_row.as_ref().and_then(|r| r.get(i_col)) {
        Some(v) => match value_text_bytes(v) {
            Some(d) => d,
            None => return Ok(()),
        },
        None => return Ok(()),
    };
    let mut cur = open_tokenizer(tok, csr.lang, &doc)?;
    let mut i_end = 0usize;
    let mut is_shift_done = false;
    loop {
        let Some(t) = cur.next()? else {
            // "Special case - the last token of the snippet is also the last token of the
            // column."
            string_append(out, cstr(&doc[i_end.min(doc.len())..]));
            break;
        };
        let (i_begin, i_fin, i_current) = (t.start, t.end, t.position);
        if i_current < i_pos {
            continue;
        }
        if !is_shift_done {
            snippet_shift(tok, csr.lang, n_snippet, &doc[i_begin.min(doc.len())..], &mut i_pos, &mut hlmask)?;
            is_shift_done = true;
            if i_pos > 0 || i_fragment > 0 {
                string_append(out, z_ellipsis);
            } else if i_begin != 0 {
                string_append(out, &doc[..i_begin.min(doc.len())]);
            }
            if i_current < i_pos {
                continue;
            }
        }
        if i_current >= i_pos + n_snippet {
            if is_last {
                string_append(out, z_ellipsis);
            }
            break;
        }
        let is_highlight = hlmask & shl64(1, (i_current - i_pos) as i64) != 0;
        if i_current > i_pos {
            let (lo, hi) = (i_end.min(doc.len()), i_begin.min(doc.len()));
            string_append(out, if lo <= hi { &doc[lo..hi] } else { &[] });
        }
        if is_highlight {
            string_append(out, z_open);
        }
        string_append(out, &doc[i_begin.min(doc.len())..i_fin.min(doc.len())]);
        if is_highlight {
            string_append(out, z_close);
        }
        i_end = i_fin;
    }
    Ok(())
}

/// `sqlite3Fts3Snippet` (fts3_snippet.c:1137). `None` is a NULL result.
fn snippet(
    csr: &mut Fts3Csr,
    ctx: &mut dyn VTabHostContext,
    z_start: &[u8],
    z_end: &[u8],
    z_ellipsis: &[u8],
    i_col: i32,
    n_token: i32,
) -> Result<Option<Vec<u8>>> {
    if csr.tree.root.is_none() || !csr.has_expr {
        return Ok(Some(Vec::new()));
    }
    let (n_column, tok) = {
        let p = lock(&csr.st);
        (p.az_column.len() as i32, Arc::clone(&p.tokenizer))
    };
    let mut a_snippet = [SnippetFragment::default(); 4];
    let mut n_snippet = 1usize;
    let mut n_ftoken;
    loop {
        let mut m_covered = 0u64;
        let mut m_seen = 0u64;
        n_ftoken = if n_token >= 0 { (n_token + n_snippet as i32 - 1) / n_snippet as i32 } else { -n_token };
        for i_snip in 0..n_snippet {
            let mut i_best_score = -1;
            let mut frag = SnippetFragment::default();
            for i_read in 0..n_column {
                if i_col >= 0 && i_read != i_col {
                    continue;
                }
                let mut sf = SnippetFragment::default();
                let i_s = best_snippet(n_ftoken, csr, ctx, i_read, m_covered, &mut m_seen, &mut sf)?;
                if i_s > i_best_score {
                    frag = sf;
                    i_best_score = i_s;
                }
            }
            a_snippet[i_snip] = frag;
            m_covered |= frag.covered;
        }
        if m_seen == m_covered || n_snippet == a_snippet.len() {
            break;
        }
        n_snippet += 1;
    }
    let mut res: Option<Vec<u8>> = None;
    for i in 0..n_snippet {
        snippet_text(
            csr,
            &tok,
            &a_snippet[i],
            i as i32,
            i == n_snippet - 1,
            n_ftoken,
            z_start,
            z_end,
            z_ellipsis,
            &mut res,
        )?;
    }
    Ok(res)
}

// ---- offsets ------------------------------------------------------------------------------

struct TermOffset {
    list: Option<(Vec<u8>, usize)>,
    i_pos: i64,
    i_off: i64,
}

/// `sqlite3Fts3Offsets` (fts3_snippet.c:1353). `None` is a NULL result.
fn offsets(csr: &mut Fts3Csr, ctx: &mut dyn VTabHostContext) -> Result<Option<Vec<u8>>> {
    if csr.tree.root.is_none() || !csr.has_expr {
        return Ok(Some(Vec::new()));
    }
    let (n_column, tok) = {
        let p = lock(&csr.st);
        (p.az_column.len(), Arc::clone(&p.tokenizer))
    };
    let nodes = phrase_nodes(&csr.tree);
    // fts3ExprRestartIfCb: "If a query restart will be required, do it here, rather than
    // later or after pointers to poslist buffers that may be invalidated by a restart have
    // been saved."
    for &e in &nodes {
        if csr.tree.nodes[e].phrase.as_ref().unwrap().b_incr {
            msr_cancel(csr, ctx, e)?;
            csr.tree.nodes[e].phrase.as_mut().unwrap().b_incr = false;
        }
    }
    let mut res: Option<Vec<u8>> = None;
    for i_col in 0..n_column {
        // fts3ExprTermOffsetInit
        let mut a_term: Vec<TermOffset> = Vec::new();
        for &e in &nodes {
            let list = eval_phrase_poslist(csr, ctx, e, i_col)?;
            let n_term = csr.tree.nodes[e].phrase.as_ref().unwrap().tokens.len();
            let mut i_pos = 0i64;
            let mut l = list.map(|l| (l, 0usize));
            if let Some((buf, p)) = l.as_mut() {
                get_delta_position(buf, p, &mut i_pos);
            }
            for i_term in 0..n_term {
                a_term.push(TermOffset { list: l.clone(), i_pos, i_off: (n_term - i_term - 1) as i64 });
            }
        }
        let doc = match csr.cur_row.as_ref().and_then(|r| r.get(i_col + 1)) {
            Some(v) => match value_text_bytes(v) {
                Some(d) => d,
                None => continue,
            },
            None => continue,
        };
        let mut cur = open_tokenizer(&tok, csr.lang, &doc)?;
        type Tk = Option<(usize, usize, i32)>;
        let mut tk: Tk = cur.next()?.map(|t| (t.start, t.end, t.position));
        while let Some((i_start, i_end, i_current)) = tk {
            let mut i_min_pos: i64 = 0x7FFFFFFF;
            let mut p_term: Option<usize> = None;
            for (i, pt) in a_term.iter().enumerate() {
                if pt.list.is_some() && pt.i_pos - pt.i_off < i_min_pos {
                    i_min_pos = pt.i_pos - pt.i_off;
                    p_term = Some(i);
                }
            }
            // "All offsets for this column have been gathered."
            let Some(pt) = p_term else { break };
            {
                let t = &mut a_term[pt];
                let (buf, p) = t.list.as_mut().unwrap();
                if b(buf, *p) & 0xFE == 0 {
                    t.list = None;
                } else {
                    get_delta_position(buf, p, &mut t.i_pos);
                }
            }
            let mut cur_tk: Tk = Some((i_start, i_end, i_current));
            while let Some((_, _, c)) = cur_tk {
                if (c as i64) >= i_min_pos {
                    break;
                }
                cur_tk = cur.next()?.map(|t| (t.start, t.end, t.position));
            }
            match cur_tk {
                Some((s, e, _)) => {
                    let line = format!("{} {} {} {} ", i_col, pt, s, e as i64 - s as i64);
                    string_append(&mut res, line.as_bytes());
                    tk = cur_tk;
                }
                None => {
                    // "The document is shorter than the position lists indicate. This is
                    // corruption, unless the row may have been modified since the cursor
                    // loaded its doclists."
                    let p = lock(&csr.st);
                    if p.content_tbl.is_none() && csr.n_write == p.n_write {
                        return Err(corrupt());
                    }
                    break;
                }
            }
        }
    }
    // sqlite3_result_text(pCtx, res.z, res.n-1, ...)
    Ok(res.map(|mut r| {
        r.pop();
        r
    }))
}

// ---- matchinfo ----------------------------------------------------------------------------

/// `fts3ColumnlistCount` (fts3_snippet.c:820)
fn columnlist_count(buf: &[u8], p: &mut usize) -> i32 {
    let mut c = 0u8;
    let mut n = 0;
    while 0xFE & (b(buf, *p) | c) != 0 {
        c = b(buf, *p) & 0x80;
        *p += 1;
        if c == 0 {
            n += 1;
        }
    }
    n
}

/// `fts3MatchinfoSize` (fts3_snippet.c:1002)
fn matchinfo_size(n_col: usize, n_phrase: usize, c: u8) -> usize {
    match c {
        FTS3_MATCHINFO_NDOC | FTS3_MATCHINFO_NPHRASE | FTS3_MATCHINFO_NCOL => 1,
        FTS3_MATCHINFO_AVGLENGTH | FTS3_MATCHINFO_LENGTH | FTS3_MATCHINFO_LCS => n_col,
        FTS3_MATCHINFO_LHITS => n_col * n_phrase,
        FTS3_MATCHINFO_LHITS_BM => n_phrase * n_col.div_ceil(32),
        _ => n_col * n_phrase * 3,
    }
}

/// `sqlite3Fts3GetVarintBounded` (fts3.c:60)
pub(crate) fn varint_bounded(a: &[u8], pos: usize, end: usize) -> (i64, usize) {
    let mut v: u64 = 0;
    let mut i = 0usize;
    let mut shift = 0;
    while shift <= 63 {
        let c = if pos + i < end { b(a, pos + i) as u64 } else { 0 };
        i += 1;
        v = v.wrapping_add((c & 0x7F) << shift);
        if c & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    (v as i64, i)
}

/// `sqlite3Fts3SelectDoctotal` (fts3_write.c:~3920): the `%_stat` row 0.
pub(crate) fn select_doctotal(p: &Fts3Table, ctx: &mut dyn VTabHostContext) -> Result<Vec<u8>> {
    let rows = p.query(
        ctx,
        &format!("SELECT value FROM {} WHERE id=?", p.tbl("stat")),
        &[Value::Integer(FTS_STAT_DOCTOTAL)],
    )?;
    match rows.into_iter().next().and_then(|r| r.into_iter().next()) {
        Some(Value::Blob(b) | Value::RawText(b)) => Ok(b),
        _ => Err(corrupt()),
    }
}

/// `sqlite3Fts3SelectDocsize` (fts3_write.c:~3890)
fn select_docsize(p: &Fts3Table, ctx: &mut dyn VTabHostContext, docid: i64) -> Result<Vec<u8>> {
    let rows = p.query(
        ctx,
        &format!("SELECT size FROM {} WHERE docid=?", p.tbl("docsize")),
        &[Value::Integer(docid)],
    )?;
    match rows.into_iter().next().and_then(|r| r.into_iter().next()) {
        Some(Value::Blob(b) | Value::RawText(b)) => Ok(b),
        _ => Err(corrupt()),
    }
}

/// `fts3MatchinfoSelectDoctotal` (fts3_snippet.c:1022): `(nDoc, offset of the lengths, end)`.
fn matchinfo_doctotal(
    p: &Fts3Table,
    ctx: &mut dyn VTabHostContext,
    cache: &mut Option<Vec<u8>>,
) -> Result<(i64, usize, usize)> {
    if cache.is_none() {
        *cache = Some(select_doctotal(p, ctx)?);
    }
    let a = cache.as_ref().unwrap();
    let end = a.len();
    let (n_doc, n) = varint_bounded(a, 0, end);
    if n_doc <= 0 || n > end {
        return Err(corrupt());
    }
    Ok((n_doc, n, end))
}

struct LcsIter {
    expr: usize,
    pos_offset: i32,
    read: Option<(Vec<u8>, usize)>,
    pos: i32,
}

/// `fts3LcsIteratorAdvance` (fts3_snippet.c:1082): true at the end of the column list.
fn lcs_advance(it: &mut LcsIter) -> bool {
    let Some((buf, p)) = it.read.as_mut() else { return true };
    let (v, n) = get_varint(buf, *p);
    *p += n;
    if v == 0 || v == 1 {
        it.read = None;
        true
    } else {
        it.pos = it.pos.wrapping_add((v - 2) as i32);
        false
    }
}

/// `fts3MatchinfoLcs` (fts3_snippet.c:1108)
fn matchinfo_lcs(csr: &mut Fts3Csr, ctx: &mut dyn VTabHostContext, n_col: usize, n_phrase: usize, out: &mut [u32]) -> Result<()> {
    let nodes = phrase_nodes(&csr.tree);
    let mut a_iter: Vec<LcsIter> =
        nodes.iter().map(|&e| LcsIter { expr: e, pos_offset: 0, read: None, pos: 0 }).collect();
    let mut n_token = 0i32;
    for i in 0..n_phrase.min(a_iter.len()) {
        n_token -= csr.tree.nodes[a_iter[i].expr].phrase.as_ref().unwrap().tokens.len() as i32;
        a_iter[i].pos_offset = n_token;
    }
    for i_col in 0..n_col {
        let mut n_lcs = 0;
        let mut n_live = 0;
        for i in 0..n_phrase {
            let e = a_iter[i].expr;
            let pl = eval_phrase_poslist(csr, ctx, e, i_col)?;
            a_iter[i].read = pl.map(|l| (l, 0));
            if a_iter[i].read.is_some() {
                a_iter[i].pos = a_iter[i].pos_offset;
                lcs_advance(&mut a_iter[i]);
                if a_iter[i].read.is_none() {
                    return Err(corrupt());
                }
                n_live += 1;
            }
        }
        while n_live > 0 {
            let mut p_adv: Option<usize> = None;
            let mut n_this_lcs = 0;
            for i in 0..n_phrase {
                if a_iter[i].read.is_none() {
                    n_this_lcs = 0;
                } else {
                    if p_adv.is_none() || a_iter[i].pos < a_iter[p_adv.unwrap()].pos {
                        p_adv = Some(i);
                    }
                    if n_this_lcs == 0 || (i > 0 && a_iter[i].pos == a_iter[i - 1].pos) {
                        n_this_lcs += 1;
                    } else {
                        n_this_lcs = 1;
                    }
                    if n_this_lcs > n_lcs {
                        n_lcs = n_this_lcs;
                    }
                }
            }
            if lcs_advance(&mut a_iter[p_adv.unwrap()]) {
                n_live -= 1;
            }
        }
        out[i_col] = n_lcs as u32;
    }
    Ok(())
}

/// `fts3ExprLHits` (fts3_snippet.c:865)
fn expr_lhits(csr: &Fts3Csr, e: usize, i_phrase: usize, flag: u8, n_col: usize, out: &mut [u32]) -> Result<()> {
    let tab_cols = lock(&csr.st).az_column.len();
    let ph = csr.tree.nodes[e].phrase.as_ref().unwrap();
    let i_start = if flag == FTS3_MATCHINFO_LHITS { i_phrase * n_col } else { i_phrase * n_col.div_ceil(32) };
    if !ph.has_list {
        return Ok(());
    }
    let buf = &ph.poslist;
    let mut p = 0usize;
    let mut i_col: i32 = 0;
    loop {
        let n_hit = columnlist_count(buf, &mut p);
        if ph.i_column as usize >= tab_cols || ph.i_column == i_col {
            let idx = if flag == FTS3_MATCHINFO_LHITS { i_start + i_col as usize } else { i_start + (i_col as usize) / 32 };
            if let Some(slot) = out.get_mut(idx) {
                if flag == FTS3_MATCHINFO_LHITS {
                    *slot = n_hit as u32;
                } else if n_hit != 0 {
                    *slot |= 1u32 << (i_col & 0x1F);
                }
            }
        }
        if b(buf, p) != 0x01 {
            break;
        }
        p += 1;
        let (v, n) = get_varint32(buf, p);
        p += n;
        i_col = v;
        if i_col as usize >= n_col {
            return Err(corrupt());
        }
    }
    Ok(())
}

/// `fts3ExprLHitGather` (fts3_snippet.c:910)
fn expr_lhit_gather(csr: &Fts3Csr, e: usize, flag: u8, n_col: usize, i_phrase_of: &[(usize, usize)], out: &mut [u32]) -> Result<()> {
    let n = &csr.tree.nodes[e];
    if !n.b_eof && n.i_docid == csr.i_prev_id {
        if let Some(l) = n.left {
            expr_lhit_gather(csr, l, flag, n_col, i_phrase_of, out)?;
            if let Some(r) = n.right {
                expr_lhit_gather(csr, r, flag, n_col, i_phrase_of, out)?;
            }
        } else {
            let i_phrase = i_phrase_of.iter().find(|(x, _)| *x == e).map_or(0, |(_, i)| *i);
            expr_lhits(csr, e, i_phrase, flag, n_col, out)?;
        }
    }
    Ok(())
}

/// `fts3MatchinfoValues` (fts3_snippet.c:1195)
fn matchinfo_values(
    csr: &mut Fts3Csr,
    ctx: &mut dyn VTabHostContext,
    b_global: bool,
    n_phrase: usize,
    z_arg: &[u8],
    out: &mut [u32],
) -> Result<()> {
    let (n_col, b_fts4) = {
        let p = lock(&csr.st);
        (p.az_column.len(), p.b_fts4)
    };
    let mut off = 0usize;
    let mut doctotal: Option<Vec<u8>> = None;
    for &flag in z_arg {
        let slice_len = matchinfo_size(n_col, n_phrase, flag);
        let o = &mut out[off..];
        match flag {
            FTS3_MATCHINFO_NPHRASE => {
                if b_global {
                    o[0] = n_phrase as u32;
                }
            }
            FTS3_MATCHINFO_NCOL => {
                if b_global {
                    o[0] = n_col as u32;
                }
            }
            FTS3_MATCHINFO_NDOC => {
                if b_global {
                    let st = Arc::clone(&csr.st);
                    let p = lock(&st);
                    let r = matchinfo_doctotal(&p, ctx, &mut doctotal);
                    let n_doc = match &r {
                        Ok((n, _, _)) => *n,
                        Err(_) => 0,
                    };
                    o[0] = n_doc as u32;
                    r?;
                }
            }
            FTS3_MATCHINFO_AVGLENGTH => {
                if b_global {
                    let st = Arc::clone(&csr.st);
                    let p = lock(&st);
                    let (n_doc, mut a, end) = matchinfo_doctotal(&p, ctx, &mut doctotal)?;
                    let buf = doctotal.as_ref().unwrap();
                    for i_col in 0..n_col {
                        // fts3_snippet.c:1278 (trunk 81b4180): bounded varint decode
                        let (n_tok, n) = varint_bounded(buf, a, end);
                        a += n;
                        if a > end {
                            return Err(corrupt());
                        }
                        o[i_col] = (((n_tok & 0xffffffff) + n_doc / 2) / n_doc) as u32;
                    }
                }
            }
            FTS3_MATCHINFO_LENGTH => {
                let st = Arc::clone(&csr.st);
                let p = lock(&st);
                let buf = select_docsize(&p, ctx, csr.i_prev_id)?;
                let end = buf.len();
                let mut a = 0usize;
                for i_col in 0..n_col {
                    let (n_tok, n) = varint_bounded(&buf, a, end);
                    a += n;
                    if a > end {
                        return Err(corrupt());
                    }
                    o[i_col] = n_tok as u32;
                }
            }
            FTS3_MATCHINFO_LCS => {
                matchinfo_lcs(csr, ctx, n_col, n_phrase, o)?;
            }
            FTS3_MATCHINFO_LHITS_BM | FTS3_MATCHINFO_LHITS => {
                for x in o[..slice_len].iter_mut() {
                    *x = 0;
                }
                let nodes = phrase_nodes(&csr.tree);
                let map: Vec<(usize, usize)> = nodes.iter().enumerate().map(|(i, &e)| (e, i)).collect();
                if let Some(root) = csr.tree.root {
                    expr_lhit_gather(csr, root, flag, n_col, &map, o)?;
                }
            }
            _ => {
                // FTS3_MATCHINFO_HITS
                let nodes = phrase_nodes(&csr.tree);
                if b_global {
                    if !csr.tree.deferred.is_empty() {
                        // fts3MatchinfoSelectDoctotal(pTab, &pSelect, &pInfo->nDoc, 0, 0)
                        let st = Arc::clone(&csr.st);
                        let p = lock(&st);
                        matchinfo_doctotal(&p, ctx, &mut doctotal)?;
                    }
                    for (i_phrase, &e) in nodes.iter().enumerate() {
                        // sqlite3Fts3EvalPhraseStats (fts3.c:6103)
                        let par_not_near = csr.tree.nodes[e]
                            .parent
                            .is_none_or(|q| csr.tree.nodes[q].e_type != FTSQUERY_NEAR);
                        if csr.tree.nodes[e].b_deferred && par_not_near {
                            let n = csr.tree.n_doc as u32;
                            for i_col in 0..n_col {
                                o[3 * i_phrase * n_col + i_col * 3 + 1] = n;
                                o[3 * i_phrase * n_col + i_col * 3 + 2] = n;
                            }
                            continue;
                        }
                        eval_gather_stats(csr, ctx, e)?;
                        let mi = csr.tree.nodes[e].a_mi.as_ref().unwrap();
                        for i_col in 0..n_col {
                            o[3 * i_phrase * n_col + i_col * 3 + 1] = mi[i_col * 3 + 1];
                            o[3 * i_phrase * n_col + i_col * 3 + 2] = mi[i_col * 3 + 2];
                        }
                    }
                    // sqlite3Fts3EvalTestDeferred(pCsr, &rc)
                    if csr.tree.root.is_some() {
                        csr.eval_test_deferred(ctx)?;
                    }
                }
                // fts3ExprLocalHitsCb
                for (i_phrase, &e) in nodes.iter().enumerate() {
                    let i_start = i_phrase * n_col * 3;
                    for i in 0..n_col {
                        let pl = eval_phrase_poslist(csr, ctx, e, i)?;
                        o[i_start + i * 3] = match pl {
                            Some(l) => {
                                let mut p = 0;
                                columnlist_count(&l, &mut p) as u32
                            }
                            None => 0,
                        };
                    }
                }
            }
        }
        let _ = b_fts4;
        off += slice_len;
    }
    Ok(())
}

/// `sqlite3Fts3Matchinfo` and `fts3GetMatchinfo` (fts3_snippet.c:1295, 1752)
fn matchinfo(csr: &mut Fts3Csr, ctx: &mut dyn VTabHostContext, z_arg: Option<Vec<u8>>) -> Result<Vec<u8>> {
    let z_format: Vec<u8> = match &z_arg {
        Some(z) => cstr(z).to_vec(),
        None => FTS3_MATCHINFO_DEFAULT.to_vec(),
    };
    if csr.tree.root.is_none() || !csr.has_expr {
        return Ok(Vec::new());
    }
    let (n_col, b_fts4, b_has_docsize) = {
        let p = lock(&csr.st);
        (p.az_column.len(), p.b_fts4, p.b_has_docsize)
    };
    let mut b_global = false;
    // "If there is cached matchinfo() data, but the format string for the cache does not
    // match the format string for this request, discard the cached data."
    if csr.mi_format.as_deref().is_some_and(|f| f != z_format.as_slice()) {
        csr.mi_format = None;
    }
    if csr.mi_format.is_none() {
        csr.n_phrase = {
            let nodes = phrase_nodes(&csr.tree);
            for (i, &e) in nodes.iter().enumerate() {
                csr.tree.nodes[e].i_phrase = i as i32;
            }
            nodes.len()
        };
        let mut n_matchinfo = 0usize;
        for &c in &z_format {
            let ok = matches!(c, FTS3_MATCHINFO_NPHRASE | FTS3_MATCHINFO_NCOL | FTS3_MATCHINFO_LCS
                | FTS3_MATCHINFO_HITS | FTS3_MATCHINFO_LHITS | FTS3_MATCHINFO_LHITS_BM)
                || (c == FTS3_MATCHINFO_NDOC && b_fts4)
                || (c == FTS3_MATCHINFO_AVGLENGTH && b_fts4)
                || (c == FTS3_MATCHINFO_LENGTH && b_has_docsize);
            if !ok {
                return Err(err(format!("unrecognized matchinfo request: {}", c as char)));
            }
            n_matchinfo += matchinfo_size(n_col, csr.n_phrase, c);
        }
        csr.mi_format = Some(z_format.clone());
        csr.mi_global = vec![0u32; n_matchinfo];
        b_global = true;
    }
    let mut out = csr.mi_global.clone();
    let n_phrase = csr.n_phrase;
    matchinfo_values(csr, ctx, b_global, n_phrase, &z_format, &mut out)?;
    if b_global {
        csr.mi_global = out.clone();
    }
    let mut blob = Vec::with_capacity(out.len() * 4);
    for v in out {
        blob.extend_from_slice(&v.to_le_bytes());
    }
    Ok(blob)
}
