//! Checks of window function use in the statement tree that the schema code makes (DDL
//! expressions, trigger bodies).
#![forbid(unsafe_code)]

use sqliters_syntax::Expr;
use sqliters_types::{
    ErrorCode, Result,
    SqliteError,
};

// ============================================================================
// AST Predicates & Structural Helpers
// ============================================================================

/// Returns the name of the first window function (`OVER ...`) in `expr` at the current query level
/// (does not cross `Subquery` / `Exists` / `InSubquery` boundaries).
pub fn first_window_function_name_in_expr(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::FunctionCall {
            name,
            args,
            filter,
            over,
            ..
        } => {
            if over.is_some() {
                return Some(name.as_str());
            }
            for a in args.all_exprs() {
                if let Some(found) = first_window_function_name_in_expr(a) {
                    return Some(found);
                }
            }
            if let Some(fe) = filter
                && let Some(found) = first_window_function_name_in_expr(fe)
            {
                return Some(found);
            }
            None
        }
        Expr::Unary { expr: inner, .. }
        | Expr::Collate { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::Cast { expr: inner, .. } => first_window_function_name_in_expr(inner),
        Expr::Binary { left, right, .. } => first_window_function_name_in_expr(left)
            .or_else(|| first_window_function_name_in_expr(right)),
        Expr::Between {
            expr: e, low, high, ..
        } => first_window_function_name_in_expr(e)
            .or_else(|| first_window_function_name_in_expr(low))
            .or_else(|| first_window_function_name_in_expr(high)),
        Expr::InList { expr: e, list, .. } => first_window_function_name_in_expr(e)
            .or_else(|| list.iter().find_map(first_window_function_name_in_expr)),
        Expr::InTable { expr: e, .. } | Expr::InSubquery { expr: e, .. } => {
            first_window_function_name_in_expr(e)
        }
        Expr::Like {
            expr: e,
            pattern,
            escape,
            ..
        } => first_window_function_name_in_expr(e)
            .or_else(|| first_window_function_name_in_expr(pattern))
            .or_else(|| {
                escape
                    .as_deref()
                    .and_then(first_window_function_name_in_expr)
            }),
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => operand
            .as_deref()
            .and_then(first_window_function_name_in_expr)
            .or_else(|| {
                branches.iter().find_map(|(w, t)| {
                    first_window_function_name_in_expr(w)
                        .or_else(|| first_window_function_name_in_expr(t))
                })
            })
            .or_else(|| {
                else_expr
                    .as_deref()
                    .and_then(first_window_function_name_in_expr)
            }),
        Expr::RowValue(elems) => elems.iter().find_map(first_window_function_name_in_expr),
        Expr::Raise {
            message: Some(m), ..
        } => first_window_function_name_in_expr(m),
        _ => None,
    }
}

/// Rejects any window function call inside a DDL expression (`CREATE INDEX`, `CHECK`, `DEFAULT`,
/// `GENERATED ALWAYS AS`), returning `"misuse of window function <name>()"`.
pub fn reject_window_in_ddl_expr(expr: &Expr) -> Result<()> {
    if let Some(wname) = first_window_function_name_in_expr(expr) {
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("misuse of window function {wname}()"),
        ));
    }
    Ok(())
}

/// Exact structural constant check for `<expr> PRECEDING` / `<expr> FOLLOWING` frame offsets
/// (`sqlite3WindowOffsetExpr` + `sqlite3ExprIsConstant(0, pExpr)` in `sqlite/src/window.c:1169`
/// and `sqlite/src/expr.c:2577-2667`).
///
/// Any expression containing columns, function calls, subqueries, or `RAISE` is treated as
/// non-constant (`NULL` at runtime), while literals, operators, and bind parameters (`?`) remain
/// constant.
pub fn is_window_bound_constant(expr: &Expr) -> bool {
    match expr {
        Expr::Null
        | Expr::Bool(_)
        | Expr::Integer(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::CurrentTimeKw(_)
        | Expr::Bind(_)
        | Expr::OversizedHex(_) => true,
        Expr::Column(_)
        | Expr::FunctionCall { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::InTable { .. }
        | Expr::Raise { .. } => false,
        Expr::Unary { expr: inner, .. }
        | Expr::Collate { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::Cast { expr: inner, .. } => is_window_bound_constant(inner),
        Expr::Binary { left, right, .. } => {
            is_window_bound_constant(left) && is_window_bound_constant(right)
        }
        Expr::Between {
            expr: e, low, high, ..
        } => {
            is_window_bound_constant(e)
                && is_window_bound_constant(low)
                && is_window_bound_constant(high)
        }
        Expr::InList { expr: e, list, .. } => {
            is_window_bound_constant(e) && list.iter().all(is_window_bound_constant)
        }
        Expr::Like {
            expr: e,
            pattern,
            escape,
            ..
        } => {
            is_window_bound_constant(e)
                && is_window_bound_constant(pattern)
                && escape.as_deref().is_none_or(is_window_bound_constant)
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_none_or(is_window_bound_constant)
                && branches
                    .iter()
                    .all(|(w, t)| is_window_bound_constant(w) && is_window_bound_constant(t))
                && else_expr.as_deref().is_none_or(is_window_bound_constant)
        }
        Expr::RowValue(es) => es.iter().all(is_window_bound_constant),
    }
}

// ============================================================================
// Window Chaining, Resolution & Function Classification
// ============================================================================



// ============================================================================
// Window Call Collection, Rewriting & Multi-Stage Execution Engine
// ============================================================================



