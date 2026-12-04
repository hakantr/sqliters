//! Decisions that C SQLite takes while it *generates code* for a DML statement and that are
//! observable afterwards (row visit order, statement journal, what a failed statement leaves
//! behind). This engine interprets statements instead of generating VDBE programs, so the same
//! decisions are taken here from the statement and the schema:
//!
//! * the pass strategy of `sqlite3DeleteFrom` / `sqlite3Update` (`eOnePass`, delete.c / update.c),
//! * `sqlite3FkRequired` (fkey.c),
//! * `Parse.isMultiWrite` / `Parse.mayAbort` (`sqlite3BeginWriteOperation`, `sqlite3MultiWrite`,
//!   `sqlite3MayAbort`, build.c), whose conjunction is `Vdbe.usesStmtJournal`.

use crate::compiler::AccessPlan;
use crate::db_set::DatabaseSet;
use crate::engine::{CteStore, scalar_self_join_cte_columns};
use crate::schema::{IndexSchema, TableSchema};
use crate::trigger::{TriggerEventKind, TriggerSchema};
use sqliters_syntax::ast::*;
use sqliters_types::{DatabaseId, Pgno};

/// `ONEPASS_OFF` / `ONEPASS_SINGLE` / `ONEPASS_MULTI` (sqliteInt.h).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnePass {
    /// Two passes: the keys of the matching rows are collected first (RowSet / ephemeral table,
    /// read back in rowid / PRIMARY KEY order), then each row is processed.
    Off,
    /// The WHERE clause names at most one row.
    Single,
    /// Rows are processed while the scan is positioned on them, in scan order.
    Multi,
}

impl OnePass {
    /// (name used by the decision trace)
    #[allow(dead_code)]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "two-pass",
            Self::Single => "onepass-single",
            Self::Multi => "onepass-multi",
        }
    }
}

/// The kind of loop the planner picked for the one table of a DELETE / UPDATE (as far as the
/// replay of its cursor movements needs to know, see `cscan.rs`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ScanShape {
    #[default]
    Other,
    /// `OP_Rewind` .. `OP_Next` over the table b-tree (the PRIMARY KEY b-tree of a WITHOUT
    /// ROWID table).
    FullTable,
    /// `OP_SeekGE` / `OP_SeekGT` (or `OP_Rewind`) .. `OP_Next` over a range of rowids.
    RowidRange,
    /// `OP_SeekRowid` for each value of `rowid IN (...)`, ascending.
    RowidIn,
}

/// What `sqlite3WhereOkOnePass` reports about the single-table loop of a DELETE / UPDATE.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ScanInfo {
    pub shape: ScanShape,
    /// `WHERE_ONEROW`: rowid equality, or equality on every column of a UNIQUE index.
    pub one_row: bool,
    /// `aiCurOnePass[1]`: root of the secondary index the loop runs on, if any.
    pub index_root: Option<Pgno>,
    /// `WHERE_MULTI_OR`: the loop is a union of index scans (OR optimisation). An UPDATE then
    /// cannot run in one pass (a DELETE can: it passes `WHERE_DUPLICATES_OK`).
    pub multi_or: bool,
    /// `rowid = X`: the loop is one `OP_NotExists` / `OP_SeekRowid` on the table cursor.
    pub rowid_seek: bool,
}

/// `Index.uniqNotNull`: a UNIQUE index all of whose key columns are NOT NULL table columns.
fn index_uniq_not_null(tbl: &TableSchema, idx: &IndexSchema) -> bool {
    idx.unique
        && idx.columns.iter().all(|c| match c.col_idx {
            Some(ci) => {
                tbl.rowid_alias_col == Some(ci)
                    || tbl.columns.get(ci).is_some_and(|col| col.not_null.is_some())
                    || (tbl.without_rowid && tbl.columns.get(ci).is_some_and(|col| col.is_primary_key))
            }
            None => false,
        })
}

/// `WHERE_ONEROW` of the loop C's planner picks for the one table of a DELETE / UPDATE, derived
/// from the access plan (where.c `whereShortCut` and `whereLoopAddBtreeIndex`).
pub(crate) fn scan_info(plan: &AccessPlan, tbl: &TableSchema, hinted: bool) -> ScanInfo {
    match plan {
        AccessPlan::RowidSeek { .. } => ScanInfo {
            shape: ScanShape::Other,
            one_row: true,
            index_root: None,
            multi_or: false,
            rowid_seek: true,
        },
        // parse.y: `x IN (y)` with a single constant right-hand side is rewritten to `x == y`.
        AccessPlan::RowidIn { list } if list.len() == 1 => ScanInfo {
            shape: ScanShape::Other,
            one_row: true,
            index_root: None,
            multi_or: false,
            rowid_seek: false,
        },
        AccessPlan::MultiIndexOr { .. } => ScanInfo {
            shape: ScanShape::Other,
            one_row: false,
            index_root: None,
            multi_or: true,
            rowid_seek: false,
        },
        AccessPlan::IndexSeek {
            index,
            prefix_exprs,
            ..
        } => {
            let is_pk_tree = tbl.without_rowid && index.root_pgno == tbl.root_pgno;
            let all_eq = index.unique && prefix_exprs.len() == index.columns.len();
            // whereShortCut: any UNIQUE, non-partial index of at most 3 columns whose columns are
            // all constrained by `==` (not when the statement carries INDEXED BY / NOT INDEXED).
            let shortcut = !hinted && index.where_clause.is_none() && index.columns.len() <= 3;
            // whereLoopAddBtreeIndex: uniqNotNull, or a one-column UNIQUE index with `==`.
            let general = index_uniq_not_null(tbl, index) || index.columns.len() == 1;
            ScanInfo {
                shape: ScanShape::Other,
                one_row: all_eq && (shortcut || general || is_pk_tree),
                index_root: (!is_pk_tree).then_some(index.root_pgno),
                multi_or: false,
                rowid_seek: false,
            }
        }
        AccessPlan::IndexFullScan { index, .. } | AccessPlan::IndexRangeScan { index, .. } => {
            let is_pk_tree = tbl.without_rowid && index.root_pgno == tbl.root_pgno;
            ScanInfo {
                shape: ScanShape::Other,
                one_row: false,
                index_root: (!is_pk_tree).then_some(index.root_pgno),
                multi_or: false,
                rowid_seek: false,
            }
        }
        // (a WITHOUT ROWID table: the loop runs on its PRIMARY KEY b-tree)
        AccessPlan::FullScan => ScanInfo {
            shape: ScanShape::FullTable,
            ..ScanInfo::default()
        },
        AccessPlan::RowidRange { .. } => ScanInfo {
            shape: if tbl.without_rowid {
                ScanShape::Other
            } else {
                ScanShape::RowidRange
            },
            ..ScanInfo::default()
        },
        AccessPlan::RowidIn { .. } => ScanInfo {
            shape: if tbl.without_rowid {
                ScanShape::Other
            } else {
                ScanShape::RowidIn
            },
            ..ScanInfo::default()
        },
    }
}

/// where.c `whereShortCut`, rowid case, for a right-hand side this engine's access planner does
/// not turn into a seek (e.g. a scalar sub-select): the WHERE clause has a top-level conjunct
/// `rowid = X` / `X = rowid` (or `IS`) where X mentions no column outside a sub-select
/// (`prereqRight == 0`). The loop is then `WHERE_ONEROW` whatever else the clause says.
pub(crate) fn where_names_one_rowid(
    tbl: &TableSchema,
    // (all indexes of the schema: the ones of `tbl` are picked by name)
    indexes: &[IndexSchema],
    alias: Option<&str>,
    selection: &Expr,
) -> bool {
    // Columns that alone are the key of a UNIQUE, non-partial index (or of the PRIMARY KEY of
    // a WITHOUT ROWID table): `col = X` on one of them is one row as well.
    let mut uniq_cols: Vec<usize> = indexes
        .iter()
        .filter(|i| {
            i.unique
                && i.where_clause.is_none()
                && i.columns.len() == 1
                && i.table_name.eq_ignore_ascii_case(&tbl.name)
        })
        .filter_map(|i| i.columns[0].col_idx)
        .collect();
    if tbl.without_rowid
        && tbl.without_rowid_pk_cols.len() == 1
        && let Some(ci) = tbl.without_rowid_pk_cols[0].col_idx
    {
        uniq_cols.push(ci);
    }
    fn conjuncts<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
        if let Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
        } = e
        {
            conjuncts(left, out);
            conjuncts(right, out);
        } else {
            out.push(e);
        }
    }
    let is_rowid = |e: &Expr| -> bool {
        let Expr::Column(c) = e else { return false };
        if c.schema.is_some() {
            return false;
        }
        if let Some(t) = &c.table
            && !t.eq_ignore_ascii_case(alias.unwrap_or(&tbl.name))
        {
            return false;
        }
        match tbl.find_column(&c.column) {
            Some((ci, _)) => tbl.rowid_alias_col == Some(ci) || uniq_cols.contains(&ci),
            None => !tbl.without_rowid && tbl.is_implicit_rowid_name(&c.column),
        }
    };
    let no_columns = |e: &Expr| -> bool {
        let mut ok = true;
        walk_expr(e, &mut |x| {
            if matches!(x, Expr::Column(_)) {
                ok = false;
            }
            Walk::Shallow
        });
        ok
    };
    let mut terms = Vec::new();
    conjuncts(selection, &mut terms);
    terms.iter().any(|t| match t {
        Expr::Binary {
            left,
            op: op @ (BinaryOp::Eq | BinaryOp::Is),
            right,
        } if *op == BinaryOp::Eq || crate::compiler::truth_test_rhs(right).is_none() => {
            (is_rowid(left) && no_columns(right)) || (is_rowid(right) && no_columns(left))
        }
        // parse.y: `x IN (y)` with one constant is `x == y`.
        Expr::InList {
            expr,
            list,
            negated: false,
        } => list.len() == 1 && is_rowid(expr) && no_columns(&list[0]),
        _ => false,
    })
}

// ---------------------------------------------------------------------------------------------
// Expression walkers
// ---------------------------------------------------------------------------------------------

#[derive(PartialEq, Eq, Clone, Copy)]
pub(crate) enum Walk {
    /// Do not descend into sub-selects (the callback sees the node holding one).
    Shallow,
    /// Descend into sub-selects as well.
    Deep,
}

/// Calls `f` on `e` and every sub-expression; `f`'s result says whether to enter sub-selects
/// hanging off the node.
pub(crate) fn walk_expr(e: &Expr, f: &mut dyn FnMut(&Expr) -> Walk) {
    let deep = f(e) == Walk::Deep;
    match e {
        Expr::Unary { expr, .. }
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::IsNull { expr, .. } => walk_expr(expr, f),
        Expr::Binary { left, right, .. } => {
            walk_expr(left, f);
            walk_expr(right, f);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            walk_expr(expr, f);
            walk_expr(low, f);
            walk_expr(high, f);
        }
        Expr::InList { expr, list, .. } => {
            walk_expr(expr, f);
            for x in list {
                walk_expr(x, f);
            }
        }
        Expr::InSubquery { expr, subquery, .. } => {
            walk_expr(expr, f);
            if deep {
                walk_select(subquery, f);
            }
        }
        Expr::InTable { expr, .. } => walk_expr(expr, f),
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            walk_expr(expr, f);
            walk_expr(pattern, f);
            if let Some(x) = escape {
                walk_expr(x, f);
            }
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(x) = operand {
                walk_expr(x, f);
            }
            for (w, t) in branches {
                walk_expr(w, f);
                walk_expr(t, f);
            }
            if let Some(x) = else_expr {
                walk_expr(x, f);
            }
        }
        Expr::FunctionCall {
            args, filter, over, ..
        } => {
            for x in args.all_exprs() {
                walk_expr(x, f);
            }
            if let Some(x) = filter {
                walk_expr(x, f);
            }
            if let Some(WindowRef::Spec(ws)) = over {
                walk_window_spec(ws, f);
            }
        }
        Expr::Subquery(s) | Expr::Exists { subquery: s, .. } => {
            if deep {
                walk_select(s, f);
            }
        }
        Expr::Raise { message, .. } => {
            if let Some(m) = message {
                walk_expr(m, f);
            }
        }
        Expr::RowValue(es) => {
            for x in es {
                walk_expr(x, f);
            }
        }
        _ => {}
    }
}

fn walk_window_spec(ws: &WindowSpec, f: &mut dyn FnMut(&Expr) -> Walk) {
    for x in &ws.partition_by {
        walk_expr(x, f);
    }
    for o in &ws.order_by {
        walk_expr(&o.expr, f);
    }
    if let Some(fr) = &ws.frame {
        for b in [&fr.start, &fr.end] {
            if let WindowFrameBound::Preceding(x) | WindowFrameBound::Following(x) = b {
                walk_expr(x, f);
            }
        }
    }
}

/// Every expression of a SELECT, sub-selects in FROM included.
pub(crate) fn walk_select(sel: &SelectStmt, f: &mut dyn FnMut(&Expr) -> Walk) {
    for cte in &sel.ctes {
        walk_select(&cte.query, f);
    }
    walk_select_body(sel, f, true);
}

/// Walk this SELECT's expressions without entering CTE or FROM sub-selects.
/// Return `Walk::Shallow` to handle sub-selects inside expressions explicitly.
pub(crate) fn walk_select_level(sel: &SelectStmt, f: &mut dyn FnMut(&Expr) -> Walk) {
    walk_select_body(sel, f, false);
}

fn walk_select_body(sel: &SelectStmt, f: &mut dyn FnMut(&Expr) -> Walk, walk_from_subqueries: bool) {
    let core = |c: &SelectCore, f: &mut dyn FnMut(&Expr) -> Walk| match c {
        SelectCore::Values(rows) => {
            for r in rows {
                for x in r {
                    walk_expr(x, f);
                }
            }
        }
        SelectCore::Select {
            projection,
            from,
            selection,
            group_by,
            having,
            windows,
            ..
        } => {
            for rc in projection {
                if let ResultColumn::Expr { expr, .. } = rc {
                    walk_expr(expr, f);
                }
            }
            if let Some(fc) = from {
                walk_from(fc, walk_from_subqueries, f);
            }
            if let Some(x) = selection {
                walk_expr(x, f);
            }
            for x in group_by {
                walk_expr(x, f);
            }
            if let Some(x) = having {
                walk_expr(x, f);
            }
            for (_, ws) in windows {
                walk_window_spec(ws, f);
            }
        }
    };
    core(&sel.body.head, f);
    for (_, c) in &sel.body.compounds {
        core(c, f);
    }
    for o in &sel.order_by {
        walk_expr(&o.expr, f);
    }
    if let Some(l) = &sel.limit {
        walk_expr(&l.limit, f);
        if let Some(o) = &l.offset {
            walk_expr(o, f);
        }
    }
}

fn walk_from(fc: &FromClause, walk_subqueries: bool, f: &mut dyn FnMut(&Expr) -> Walk) {
    let tos = |t: &TableOrSubquery, f: &mut dyn FnMut(&Expr) -> Walk| match t {
        TableOrSubquery::Table { table_args, .. } => {
            if let Some(es) = table_args {
                for x in es {
                    walk_expr(x, f);
                }
            }
        }
        TableOrSubquery::TableFunction { args, .. } => {
            for x in args {
                walk_expr(x, f);
            }
        }
        TableOrSubquery::Subquery { query, .. } => {
            if walk_subqueries {
                walk_select(query, f);
            }
        }
    };
    tos(&fc.head, f);
    for j in &fc.joins {
        tos(&j.right, f);
        if let Some(JoinConstraint::On(x)) = &j.constraint {
            walk_expr(x, f);
        }
    }
}

/// [`select_is_self_contained`] for a sub-select evaluated where `ctes` are in scope (a name
/// a CTE binds is not certified as a base table).
pub(crate) fn select_is_self_contained_in_scope(db_set: &DatabaseSet, sel: &SelectStmt, ctes: &CteStore) -> bool {
    select_is_self_contained_with_ctes(db_set, sel, Some(ctes), false, 1)
}

pub(crate) fn select_is_self_contained(db_set: &DatabaseSet, sel: &SelectStmt) -> bool {
    select_is_self_contained_with_ctes(db_set, sel, None, false, 0)
}

fn select_is_self_contained_with_ctes(
    db_set: &DatabaseSet,
    sel: &SelectStmt,
    ctes: Option<&CteStore>,
    allow_cte_self_join: bool,
    nested_scalar_depth: usize,
) -> bool {
    if !sel.ctes.is_empty() || !sel.body.compounds.is_empty() {
        return false;
    }
    // A sub-select without FROM refers to no table of its own: it is self-contained when its
    // expressions read no column at all (only constants, functions and such sub-selects).
    if let SelectCore::Select { from: None, windows, projection, .. } = &sel.body.head {
        if !windows.is_empty() || projection.iter().any(|rc| !matches!(rc, ResultColumn::Expr { .. })) {
            return false;
        }
        return select_exprs_are_local(
            sel,
            |sub| {
                nested_scalar_depth.checked_sub(1).is_some_and(|depth| {
                    select_is_self_contained_with_ctes(db_set, sub, ctes, false, depth)
                })
            },
            |_| false,
        );
    }
    let SelectCore::Select {
        from: Some(fc),
        windows,
        projection,
        ..
    } = &sel.body.head
    else {
        return false;
    };
    if !windows.is_empty()
        || projection
            .iter()
            .any(|rc| !matches!(rc, ResultColumn::Expr { .. }))
    {
        return false;
    }
    // inner tables: (name or alias, column names, has implicit rowid)
    let cte_columns = if allow_cte_self_join {
        ctes.and_then(|scope| scalar_self_join_cte_columns(db_set, fc, scope))
    } else {
        None
    };
    // A pair of lexical CTE references cannot be certified using base-table
    // columns. Mixed FROM statements keep the previous classification.
    let binds_cte = |source: &TableOrSubquery| {
        matches!(
            source,
            TableOrSubquery::Table { name, table_args: None, .. }
                if name.schema.is_none()
                    && ctes.is_some_and(|scope| scope.locate(&name.name).is_some())
        )
    };
    let ctes = if allow_cte_self_join
        && !matches!(fc.joins.as_slice(), [join] if binds_cte(&fc.head) && binds_cte(&join.right))
    {
        None
    } else {
        ctes
    };
    let mut inner: Vec<(String, Vec<String>, bool)> = Vec::new();
    for t in std::iter::once(&fc.head).chain(fc.joins.iter().map(|j| &j.right)) {
        let TableOrSubquery::Table {
            name,
            table_args: None,
            alias,
            ..
        } = t
        else {
            return false;
        };
        let (columns, has_rowid) = if name.schema.is_none()
            && ctes.is_some_and(|scope| scope.locate(&name.name).is_some())
        {
            // A lexical CTE shadows a same-named base table even if it is
            // ineligible for reuse across UPDATE rows.
            let Some(columns) = &cte_columns else {
                return false;
            };
            (columns.clone(), false)
        } else {
            let Ok(Some((_, tbl))) = db_set.find_table_in_set(name) else {
                return false;
            };
            (tbl.columns.iter().map(|c| c.name.clone()).collect(), !tbl.without_rowid)
        };
        inner.push((alias.clone().unwrap_or_else(|| name.name.clone()), columns, has_rowid));
    }
    if fc
        .joins
        .iter()
        .any(|j| matches!(j.constraint, Some(JoinConstraint::Using(_))) || j.natural)
    {
        return false;
    }
    select_exprs_are_local(
        sel,
        |sub| {
            nested_scalar_depth.checked_sub(1).is_some_and(|depth| {
                select_is_self_contained_with_ctes(db_set, sub, ctes, false, depth)
            })
        },
        |c| {
            let is_rowid_name = |n: &str| {
                ["rowid", "oid", "_rowid_"].iter().any(|r| n.eq_ignore_ascii_case(r))
            };
            c.schema.is_none()
                && inner.iter().any(|(tname, cols, has_rowid)| {
                    c.table.as_ref().is_none_or(|t| t.eq_ignore_ascii_case(tname))
                        && (cols.iter().any(|n| n.eq_ignore_ascii_case(&c.column))
                            || (*has_rowid && is_rowid_name(&c.column)))
                })
        },
    )
}

pub(crate) fn cte_body_is_self_contained(
    db_set: &DatabaseSet,
    sel: &SelectStmt,
    ctes: &CteStore,
) -> bool {
    // A FROM-less CTE can contain up to two levels of independent scalar
    // reads of base tables, including the table being updated. Check name
    // shadowing at each level and keep deeper reads out of this proof.
    select_exprs_are_local(
        sel,
        |sub| select_is_self_contained_with_ctes(db_set, sub, Some(ctes), false, 1),
        |_| false,
    )
}

fn select_exprs_are_local(
    sel: &SelectStmt,
    mut scalar_subquery_is_local: impl FnMut(&SelectStmt) -> bool,
    mut column_is_local: impl FnMut(&ColumnRef) -> bool,
) -> bool {
    let mut ok = true;
    walk_select(sel, &mut |x| {
        ok &= match x {
            Expr::Subquery(sub) => scalar_subquery_is_local(sub),
            Expr::Exists { .. }
            | Expr::InSubquery { .. }
            | Expr::InTable { .. }
            | Expr::Raise { .. }
            | Expr::Bind(_) => false,
            Expr::Column(c) => column_is_local(c),
            _ => true,
        };
        Walk::Shallow
    });
    ok
}

// ---------------------------------------------------------------------------------------------
// sqlite3FkRequired (fkey.c)
// ---------------------------------------------------------------------------------------------

// ---------------------------------------------------------------------------------------------
// Parse.isMultiWrite / Parse.mayAbort
// ---------------------------------------------------------------------------------------------



