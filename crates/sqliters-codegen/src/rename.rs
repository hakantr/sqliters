//! The RenameToken list of alter.c: while a statement is parsed in PARSE_MODE_RENAME (ALTER
//! TABLE ... RENAME, renameParseSql), the parser records which token of the SQL text each
//! parse-tree element that holds a name came from, so that the rename functions can edit the
//! text in place (renameEditSql).
//!
//! C records the address of the element (an `Expr*`, the `zName` of an `IdList` item, the
//! `iPKey` field of a `Table`, ...). The port records a [`RenameKey`] that names the same
//! element in the parser's arenas.

use crate::consts::*;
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
