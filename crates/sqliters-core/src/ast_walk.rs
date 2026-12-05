//! Walks over the expressions of a statement tree.
#![forbid(unsafe_code)]

use sqliters_syntax::ast::*;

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

// ---------------------------------------------------------------------------------------------
// sqlite3FkRequired (fkey.c)
// ---------------------------------------------------------------------------------------------

// ---------------------------------------------------------------------------------------------
// Parse.isMultiWrite / Parse.mayAbort
// ---------------------------------------------------------------------------------------------



