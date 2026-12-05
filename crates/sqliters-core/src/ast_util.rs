//! Small helpers over the statement tree: whether an expression holds an aggregate call and the
//! label of an expression as a column name.
#![forbid(unsafe_code)]

use sqliters_syntax::{
    BinaryOp, BindParam, CurrentTimeKind, Expr, FunctionArgs, UnaryOp, WindowRef,
};
use sqliters_vdbe::AggregateKind;

use crate::execution_context::FunctionRegistry;

pub(crate) fn is_aggregate_function_call(
    name: &str,
    args: &FunctionArgs,
    functions: &FunctionRegistry,
) -> bool {
    match args {
        FunctionArgs::Star => {
            functions.find_aggregate(name, 0).is_some()
                || functions.has_aggregate_name(name)
                || AggregateKind::from_name(name, true).is_some()
        }
        FunctionArgs::Exprs(es) | FunctionArgs::Ordered { exprs: es, .. } => {
            if functions.find_scalar(name, es.len()).is_some() {
                false
            } else if functions.find_aggregate(name, es.len()).is_some()
                || functions.has_aggregate_name(name)
            {
                true
            } else {
                let upper = name.to_ascii_uppercase();
                if (upper == "MIN" || upper == "MAX") && es.len() != 1 {
                    false
                } else if upper == "COUNT" && es.is_empty() {
                    true
                } else {
                    AggregateKind::from_name(name, false).is_some()
                }
            }
        }
    }
}

pub fn expr_contains_aggregate_with_functions(expr: &Expr, functions: &FunctionRegistry) -> bool {
    match expr {
        Expr::FunctionCall {
            name,
            args,
            filter,
            over,
            ..
        } => {
            if let Some(wref) = over {
                let in_args = args.all_exprs().any(|e| expr_contains_aggregate_with_functions(e, functions));
                let in_over = match wref {
                    WindowRef::Name(_) => false,
                    WindowRef::Spec(ws) => {
                        ws.partition_by
                            .iter()
                            .any(|e| expr_contains_aggregate_with_functions(e, functions))
                            || ws.order_by.iter().any(|ob| {
                                expr_contains_aggregate_with_functions(&ob.expr, functions)
                            })
                    }
                };
                return in_args
                    || filter
                        .as_deref()
                        .is_some_and(|e| expr_contains_aggregate_with_functions(e, functions))
                    || in_over;
            }
            if is_aggregate_function_call(name, args, functions) {
                return true;
            }
            filter
                .as_deref()
                .is_some_and(|e| expr_contains_aggregate_with_functions(e, functions))
                || args.all_exprs().any(|e| expr_contains_aggregate_with_functions(e, functions))
        }
        Expr::Unary { expr, .. }
        | Expr::Collate { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. } => expr_contains_aggregate_with_functions(expr, functions),
        Expr::Binary { left, right, .. } => {
            expr_contains_aggregate_with_functions(left, functions)
                || expr_contains_aggregate_with_functions(right, functions)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_contains_aggregate_with_functions(expr, functions)
                || expr_contains_aggregate_with_functions(low, functions)
                || expr_contains_aggregate_with_functions(high, functions)
        }
        Expr::InList { expr, list, .. } => {
            expr_contains_aggregate_with_functions(expr, functions)
                || list
                    .iter()
                    .any(|e| expr_contains_aggregate_with_functions(e, functions))
        }
        Expr::InTable { expr, .. } | Expr::InSubquery { expr, .. } => {
            expr_contains_aggregate_with_functions(expr, functions)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            expr_contains_aggregate_with_functions(expr, functions)
                || expr_contains_aggregate_with_functions(pattern, functions)
                || escape
                    .as_deref()
                    .is_some_and(|e| expr_contains_aggregate_with_functions(e, functions))
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand
                .as_deref()
                .is_some_and(|e| expr_contains_aggregate_with_functions(e, functions))
                || branches.iter().any(|(w, t)| {
                    expr_contains_aggregate_with_functions(w, functions)
                        || expr_contains_aggregate_with_functions(t, functions)
                })
                || else_expr
                    .as_deref()
                    .is_some_and(|e| expr_contains_aggregate_with_functions(e, functions))
        }
        Expr::RowValue(elems) => elems
            .iter()
            .any(|e| expr_contains_aggregate_with_functions(e, functions)),
        _ => false,
    }
}

pub fn expr_column_label(expr: &Expr) -> String {
    match expr {
        Expr::Column(cref) => cref.column.clone(),
        Expr::Null => "NULL".to_owned(),
        Expr::Bool(b) => if *b { "true" } else { "false" }.to_owned(),
        Expr::Integer(i) => i.to_string(),
        Expr::Float(f) => f.to_string(),
        Expr::String(s) => format!("'{s}'"),
        Expr::Blob(_) => "x''".to_owned(),
        Expr::CurrentTimeKw(CurrentTimeKind::Date) => "CURRENT_DATE".to_owned(),
        Expr::CurrentTimeKw(CurrentTimeKind::Time) => "CURRENT_TIME".to_owned(),
        Expr::CurrentTimeKw(CurrentTimeKind::Timestamp) => "CURRENT_TIMESTAMP".to_owned(),
        Expr::Bind(BindParam::Anonymous(_)) => "?".to_owned(),
        Expr::Bind(BindParam::Numbered(n)) => format!("?{n}"),
        Expr::Bind(BindParam::Named(s, _)) => s.clone(),
        Expr::FunctionCall { name, args, .. } => match args {
            FunctionArgs::Star => format!("{name}(*)"),
            FunctionArgs::Exprs(es) => {
                let inner: Vec<String> = es.iter().map(expr_column_label).collect();
                format!("{name}({})", inner.join(","))
            }
            FunctionArgs::Ordered { exprs, order_by } => {
                let inner: Vec<_> = exprs.iter().map(expr_column_label).collect();
                let ordering: Vec<_> = order_by.iter().map(|term| {
                    let mut label = expr_column_label(&term.expr);
                    if term.desc { label.push_str(" DESC"); }
                    match term.nulls_last {
                        Some(true) => label.push_str(" NULLS LAST"),
                        Some(false) => label.push_str(" NULLS FIRST"),
                        None => {}
                    }
                    label
                }).collect();
                format!("{name}({} ORDER BY {})", inner.join(","), ordering.join(","))
            }
        },
        Expr::Cast { expr, type_name } => {
            format!("CAST({} AS {type_name})", expr_column_label(expr))
        }
        Expr::Unary { op, expr } => {
            let sym = match op {
                UnaryOp::Plus => "+",
                UnaryOp::Negate => "-",
                UnaryOp::BitNot => "~",
                UnaryOp::Not => "NOT ",
            };
            format!("{sym}{}", expr_column_label(expr))
        }
        Expr::Binary { left, op, right } => {
            let sym = match op {
                BinaryOp::Concat => "||",
                BinaryOp::JsonExtract => "->",
                BinaryOp::JsonExtractText => "->>",
                BinaryOp::Multiply => "*",
                BinaryOp::Divide => "/",
                BinaryOp::Remainder => "%",
                BinaryOp::Add => "+",
                BinaryOp::Subtract => "-",
                BinaryOp::ShiftLeft => "<<",
                BinaryOp::ShiftRight => ">>",
                BinaryOp::BitAnd => "&",
                BinaryOp::BitOr => "|",
                BinaryOp::Lt => "<",
                BinaryOp::Le => "<=",
                BinaryOp::Gt => ">",
                BinaryOp::Ge => ">=",
                BinaryOp::Eq => "=",
                BinaryOp::Ne => "!=",
                BinaryOp::Is => "IS",
                BinaryOp::IsNot => "IS NOT",
                BinaryOp::And => "AND",
                BinaryOp::Or => "OR",
            };
            format!(
                "{} {sym} {}",
                expr_column_label(left),
                expr_column_label(right)
            )
        }
        _ => "?column?".to_owned(),
    }
}

// ============================================================================
// Single-Table & Tableless SELECT -> VDBE Compiler
// ============================================================================

// ============================================================================
// Expression -> VDBE Register Compiler (`sqlite3ExprCode`)
// ============================================================================

// ============================================================================
// `EXPLAIN` & `EXPLAIN QUERY PLAN` Disassembly Support
// ============================================================================


