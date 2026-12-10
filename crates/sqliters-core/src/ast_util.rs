//! Small helpers over the statement tree: the label of an expression as a column name.
#![forbid(unsafe_code)]

use sqliters_syntax::{BinaryOp, BindParam, CurrentTimeKind, Expr, FunctionArgs, UnaryOp};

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


