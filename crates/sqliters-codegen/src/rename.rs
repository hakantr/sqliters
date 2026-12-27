//! The RenameToken list of alter.c: while a statement is parsed in PARSE_MODE_RENAME (ALTER
//! TABLE ... RENAME, renameParseSql), the parser records which token of the SQL text each
//! parse-tree element that holds a name came from, so that the rename functions can edit the
//! text in place (renameEditSql).
//!
//! C records the address of the element (an `Expr*`, the `zName` of an `IdList` item, the
//! `iPKey` field of a `Table`, ...). The port records a [`RenameKey`] that names the same
//! element in the parser's arenas.

use crate::consts::*;
use crate::tk::*;
use crate::sqliteint::*;
use crate::walker::{sqlite3_walk_expr, sqlite3_walk_expr_list, sqlite3_walk_select};

/// The parse-tree element a [`RenameToken`] belongs to (C: the pointer `RenameToken.p`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameKey {
    /// `Expr*` (tokenExpr, a TK_ID / TK_DOT operand)
    Expr(ExprId),
    /// `&pExpr->y.pTab` (resolve.c: the table of a column reference)
    ExprYTab(ExprId),
    /// `pList->a[i].zEName` (sqlite3ExprListSetName)
    EName(ExprListId, u32),
    /// `pList->a[i].zName` of an IdList (sqlite3IdListAppend)
    IdName(IdListId, u32),
    /// `pSrc->a[i].zName` (sqlite3SrcListAppend, parse.y)
    SrcName(SrcListId, u32),
    /// `pTab->zName` of the table being created (sqlite3StartTable)
    TableName(TableId),
    /// `pCol->zCnName` (sqlite3AddColumn)
    ColumnName(TableId, u32),
    /// `&pTab->iPKey` (sqlite3AddPrimaryKey of a single INTEGER column)
    TablePk(TableId),
    /// `pFKey->zTo` (sqlite3CreateForeignKey)
    FkTo(TableId, u32),
    /// `&pFKey->aCol[i]` (the child column of a foreign key)
    FkCol(TableId, u32, u32),
    /// `pFKey->aCol[i].zCol` (the parent column named by a foreign key)
    FkToCol(TableId, u32, u32),
    /// `pIndex->zName` of the index being created (CREATE INDEX)
    IndexName(IndexId),
    /// `pTrigger->table` of the trigger being parsed (sqlite3BeginTrigger; the port keeps
    /// that trigger in `Parse::new_trigger`, outside the arenas)
    TriggerTable,
}

/// `struct RenameToken`: the token `t` of the SQL text that the element `key` came from.
/// `key` is `None` once the element was unmapped (`sqlite3RenameTokenRemap(pParse, 0, p)`).
#[derive(Debug, Clone, Copy)]
pub struct RenameToken {
    pub key: Option<RenameKey>,
    pub t: Token,
}

impl Parse<'_> {
    /// `IN_SPECIAL_PARSE`-free check for the mode of the list: PARSE_MODE_UNMAP adds nothing.
    fn rename_unmapping(&self) -> bool {
        self.e_parse_mode == PARSE_MODE_UNMAP as u8
    }
}

/// `sqlite3RenameTokenMap(pParse, pPtr, pToken)`: remember that the parse-tree element `key`
/// was created using the token `t` (a new RenameToken at the head of `pParse->pRename`).
pub fn sqlite3_rename_token_map(p: &mut Parse, key: RenameKey, t: &Token) {
    if !p.rename_unmapping() {
        p.p_rename.push(RenameToken { key: Some(key), t: *t });
    }
}

/// `sqlite3RenameTokenRemap(pParse, pTo, pFrom)`: the token associated with `from` is
/// associated with `to` instead (`None`: with nothing). The list is searched from its head,
/// the most recent token first.
pub fn sqlite3_rename_token_remap(p: &mut Parse, to: Option<RenameKey>, from: RenameKey) {
    if let Some(tok) = p.p_rename.iter_mut().rev().find(|tok| tok.key == Some(from)) {
        tok.key = to;
    }
}

/// `renameTokenFind(pParse, pCtx, pPtr)`: the token associated with `key`, if any. With
/// `take`, the token leaves the parse object's list (C moves it to the RenameCtx list).
pub fn rename_token_find(p: &mut Parse, key: RenameKey, take: bool) -> Option<RenameToken> {
    let pos = p.p_rename.iter().rposition(|tok| tok.key == Some(key))?;
    if take {
        Some(p.p_rename.remove(pos))
    } else {
        Some(p.p_rename[pos])
    }
}

/// `renameUnmapExprCb(pWalker, pExpr)`
fn rename_unmap_expr_cb(p: &mut Parse, _w: &mut Walker, e: ExprId) -> i32 {
    sqlite3_rename_token_remap(p, None, RenameKey::Expr(e));
    if p.e(e).use_y_tab() {
        sqlite3_rename_token_remap(p, None, RenameKey::ExprYTab(e));
    }
    WRC_Continue
}

/// `unmapColumnIdlistNames(pParse, pIdList)`: unmap all tokens in the IdList.
fn unmap_column_idlist_names(p: &mut Parse, list: IdListId) {
    if list.is_null() {
        return;
    }
    for ii in 0..p.a_idlist[list.ix()].a.len() {
        sqlite3_rename_token_remap(p, None, RenameKey::IdName(list, ii as u32));
    }
}

/// `renameWalkWith(pWalker, pSelect)`: iterate through the Select objects that are part of the
/// WITH clauses attached to `sel`.
fn rename_walk_with(p: &mut Parse, w: &mut Walker, sel: SelectId) {
    let with = p.s(sel).p_with;
    if with.is_null() {
        return;
    }
    let first = p.a_with[with.ix()].a[0].p_select;
    let mut copy = WithId::NULL;
    if p.s(first).sel_flags & SF_Expanded == 0 {
        // Push a copy of the With object onto the with-stack. The original will be expanded
        // and resolved below, and the parser code that uses the with-stack fails if the Select
        // objects on it have already been expanded and resolved.
        let dup = crate::expr::sqlite3_with_dup(p, with);
        copy = crate::select::sqlite3_with_push(p, dup);
    }
    for i in 0..p.a_with[with.ix()].a.len() {
        let s = p.a_with[with.ix()].a[i].p_select;
        if copy.nn() {
            let nc = p.new_nc(NameContext::default());
            crate::select::sqlite3_select_prep(p, s, nc);
        }
        sqlite3_walk_select(p, w, s);
        let cols = p.a_with[with.ix()].a[i].p_cols;
        sqlite3_rename_exprlist_unmap(p, cols);
    }
    if copy.nn() && p.p_with == copy {
        p.p_with = p.a_with[copy.ix()].p_outer;
    }
}

/// `renameUnmapSelectCb(pWalker, p)`
fn rename_unmap_select_cb(p: &mut Parse, w: &mut Walker, sel: SelectId) -> i32 {
    if p.n_err != 0 {
        return WRC_Abort;
    }
    if p.s(sel).sel_flags & (SF_View | SF_CopyCte) != 0 {
        return WRC_Prune;
    }
    let elist = p.s(sel).p_e_list;
    if elist.nn() {
        for i in 0..p.l(elist).a.len() {
            let item = &p.l(elist).a[i];
            if item.z_e_name.is_some() && i32::from(item.e_e_name) == ENAME_NAME {
                sqlite3_rename_token_remap(p, None, RenameKey::EName(elist, i as u32));
            }
        }
    }
    let src = p.s(sel).p_src;
    if src.nn() {
        for i in 0..p.src(src).a.len() {
            sqlite3_rename_token_remap(p, None, RenameKey::SrcName(src, i as u32));
            let item = &p.src(src).a[i];
            if !item.is_using {
                let on = item.p_on;
                sqlite3_walk_expr(p, w, on);
            } else {
                let using = item.p_using;
                unmap_column_idlist_names(p, using);
            }
        }
    }
    rename_walk_with(p, w, sel);
    WRC_Continue
}

/// `sqlite3RenameExprUnmap(pParse, pExpr)`: remove all nodes that are part of expression `e`
/// from the rename list.
pub fn sqlite3_rename_expr_unmap(p: &mut Parse, e: ExprId) {
    let mode = p.e_parse_mode;
    let mut w = Walker {
        x_expr_callback: Some(rename_unmap_expr_cb),
        x_select_callback: Some(rename_unmap_select_cb),
        has_parse: true,
        ..Walker::default()
    };
    p.e_parse_mode = PARSE_MODE_UNMAP as u8;
    sqlite3_walk_expr(p, &mut w, e);
    p.e_parse_mode = mode;
}

/// `sqlite3RenameExprlistUnmap(pParse, pEList)`: remove all nodes that are part of
/// expression-list `list` from the rename list.
pub fn sqlite3_rename_exprlist_unmap(p: &mut Parse, list: ExprListId) {
    if list.is_null() {
        return;
    }
    let mut w = Walker {
        x_expr_callback: Some(rename_unmap_expr_cb),
        has_parse: true,
        ..Walker::default()
    };
    sqlite3_walk_expr_list(p, &mut w, list);
    for i in 0..p.l(list).a.len() {
        if i32::from(p.l(list).a[i].e_e_name) == ENAME_NAME {
            sqlite3_rename_token_remap(p, None, RenameKey::EName(list, i as u32));
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The rename functions of alter.c (sqlite_rename_column, sqlite_rename_table,
// sqlite_rename_quotefix, sqlite_rename_test, sqlite_drop_column)
// ---------------------------------------------------------------------------------------------

/// `struct RenameCtx`: the tokens a rename walk collects (C: `pWalker->u.pRename`; the port
/// keeps it in `Parse::rename_ctx`, where the walker callbacks can reach it).
#[derive(Debug, Clone, Default)]
pub struct RenameCtx {
    /// `pList`: the tokens to overwrite (C's list head is the last element)
    pub p_list: Vec<RenameToken>,
    /// `iCol`: index of the column being renamed
    pub i_col: i32,
    /// `pTab`: the table being ALTERed
    pub p_tab: TableId,
    /// `zErr`: an error found by the walk
    pub z_err: Option<String>,
}

/// One argument of an alter.c SQL function, as the function reads it.
#[derive(Debug, Clone, Default)]
pub struct FuncArg {
    /// `sqlite3_value_text(argv[i])` (None: SQL NULL)
    pub text: Option<String>,
    /// `sqlite3_value_int(argv[i])`
    pub int: i64,
    /// `sqlite3_value_type(argv[i])` (SQLITE_INTEGER, SQLITE_FLOAT, SQLITE_TEXT, SQLITE_BLOB or
    /// SQLITE_NULL)
    pub value_type: i32,
}

/// What an alter.c SQL function leaves in its `sqlite3_context`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FuncOutcome {
    /// No result was set: NULL
    Null,
    /// `sqlite3_result_text()`
    Text(String),
    /// `sqlite3_result_int()`
    Int(i64),
    /// `sqlite3_result_value(context, argv[i])`
    Arg(usize),
    /// `sqlite3_result_error(context, zErr, -1)`
    Error(String),
    /// `sqlite3_result_error_code(context, rc)`
    ErrorCode(i32),
    /// `sqlite3_result_error(context, zErr, -1)` and then `sqlite3_result_error_code(context,
    /// rc)`: code `rc` with the message
    ErrorWith(i32, String),
    /// The port does not do all of C's work for this input yet (`Parse::unsupported`): the
    /// statement must not run on the C path.
    Unsupported(&'static str),
}

/// `renameTokenFind(pParse, pCtx, pPtr)` with a RenameCtx: the token associated with `key`
/// moves from the parse object's list to the head of `Parse::rename_ctx`'s list.
fn rename_token_find_ctx(p: &mut Parse, key: RenameKey) {
    if let Some(tok) = rename_token_find(p, key, true) {
        p.rename_ctx.p_list.push(tok);
    }
}

/// `sqlite3FindDbName(db, zName)`: the index of the database named `z_name`, or -1. "main" is
/// always an acceptable alias for the primary database.
fn find_db_name(p: &Parse, z_name: &str) -> i32 {
    for i in (0..p.db.a_db.len()).rev() {
        if p.db.a_db[i].z_db_s_name.eq_ignore_ascii_case(z_name) {
            return i as i32;
        }
        if i == 0 && z_name.eq_ignore_ascii_case("main") {
            return 0;
        }
    }
    -1
}

/// `renameColumnJoinCheck(pParse, pCtx, pSrc)`: check the joins in `src` for a USING clause
/// or a NATURAL join that involves the column being renamed. Renaming such a column could
/// change the meaning of the join, so record an error message in the RenameCtx. A USING(x)
/// term, and a NATURAL join, names a column in the table on its right and in the first table
/// on its left that has such a column. The column is involved if either of those tables is
/// the one being altered.
fn rename_column_join_check(p: &mut Parse, src: SrcListId) {
    let ctx_tab = p.rename_ctx.p_tab;
    if src.is_null() || ctx_tab.is_null() {
        return;
    }
    let z_old = p.tab(ctx_tab).a_col[p.rename_ctx.i_col as usize].z_cn_name.clone();
    for i in 1..p.src(src).a.len() {
        let (is_using, using, item_tab, is_nat) = {
            let it = &p.src(src).a[i];
            (it.is_using, it.p_using, it.p_s_tab, it.is_synth_using)
        };
        if !is_using {
            continue;
        }
        if !p.a_idlist[using.ix()].a.iter().any(|n| n.eq_ignore_ascii_case(&z_old)) {
            continue;
        }
        let mut left = TableId::NULL;
        for j in 0..i {
            left = p.src(src).a[j].p_s_tab;
            // (fd07996) a table with no columns comes from a CTE that failed to resolve
            if left.nn() && !p.tab(left).a_col.is_empty() && crate::resolve::sqlite3_column_index(p, left, &z_old) >= 0 {
                break;
            }
        }
        if item_tab == ctx_tab || left == ctx_tab {
            let (z_prep, z_name) = if p.p_new_table.nn() {
                (if is_nat { "in VIEW" } else { "of VIEW" }, p.tab(p.p_new_table).z_name.clone())
            } else {
                ("within TRIGGER", p.new_trigger.as_ref().and_then(|t| t.z_name.clone()).unwrap_or_default())
            };
            let what = if is_nat { "participates in a NATURAL JOIN" } else { "appears in a USING clause" };
            // alter.c:1133: sqlite3MPrintf(pParse->db, "cannot rename %s because it %s %s %s", ...)
            p.rename_ctx.z_err = p.vmprintf("cannot rename %s because it %s %s %s", &sqliters_vdbe::pf![z_old, what, z_prep, z_name]).map(|b| String::from_utf8_lossy(&b).into_owned());
            return;
        }
    }
}

/// `renameColumnSelectCb(pWalker, p)`: a Walker select callback that checks the joins of the
/// SELECT and walks its WITH clause.
fn rename_column_select_cb(p: &mut Parse, w: &mut Walker, sel: SelectId) -> i32 {
    if p.s(sel).sel_flags & (SF_View | SF_CopyCte) != 0 {
        return WRC_Prune;
    }
    let src = p.s(sel).p_src;
    rename_column_join_check(p, src);
    rename_walk_with(p, w, sel);
    WRC_Continue
}

/// `renameColumnExprCb(pWalker, pExpr)`: for every TK_COLUMN node in the expression tree,
/// search to see if the column being referenced is the column being renamed by an ALTER
/// TABLE statement. If it is, then attach its associated RenameToken object to the list of
/// RenameToken objects being constructed in the RenameCtx.
fn rename_column_expr_cb(p: &mut Parse, _w: &mut Walker, e: ExprId) -> i32 {
    let (i_col, tab) = (p.rename_ctx.i_col, p.rename_ctx.p_tab);
    let (op, c, y_tab) = (p.e(e).op, p.e(e).i_column as i32, p.e(e).y_tab);
    if op == TK_TRIGGER && c == i_col && p.p_trigger_tab == tab {
        rename_token_find_ctx(p, RenameKey::Expr(e));
    } else if op == TK_COLUMN && c == i_col && tab == y_tab {
        rename_token_find_ctx(p, RenameKey::Expr(e));
    }
    WRC_Continue
}

/// `renameColumnTokenNext(pCtx)`: return the "last" RenameToken in the RenameCtx and remove it
/// from the RenameCtx. "Last" means the last RenameToken encountered when the input SQL is
/// parsed from left to right. Repeated calls to this routine return all column name tokens
/// in the order that they are encountered in the SQL statement.
fn rename_column_token_next(ctx: &mut RenameCtx) -> RenameToken {
    let n = ctx.p_list.len();
    let mut best = n - 1;
    for i in (0..n - 1).rev() {
        if ctx.p_list[i].t.z > ctx.p_list[best].t.z {
            best = i;
        }
    }
    ctx.p_list.remove(best)
}

/// `renameColumnParseError(pCtx, zWhen, pType, pObject, pParse)`: an error occurred while
/// parsing or otherwise processing a database object as part of an ALTER TABLE RENAME
/// program. The error message emitted by the sub-routine is currently stored in
/// pParse->zErrMsg. This function adds context to the error message.
fn rename_column_parse_error(p: &Parse, z_when: &str, z_type: Option<&str>, z_object: Option<&str>) -> FuncOutcome {
    if p.rc == SQLITE_NOMEM {
        return FuncOutcome::ErrorCode(SQLITE_NOMEM);
    }
    // alter.c:1245: sqlite3MPrintf(db, "error in %s %s%s%s: %s", ...) (NULL after TOOBIG; at run time
    // db->pParse is NULL so sqlite3ErrorToParser() has no effect)
    let lim = usize::try_from(p.db.a_limit[SQLITE_LIMIT_LENGTH as usize]).unwrap_or(0);
    match sqliters_vdbe::printf::sqlite3_vmprintf(
        b"error in %s %s%s%s: %s",
        &sqliters_vdbe::pf![z_type.unwrap_or(""), z_object.unwrap_or(""), if z_when.is_empty() { "" } else { " " }, z_when, p.z_err_msg.as_deref().unwrap_or("")],
        lim,
    ) {
        Ok(b) => FuncOutcome::Error(String::from_utf8_lossy(&b).into_owned()),
        Err(e) if e == sqliters_vdbe::printf::ACC_NOMEM => FuncOutcome::ErrorCode(SQLITE_NOMEM),
        Err(_) => FuncOutcome::Error(String::new()),
    }
}

/// `renameColumnElistNames(pParse, pCtx, pEList, zOld)`: for each name in the expression-list
/// `list` that matches `z_old`, extract the corresponding rename-token from the parse object
/// and add it to the RenameCtx.
fn rename_column_elist_names(p: &mut Parse, list: ExprListId, z_old: &str) {
    if list.is_null() {
        return;
    }
    for i in 0..p.l(list).a.len() {
        let item = &p.l(list).a[i];
        if i32::from(item.e_e_name) == ENAME_NAME && item.z_e_name.as_deref().is_some_and(|z| z.eq_ignore_ascii_case(z_old)) {
            rename_token_find_ctx(p, RenameKey::EName(list, i as u32));
        }
    }
}

/// `renameColumnIdlistNames(pParse, pCtx, pIdList, zOld)`: for each name in the id-list
/// `list` that matches `z_old`, extract the corresponding rename-token from the parse object
/// and add it to the RenameCtx.
fn rename_column_idlist_names(p: &mut Parse, list: IdListId, z_old: &str) {
    if list.is_null() {
        return;
    }
    for i in 0..p.a_idlist[list.ix()].a.len() {
        if p.a_idlist[list.ix()].a[i].eq_ignore_ascii_case(z_old) {
            rename_token_find_ctx(p, RenameKey::IdName(list, i as u32));
        }
    }
}

/// `renameParseSql(p, zDb, db, zSql, bTemp)`: parse the SQL statement of the parse object in
/// PARSE_MODE_RENAME, as if it was read from the schema of database `z_db` (or of the temp
/// database).
fn rename_parse_sql(p: &mut Parse, z_db: &str, b_temp: bool) -> i32 {
    if p.z_sql.len() < 7 || !p.z_sql.as_bytes()[..7].eq_ignore_ascii_case(b"CREATE ") {
        return SQLITE_CORRUPT;
    }
    p.init_i_db = if b_temp { 1 } else { find_db_name(p, z_db).max(0) as usize };
    p.e_parse_mode = PARSE_MODE_RENAME as u8;
    p.n_query_loop = 1;
    let flags = p.db.flags;
    p.db.flags |= SQLITE_Comments;
    let mut rc = crate::tokenize::sqlite3_run_parser(p);
    if rc != SQLITE_OK && p.rc != SQLITE_OK {
        rc = p.rc;
    }
    p.db.flags = flags;
    if rc == SQLITE_OK && p.p_new_table.is_null() && p.p_new_index.is_empty() && p.new_trigger.is_none() {
        rc = SQLITE_CORRUPT;
    }
    p.init_i_db = 0;
    rc
}

/// `renameEditSql(pCtx, pRename, zSql, zNew, bQuote)`: edit SQL statement `z_sql`, replacing
/// each token of the RenameCtx with the text of `z_new`. If `b_quote` is true, then `z_new`
/// is always quoted first. With no `z_new`, each token (a double-quoted string) is replaced
/// by a single-quoted version of itself.
fn rename_edit_sql(ctx: &mut RenameCtx, z_sql: &str, z_new: Option<&str>, b_quote: bool, limit: usize) -> FuncOutcome {
    let sql = z_sql.as_bytes();
    // zQuot: a quoted copy of the identifier zNew, followed by a space
    // alter.c:1393 `zQuot = sqlite3MPrintf(db, "\"%w\" ", zNew); if( zQuot==0 ) return SQLITE_NOMEM;` (TOOBIG is NULL)
    let z_quot = match z_new {
        None => None,
        Some(z) => match sqliters_vdbe::printf::sqlite3_vmprintf(b"\"%w\" ", &sqliters_vdbe::pf![z], limit) {
            Ok(b) => Some(String::from_utf8_lossy(&b).into_owned()),
            Err(_) => return FuncOutcome::ErrorCode(7),
        },
    };
    let mut out = sql.to_vec();
    while !ctx.p_list.is_empty() {
        let best = rename_column_token_next(ctx);
        let (tz, tn) = (best.t.z as usize, best.t.n as usize);
        let next = sql.get(tz + tn).copied().unwrap_or(0);
        let replace: Vec<u8> = if let (Some(z_new), Some(z_quot)) = (z_new, z_quot.as_deref()) {
            if !b_quote && crate::tokenize::id_char(sql.get(tz).copied().unwrap_or(0)) {
                z_new.as_bytes().to_vec()
            } else {
                let n_quot = z_quot.len() - 1;
                let n = if next == b'"' { n_quot + 1 } else { n_quot };
                z_quot.as_bytes()[..n].to_vec()
            }
        } else {
            // Dequote the double-quoted token. Then requote it again, this time using single
            // quotes. If the character immediately following the original token within the
            // input SQL was a single quote ('), then add another space after the new,
            // single-quoted version of the token. This is so that (SELECT "string"'alias')
            // maps to (SELECT 'string' 'alias'), and not (SELECT 'string''alias').
            let tok = String::from_utf8_lossy(&sql[tz..tz + tn]).into_owned();
            let z = crate::util::sqlite3_dequote(&tok);
            format!("'{}'{}", z.replace('\'', "''"), if next == b'\'' { " " } else { "" }).into_bytes()
        };
        out.splice(tz..tz + tn, replace);
    }
    // sqlite3_result_text(pCtx, zOut, -1, ...): the text up to its first NUL
    if let Some(nul) = out.iter().position(|&c| c == 0) {
        out.truncate(nul);
    }
    FuncOutcome::Text(String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

/// `renameSetENames(pEList, val)`: set all `e_e_name` fields of the expression-list to `val`.
fn rename_set_e_names(p: &mut Parse, list: ExprListId, val: i32) {
    if list.nn() {
        for it in p.lm(list).a.iter_mut() {
            it.e_e_name = (val & 0x3) as u8;
        }
    }
}

/// `renameHideTarget(db, pSrc)`: `src` is a copy of the FROM clause of a trigger step. The
/// first entry is the target table of the step. For an UPDATE-FROM step the remaining
/// entries are a nested subquery at runtime, so their ON and USING clauses and NATURAL joins
/// do not see the target. Mimic that by moving the target to the end of `src` and by
/// deleting the ON clauses.
fn rename_hide_target(p: &mut Parse, src: SrcListId) {
    let l = &mut p.srcm(src).a;
    l.rotate_left(1);
    for it in l.iter_mut() {
        if !it.is_using {
            it.p_on = ExprId::NULL;
        }
    }
}

/// `renameResolveTrigger(pParse)`: resolve all symbols in the trigger at
/// `Parse::new_trigger`. Return SQLITE_OK if successful. Otherwise, return an SQLite error
/// code and leave an error message in the Parse object.
fn rename_resolve_trigger(p: &mut Parse) -> i32 {
    let trig = p.new_trigger.clone().expect("the trigger being renamed");
    let snc = p.new_nc(NameContext::default());
    let mut rc = SQLITE_OK;
    let z_tab_db = p.db.a_db[trig.i_tab_schema.max(0) as usize].z_db_s_name.clone();
    p.p_trigger_tab = crate::schema::sqlite3_find_table(p, &trig.table, Some(&z_tab_db));
    p.e_trigger_op = trig.op;
    if p.p_trigger_tab.nn() {
        let t = p.p_trigger_tab;
        rc = (crate::select::sqlite3_view_get_column_names(p, t) != 0) as i32;
    }

    // Resolve symbols in WHEN clause
    if rc == SQLITE_OK && trig.p_when.nn() {
        rc = crate::resolve::sqlite3_resolve_expr_names(p, snc, trig.p_when);
    }

    for step in &trig.step_list {
        if rc != SQLITE_OK {
            break;
        }
        if step.p_select.nn() {
            crate::select::sqlite3_select_prep(p, step.p_select, snc);
            if p.n_err != 0 {
                rc = p.rc;
            }
        }
        if rc == SQLITE_OK && step.p_src.nn() {
            let src = crate::expr::sqlite3_src_list_dup(p, step.p_src, 0);
            rename_hide_target(p, src);
            let sel = crate::select::sqlite3_select_new(
                p,
                step.p_expr_list,
                src,
                ExprId::NULL,
                ExprListId::NULL,
                ExprId::NULL,
                ExprListId::NULL,
                0,
                ExprId::NULL,
            );
            // pStep->pExprList contains an expression-list used for an UPDATE statement. So the
            // a[].zEName values are the RHS of the "<col> = <expr>" clauses of the UPDATE
            // statement. So, before running SelectPrep(), change all the eEName values in
            // pStep->pExprList to ENAME_SPAN (from their current value of ENAME_NAME). This is
            // to prevent any ids in ON() clauses that are part of pSrc from being incorrectly
            // resolved against the a[].zEName values as if they were column aliases.
            rename_set_e_names(p, step.p_expr_list, ENAME_SPAN);
            crate::select::sqlite3_select_prep(p, sel, NcId::NULL);
            rename_set_e_names(p, step.p_expr_list, ENAME_NAME);
            rc = if p.n_err != 0 { SQLITE_ERROR } else { SQLITE_OK };
            if step.p_expr_list.nn() {
                p.sm(sel).p_e_list = ExprListId::NULL;
            }
            p.sm(sel).p_src = SrcListId::NULL;

            p.ncm(snc).p_src_list = src;
            for i in 0..p.src(step.p_src).a.len() {
                if rc != SQLITE_OK {
                    break;
                }
                let (sub, is_using, on, is_tab_func, func_arg) = {
                    let it = &p.src(step.p_src).a[i];
                    (
                        if it.is_subquery { it.p_subq.as_ref().map_or(SelectId::NULL, |q| q.p_select) } else { SelectId::NULL },
                        it.is_using,
                        it.p_on,
                        it.is_tab_func,
                        it.p_func_arg,
                    )
                };
                if sub.nn() {
                    crate::select::sqlite3_select_prep(p, sub, NcId::NULL);
                }
                if !is_using {
                    // The ON clause does not see the target, which is last
                    let last = p.srcm(src).a.pop();
                    rc = crate::resolve::sqlite3_resolve_expr_names(p, snc, on);
                    if let Some(last) = last {
                        p.srcm(src).a.push(last);
                    }
                }
                if is_tab_func {
                    rc = crate::resolve::sqlite3_resolve_expr_list_names(p, snc, func_arg);
                }
            }
            if rc == SQLITE_OK && step.p_where.nn() {
                rc = crate::resolve::sqlite3_resolve_expr_names(p, snc, step.p_where);
            }
            if rc == SQLITE_OK {
                rc = crate::resolve::sqlite3_resolve_expr_list_names(p, snc, step.p_expr_list);
            }
            let mut up = step.p_upsert;
            while up.nn() && rc == SQLITE_OK {
                p.upm(up).p_upsert_src = src;
                {
                    let nc = p.ncm(snc);
                    nc.p_upsert = up;
                    nc.nc_flags = NC_UUpsert;
                }
                let u = p.up(up).clone();
                rc = crate::resolve::sqlite3_resolve_expr_list_names(p, snc, u.p_upsert_target);
                if rc == SQLITE_OK {
                    rc = crate::resolve::sqlite3_resolve_expr_list_names(p, snc, u.p_upsert_set);
                }
                if rc == SQLITE_OK {
                    rc = crate::resolve::sqlite3_resolve_expr_names(p, snc, u.p_upsert_where);
                }
                if rc == SQLITE_OK {
                    rc = crate::resolve::sqlite3_resolve_expr_names(p, snc, u.p_upsert_target_where);
                }
                p.ncm(snc).nc_flags = 0;
                up = u.p_next_upsert;
            }
            p.ncm(snc).p_src_list = SrcListId::NULL;
        }
    }
    rc
}

/// `renameWalkTrigger(pWalker, pTrigger)`: invoke sqlite3WalkExpr() or sqlite3WalkSelect() on
/// all Select or Expr objects that are part of the trigger at `Parse::new_trigger`.
fn rename_walk_trigger(p: &mut Parse, w: &mut Walker) {
    let trig = p.new_trigger.clone().expect("the trigger being renamed");

    // Find tokens to edit in WHEN clause
    sqlite3_walk_expr(p, w, trig.p_when);

    // Find tokens to edit in trigger steps
    for step in &trig.step_list {
        sqlite3_walk_select(p, w, step.p_select);
        sqlite3_walk_expr(p, w, step.p_where);
        sqlite3_walk_expr_list(p, w, step.p_expr_list);
        let mut up = step.p_upsert;
        while up.nn() {
            let u = p.up(up).clone();
            sqlite3_walk_expr_list(p, w, u.p_upsert_target);
            sqlite3_walk_expr_list(p, w, u.p_upsert_set);
            sqlite3_walk_expr(p, w, u.p_upsert_where);
            sqlite3_walk_expr(p, w, u.p_upsert_target_where);
            up = u.p_next_upsert;
        }
        if step.p_src.nn() {
            for i in 0..p.src(step.p_src).a.len() {
                let (sub, is_tab_func, func_arg, is_using, on) = {
                    let it = &p.src(step.p_src).a[i];
                    (
                        if it.is_subquery { it.p_subq.as_ref().map_or(SelectId::NULL, |q| q.p_select) } else { SelectId::NULL },
                        it.is_tab_func,
                        it.p_func_arg,
                        it.is_using,
                        it.p_on,
                    )
                };
                if sub.nn() {
                    sqlite3_walk_select(p, w, sub);
                }
                if is_tab_func {
                    sqlite3_walk_expr_list(p, w, func_arg);
                }
                if !is_using {
                    sqlite3_walk_expr(p, w, on);
                }
            }
        }
    }
}

/// The walker of a rename function (`sWalker` with `pParse` set)
fn rename_walker(
    x_expr: fn(&mut Parse, &mut Walker, ExprId) -> i32,
    x_select: fn(&mut Parse, &mut Walker, SelectId) -> i32,
) -> Walker {
    Walker { x_expr_callback: Some(x_expr), x_select_callback: Some(x_select), has_parse: true, ..Walker::default() }
}

/// The foreign keys of `tab` with the ordinal the rename tokens use for each (how many the
/// table had before it; the list grows at its head).
fn fkeys_with_ordinal(p: &Parse, tab: TableId) -> Vec<(u32, FKey)> {
    let n = p.tab(tab).p_fkey.len();
    p.tab(tab).p_fkey.iter().enumerate().map(|(j, fk)| ((n - 1 - j) as u32, fk.clone())).collect()
}

/// `renameColumnFunc(context, NotUsed, argv)`: SQL function
///
///     sqlite_rename_column(SQL,TYPE,OBJ,DB,TABLE,COL,NEWNAME,QUOTE,TEMP)
///
/// Do a column rename operation on the CREATE statement given in SQL. The COL-th column
/// (left-most is 0) of table TABLE is renamed into NEWNAME. The name should be quoted if
/// QUOTE is true. This function is used internally by the ALTER TABLE RENAME COLUMN command.
pub fn sqlite_rename_column(db: Db<'_>, argv: &[FuncArg]) -> FuncOutcome {
    let (Some(z_sql), Some(z_table), Some(z_new)) = (&argv[0].text, &argv[4].text, &argv[6].text) else {
        return FuncOutcome::Null;
    };
    let z_db = argv[3].text.clone();
    let i_col = argv[5].int as i32;
    let b_quote = argv[7].int as i32 != 0;
    let b_temp = argv[8].int as i32 != 0;
    if i_col < 0 {
        return FuncOutcome::Null;
    }
    let mut p = Parse::new(db, z_sql);
    p.db.x_auth = false;
    p.adopt_schema_cache();
    crate::schema::sqlite3_read_schema(&mut p);
    let tab = crate::schema::sqlite3_find_table(&mut p, z_table, z_db.as_deref());
    if tab.is_null() || i_col as usize >= p.tab(tab).a_col.len() {
        return FuncOutcome::Null;
    }
    let z_old = p.tab(tab).a_col[i_col as usize].z_cn_name.clone();
    p.rename_ctx = RenameCtx { i_col, ..RenameCtx::default() };

    let mut rc = rename_parse_sql(&mut p, z_db.as_deref().unwrap_or(""), b_temp);

    // Find tokens that need to be replaced.
    let mut w = rename_walker(rename_column_expr_cb, rename_column_select_cb);
    p.rename_ctx.p_tab = tab;
    'done: {
        if rc != SQLITE_OK {
            break 'done;
        }
        if p.p_new_table.nn() {
            let new_tab = p.p_new_table;
            if p.tab(new_tab).is_view() {
                let sel = p.tab(new_tab).p_select;
                p.sm(sel).sel_flags &= !SF_View;
                p.rc = SQLITE_OK;
                crate::select::sqlite3_select_prep(&mut p, sel, NcId::NULL);
                rc = p.rc;
                if rc == SQLITE_OK {
                    sqlite3_walk_select(&mut p, &mut w, sel);
                }
                if rc != SQLITE_OK {
                    break 'done;
                }
            } else if p.tab(new_tab).is_ordinary() {
                // A regular table
                let b_fk_only = !z_table.eq_ignore_ascii_case(&p.tab(new_tab).z_name);
                p.rename_ctx.p_tab = new_tab;
                if !b_fk_only {
                    if (i_col as usize) < p.tab(new_tab).a_col.len() {
                        rename_token_find_ctx(&mut p, RenameKey::ColumnName(new_tab, i_col as u32));
                    }
                    if i_col == p.tab(new_tab).i_p_key as i32 {
                        rename_token_find_ctx(&mut p, RenameKey::TablePk(new_tab));
                    }
                    let check = p.tab(new_tab).p_check;
                    sqlite3_walk_expr_list(&mut p, &mut w, check);
                    for ix in p.tab(new_tab).p_index.clone() {
                        let l = p.idx(ix).a_col_expr;
                        sqlite3_walk_expr_list(&mut p, &mut w, l);
                    }
                    for ix in p.p_new_index.clone().into_iter().rev() {
                        let l = p.idx(ix).a_col_expr;
                        sqlite3_walk_expr_list(&mut p, &mut w, l);
                    }
                    for i in 0..p.tab(new_tab).a_col.len() {
                        let e = crate::build_tab::sqlite3_column_expr(&p, new_tab, i);
                        sqlite3_walk_expr(&mut p, &mut w, e);
                    }
                }
                for (ord, fk) in fkeys_with_ordinal(&p, new_tab) {
                    for (i, (i_from, z_col)) in fk.a_col.iter().enumerate() {
                        if !b_fk_only && *i_from == i_col {
                            rename_token_find_ctx(&mut p, RenameKey::FkCol(new_tab, ord, i as u32));
                        }
                        if fk.z_to.eq_ignore_ascii_case(z_table) && z_col.as_deref().is_some_and(|c| c.eq_ignore_ascii_case(&z_old)) {
                            rename_token_find_ctx(&mut p, RenameKey::FkToCol(new_tab, ord, i as u32));
                        }
                    }
                }
            }
        } else if let Some(&ix) = p.p_new_index.last() {
            let (l, wh) = (p.idx(ix).a_col_expr, p.idx(ix).p_part_idx_where);
            sqlite3_walk_expr_list(&mut p, &mut w, l);
            sqlite3_walk_expr(&mut p, &mut w, wh);
        } else {
            // A trigger
            rc = rename_resolve_trigger(&mut p);
            if rc != SQLITE_OK {
                break 'done;
            }
            let trig = p.new_trigger.clone().expect("trigger");
            for step in &trig.step_list {
                if step.p_src.nn() {
                    let target = crate::schema::sqlite3_locate_table_item(&mut p, 0, step.p_src, 0);
                    if target == tab {
                        let mut up = step.p_upsert;
                        while up.nn() {
                            let set = p.up(up).p_upsert_set;
                            rename_column_elist_names(&mut p, set, &z_old);
                            up = p.up(up).p_next_upsert;
                        }
                        rename_column_idlist_names(&mut p, step.p_id_list, &z_old);
                        rename_column_elist_names(&mut p, step.p_expr_list, &z_old);
                    }
                }
            }

            // Find tokens to edit in UPDATE OF clause
            if p.p_trigger_tab == tab {
                rename_column_idlist_names(&mut p, trig.p_columns, &z_old);
            }

            // Find tokens to edit in various expressions and selects
            rename_walk_trigger(&mut p, &mut w);
        }

        if let Some(why) = p.unsupported {
            return FuncOutcome::Unsupported(why);
        }
        if let Some(e) = p.rename_ctx.z_err.take() {
            return FuncOutcome::Error(e);
        }
        let mut ctx = std::mem::take(&mut p.rename_ctx);
        return rename_edit_sql(&mut ctx, z_sql, Some(z_new), b_quote, usize::try_from(p.db.a_limit[SQLITE_LIMIT_LENGTH as usize]).unwrap_or(0));
    }

    // renameColumnFunc_done:
    if let Some(why) = p.unsupported {
        return FuncOutcome::Unsupported(why);
    }
    if rc == SQLITE_ERROR && crate::build::sqlite3_writable_schema(&p) {
        FuncOutcome::Arg(0)
    } else if p.z_err_msg.is_some() {
        rename_column_parse_error(&p, "", argv[1].text.as_deref(), argv[2].text.as_deref())
    } else {
        FuncOutcome::ErrorCode(rc)
    }
}

/// `renameTableExprCb(pWalker, pExpr)`: Walker expression callback used by "RENAME TABLE".
fn rename_table_expr_cb(p: &mut Parse, _w: &mut Walker, e: ExprId) -> i32 {
    if p.e(e).op == TK_COLUMN && p.rename_ctx.p_tab == p.e(e).y_tab {
        rename_token_find_ctx(p, RenameKey::ExprYTab(e));
    }
    WRC_Continue
}

/// `renameTableSelectCb(pWalker, pSelect)`: Walker select callback used by "RENAME TABLE".
fn rename_table_select_cb(p: &mut Parse, w: &mut Walker, sel: SelectId) -> i32 {
    if p.s(sel).sel_flags & (SF_View | SF_CopyCte) != 0 {
        return WRC_Prune;
    }
    let src = p.s(sel).p_src;
    if src.is_null() {
        return WRC_Abort;
    }
    for i in 0..p.src(src).a.len() {
        if p.src(src).a[i].p_s_tab == p.rename_ctx.p_tab {
            rename_token_find_ctx(p, RenameKey::SrcName(src, i as u32));
        }
    }
    rename_walk_with(p, w, sel);
    WRC_Continue
}

/// `renameTriggerSrcTab(db, pItem)`: the table that the `i`-th item of the pSrc list of an
/// INSERT, UPDATE or DELETE trigger step refers to, or NULL.
fn rename_trigger_src_tab(p: &mut Parse, src: SrcListId, i: usize) -> TableId {
    let (z_name, z_db) = {
        let it = &p.src(src).a[i];
        let z_db = if it.fixed_schema {
            p.db.a_db.get(it.i_fixed_db.max(0) as usize).map(|d| d.z_db_s_name.clone())
        } else {
            it.z_database.clone()
        };
        (it.z_name.clone().unwrap_or_default(), z_db)
    };
    crate::schema::sqlite3_find_table(p, &z_name, z_db.as_deref())
}

/// `renameTableFunc(context, NotUsed, argv)`: SQL function
///
///     sqlite_rename_table(DB,TYPE,OBJ,SQL,OLD,NEW,TEMP)
///
/// used by the ALTER TABLE ... RENAME command to modify the schema statement SQL so that it
/// refers to table NEW instead of table OLD.
pub fn sqlite_rename_table(db: Db<'_>, argv: &[FuncArg]) -> FuncOutcome {
    let (Some(z_db), Some(z_input), Some(z_old), Some(z_new)) = (&argv[0].text, &argv[3].text, &argv[4].text, &argv[5].text)
    else {
        return FuncOutcome::Null;
    };
    let b_temp = argv[6].int as i32 != 0;
    let b_quote = true;
    let mut p = Parse::new(db, z_input);
    p.db.x_auth = false;
    p.adopt_schema_cache();
    crate::schema::sqlite3_read_schema(&mut p);
    let old_tab = crate::schema::sqlite3_find_table(&mut p, z_old, Some(z_db));
    p.rename_ctx = RenameCtx { p_tab: old_tab, ..RenameCtx::default() };
    let mut w = rename_walker(rename_table_expr_cb, rename_table_select_cb);

    let mut rc = rename_parse_sql(&mut p, z_db, b_temp);

    if rc == SQLITE_OK {
        let is_legacy = p.db.flags & SQLITE_LegacyAlter != 0;
        if p.p_new_table.nn() {
            let tab = p.p_new_table;
            if p.tab(tab).is_view() {
                if !is_legacy {
                    let sel = p.tab(tab).p_select;
                    let nc = p.new_nc(NameContext::default());
                    p.sm(sel).sel_flags &= !SF_View;
                    crate::select::sqlite3_select_prep(&mut p, sel, nc);
                    if p.n_err != 0 {
                        rc = p.rc;
                    } else {
                        sqlite3_walk_select(&mut p, &mut w, sel);
                    }
                }
            } else {
                // Modify any FK definitions to point to the new table.
                if (!is_legacy || p.db.flags & SQLITE_ForeignKeys != 0) && !p.tab(tab).is_virtual() {
                    for (ord, fk) in fkeys_with_ordinal(&p, tab) {
                        if fk.z_to.eq_ignore_ascii_case(z_old) {
                            rename_token_find_ctx(&mut p, RenameKey::FkTo(tab, ord));
                        }
                    }
                }

                // If this is the table being altered, fix any table refs in CHECK expressions.
                // Also update the name that appears right after the "CREATE [VIRTUAL] TABLE"
                // bit.
                if z_old.eq_ignore_ascii_case(&p.tab(tab).z_name) {
                    p.rename_ctx.p_tab = tab;
                    if !is_legacy {
                        let check = p.tab(tab).p_check;
                        sqlite3_walk_expr_list(&mut p, &mut w, check);
                    }
                    rename_token_find_ctx(&mut p, RenameKey::TableName(tab));
                }
            }
        } else if let Some(&ix) = p.p_new_index.last() {
            rename_token_find_ctx(&mut p, RenameKey::IndexName(ix));
            if !is_legacy {
                let wh = p.idx(ix).p_part_idx_where;
                sqlite3_walk_expr(&mut p, &mut w, wh);
            }
        } else {
            let trig = p.new_trigger.clone().expect("trigger");
            let ctx_tab = p.rename_ctx.p_tab;
            if trig.table.eq_ignore_ascii_case(z_old) && ctx_tab.nn() && p.tab(ctx_tab).i_db == trig.i_tab_schema {
                rename_token_find_ctx(&mut p, RenameKey::TriggerTable);
            }
            if !is_legacy {
                rc = rename_resolve_trigger(&mut p);
                if rc == SQLITE_OK {
                    rename_walk_trigger(&mut p, &mut w);
                    for step in &trig.step_list {
                        if step.p_src.nn() {
                            for i in 0..p.src(step.p_src).a.len() {
                                if p.src(step.p_src).a[i].z_name.is_some()
                                    && rename_trigger_src_tab(&mut p, step.p_src, i) == p.rename_ctx.p_tab
                                {
                                    rename_token_find_ctx(&mut p, RenameKey::SrcName(step.p_src, i as u32));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some(why) = p.unsupported {
        return FuncOutcome::Unsupported(why);
    }
    if rc == SQLITE_OK {
        let mut ctx = std::mem::take(&mut p.rename_ctx);
        return rename_edit_sql(&mut ctx, z_input, Some(z_new), b_quote, usize::try_from(p.db.a_limit[SQLITE_LIMIT_LENGTH as usize]).unwrap_or(0));
    }
    if rc == SQLITE_ERROR && crate::build::sqlite3_writable_schema(&p) {
        FuncOutcome::Arg(3)
    } else if p.z_err_msg.is_some() {
        rename_column_parse_error(&p, "", argv[1].text.as_deref(), argv[2].text.as_deref())
    } else {
        FuncOutcome::ErrorCode(rc)
    }
}

/// `renameQuotefixExprCb(pWalker, pExpr)`
fn rename_quotefix_expr_cb(p: &mut Parse, _w: &mut Walker, e: ExprId) -> i32 {
    if p.e(e).op == TK_STRING && p.e(e).flags & EP_DblQuoted != 0 {
        rename_token_find_ctx(p, RenameKey::Expr(e));
    }
    WRC_Continue
}

/// `renameQuotefixFunc(context, NotUsed, argv)`: SQL function sqlite_rename_quotefix(DB,SQL).
/// Rewrite the DDL statement SQL so that any string literals that use double-quotes use
/// single quotes instead. If there is an error in the input SQL, then raise an error, except
/// if PRAGMA writable_schema=ON, then just return the input string unmodified following an
/// error.
pub fn sqlite_rename_quotefix(db: Db<'_>, argv: &[FuncArg]) -> FuncOutcome {
    let (Some(z_db), Some(z_input)) = (&argv[0].text, &argv[1].text) else {
        return FuncOutcome::Null;
    };
    let mut p = Parse::new(db, z_input);
    p.db.x_auth = false;
    p.adopt_schema_cache();
    crate::schema::sqlite3_read_schema(&mut p);
    let mut rc = rename_parse_sql(&mut p, z_db, false);
    let mut out = FuncOutcome::Null;
    if rc == SQLITE_OK {
        // Walker to find tokens that need to be replaced.
        p.rename_ctx = RenameCtx::default();
        let mut w = rename_walker(rename_quotefix_expr_cb, rename_column_select_cb);
        if p.p_new_table.nn() {
            let tab = p.p_new_table;
            if p.tab(tab).is_view() {
                let sel = p.tab(tab).p_select;
                p.sm(sel).sel_flags &= !SF_View;
                p.rc = SQLITE_OK;
                crate::select::sqlite3_select_prep(&mut p, sel, NcId::NULL);
                rc = p.rc;
                if rc == SQLITE_OK {
                    sqlite3_walk_select(&mut p, &mut w, sel);
                }
            } else {
                let check = p.tab(tab).p_check;
                sqlite3_walk_expr_list(&mut p, &mut w, check);
                for i in 0..p.tab(tab).a_col.len() {
                    let e = crate::build_tab::sqlite3_column_expr(&p, tab, i);
                    sqlite3_walk_expr(&mut p, &mut w, e);
                }
            }
        } else if let Some(&ix) = p.p_new_index.last() {
            let (l, wh) = (p.idx(ix).a_col_expr, p.idx(ix).p_part_idx_where);
            sqlite3_walk_expr_list(&mut p, &mut w, l);
            sqlite3_walk_expr(&mut p, &mut w, wh);
        } else {
            rc = rename_resolve_trigger(&mut p);
            if rc == SQLITE_OK {
                rename_walk_trigger(&mut p, &mut w);
            }
        }
        if rc == SQLITE_OK {
            let mut ctx = std::mem::take(&mut p.rename_ctx);
            out = rename_edit_sql(&mut ctx, z_input, None, false, usize::try_from(p.db.a_limit[SQLITE_LIMIT_LENGTH as usize]).unwrap_or(0));
        }
    }
    if let Some(why) = p.unsupported {
        return FuncOutcome::Unsupported(why);
    }
    if rc != SQLITE_OK {
        if crate::build::sqlite3_writable_schema(&p) && rc == SQLITE_ERROR {
            return FuncOutcome::Arg(1);
        }
        return FuncOutcome::ErrorCode(rc);
    }
    out
}

/// `renameTableTest(context, NotUsed, argv)`: SQL function
///
///     sqlite_rename_test(DB,SQL,TYPE,NAME,ISTEMP,WHEN,DQS)
///
/// checks that there are no parse or symbol resolution problems in a CREATE
/// TRIGGER|TABLE|VIEW|INDEX statement. The return value is computed as follows:
///
///   A. If an error is seen and not in PRAGMA writable_schema=ON mode, then raise the error.
///   B. Else if a trigger is created and the the table that the trigger is attached to is in
///      database DB, then return 1.
///   C. Otherwise return NULL.
pub fn sqlite_rename_test(db: Db<'_>, argv: &[FuncArg]) -> FuncOutcome {
    let is_legacy = db.flags & SQLITE_LegacyAlter != 0;
    let (Some(z_db), Some(z_input)) = (&argv[0].text, &argv[1].text) else {
        return FuncOutcome::Null;
    };
    let b_temp = argv[4].int as i32 != 0;
    let z_when = argv[5].text.clone();
    let b_no_dqs = argv[6].int as i32 != 0;
    let mut p = Parse::new(db, z_input);
    p.db.x_auth = false;
    p.adopt_schema_cache();
    crate::schema::sqlite3_read_schema(&mut p);
    let mut out = FuncOutcome::Null;
    let flags = p.db.flags;
    if b_no_dqs {
        p.db.flags &= !(SQLITE_DqsDML | SQLITE_DqsDDL);
    }
    let mut rc = rename_parse_sql(&mut p, z_db, b_temp);
    if rc == SQLITE_OK {
        if !is_legacy && p.p_new_table.nn() && p.tab(p.p_new_table).is_view() {
            let nc = p.new_nc(NameContext::default());
            let sel = p.tab(p.p_new_table).p_select;
            crate::select::sqlite3_select_prep(&mut p, sel, nc);
            if p.n_err != 0 {
                rc = p.rc;
            }
        } else if p.new_trigger.is_some() {
            if !is_legacy {
                rc = rename_resolve_trigger(&mut p);
            }
            if rc == SQLITE_OK {
                let i1 = p.new_trigger.as_ref().map_or(-1, |t| t.i_tab_schema);
                let i2 = find_db_name(&p, z_db);
                if i1 == i2 {
                    // Handle output case B
                    out = FuncOutcome::Int(1);
                }
            }
        }
    }
    // 49ddb71: the flags (DQS) stay off while the view and trigger are resolved above.
    p.db.flags = flags;
    if let Some(why) = p.unsupported {
        return FuncOutcome::Unsupported(why);
    }
    if rc == SQLITE_NOMEM {
        return FuncOutcome::ErrorCode(SQLITE_NOMEM);
    }
    if rc != SQLITE_OK
        && let Some(z_when) = z_when.as_deref()
        && !crate::build::sqlite3_writable_schema(&p)
    {
        // Output case A
        return rename_column_parse_error(&p, z_when, argv[2].text.as_deref(), argv[3].text.as_deref());
    }
    out
}

/// `getConstraintToken(z, piToken)`: return the number of bytes until the end of the next
/// non-whitespace and non-comment token. For the purpose of this function, a "(" token
/// includes all of the bytes through and including the matching ")", or until the first
/// illegal token, whichever comes first. The second value is the token type.
pub(crate) fn get_constraint_token(z: &[u8]) -> (usize, u8) {
    let mut i_off = 0;
    let mut t;
    loop {
        let (n, tt) = crate::tokenize::sqlite3_get_token(&z[i_off.min(z.len())..]);
        i_off += n;
        t = tt;
        if !(t == TK_SPACE || t == TK_COMMENT) || n == 0 {
            break;
        }
    }
    if t == TK_LP {
        let mut n_nest = 1;
        while n_nest > 0 {
            let (n, tt) = crate::tokenize::sqlite3_get_token(&z[i_off.min(z.len())..]);
            i_off += n;
            t = tt;
            if t == TK_LP {
                n_nest += 1;
            } else if t == TK_RP {
                t = TK_LP;
                n_nest -= 1;
            } else if t == TK_ILLEGAL || n == 0 {
                break;
            }
        }
    }
    (i_off, t)
}

/// `dropColumnFunc(context, NotUsed, argv)`: the internal SQL function
///
///     sqlite_drop_column(SCHEMA,SQL,COL)
///
/// SCHEMA is the index of the schema containing the table, SQL the CREATE TABLE statement to
/// modify and COL the index of the column to remove. The value returned is the CREATE TABLE
/// statement with column COL removed.
pub fn sqlite_drop_column(db: Db<'_>, argv: &[FuncArg]) -> FuncOutcome {
    let i_schema = argv[0].int as i32;
    let z_sql = argv[1].text.clone().unwrap_or_default();
    let i_col = argv[2].int as i32;
    let z_db = db.a_db.get(i_schema.max(0) as usize).map(|d| d.z_db_s_name.clone()).unwrap_or_default();
    let mut p = Parse::new(db, &z_sql);
    p.db.x_auth = false;
    p.adopt_schema_cache();
    crate::schema::sqlite3_read_schema(&mut p);
    let mut rc = rename_parse_sql(&mut p, &z_db, i_schema == 1);
    'done: {
        if rc != SQLITE_OK {
            break 'done;
        }
        let tab = p.p_new_table;
        if tab.is_null() || p.tab(tab).a_col.len() == 1 || i_col as usize >= p.tab(tab).a_col.len() {
            // This can happen if the sqlite_schema table is corrupt
            rc = SQLITE_CORRUPT;
            break 'done;
        }
        let n_col = p.tab(tab).a_col.len();
        let (col_z, z_end);
        if (i_col as usize) < n_col - 1 {
            let col = rename_token_find(&mut p, RenameKey::ColumnName(tab, i_col as u32), false);
            let end = rename_token_find(&mut p, RenameKey::ColumnName(tab, i_col as u32 + 1), false);
            let (Some(col), Some(end)) = (col, end) else {
                rc = SQLITE_CORRUPT;
                break 'done;
            };
            col_z = col.t.z as usize;
            z_end = end.t.z as usize;
        } else {
            // Point at the "," immediately preceding the definition of the column being
            // dropped. To do this, start at the name of the previous column, and tokenize
            // until the next ",".
            let Some(col) = rename_token_find(&mut p, RenameKey::ColumnName(tab, i_col as u32 - 1), false) else {
                rc = SQLITE_CORRUPT;
                break 'done;
            };
            let b = z_sql.as_bytes();
            let mut z = col.t.z as usize;
            loop {
                let (n, e_tok) = get_constraint_token(&b[z.min(b.len())..]);
                z += n;
                if e_tok == TK_COMMA || n == 0 {
                    break;
                }
            }
            col_z = z - 1;
            z_end = p.tab(tab).add_col_offset.max(0) as usize;
        }
        if let Some(why) = p.unsupported {
            return FuncOutcome::Unsupported(why);
        }
        let b = z_sql.as_bytes();
        // alter.c:2451 zNew = sqlite3MPrintf(db, "%.*s%s", pCol->t.z-zSql, zSql, zEnd); sqlite3_result_text(context, zNew, ...):
        // a TOOBIG result is NULL, so the result is NULL
        let lim = usize::try_from(p.db.a_limit[SQLITE_LIMIT_LENGTH as usize]).unwrap_or(0);
        return match sqliters_vdbe::printf::sqlite3_vmprintf(
            b"%.*s%s",
            &sqliters_vdbe::pf![col_z as i64, b[..col_z.min(b.len())].to_vec(), b[z_end.min(b.len())..].to_vec()],
            lim,
        ) {
            Ok(out) => FuncOutcome::Text(String::from_utf8_lossy(&out).into_owned()),
            Err(e) if e == sqliters_vdbe::printf::ACC_NOMEM => FuncOutcome::ErrorCode(7),
            Err(_) => FuncOutcome::Null,
        };
    }
    if let Some(why) = p.unsupported {
        return FuncOutcome::Unsupported(why);
    }
    FuncOutcome::ErrorCode(rc)
}
