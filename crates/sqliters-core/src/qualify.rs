//! Opt-in `QUALIFY <expr>` post-window filtering (`x-sql-qualify`, U-D08) with mandatory
//! C `sqlite_schema` compatibility guard (`K-8.3` / `K-8.4`).
//!
//! Rewrites ad-hoc `SELECT` (including CTEs, subqueries, and `CREATE TEMP VIEW`) statements
//! containing `QUALIFY <expr>` into equivalent standard SQLite SQL so that:
//! 1. Evaluation order is strictly `FROM -> WHERE -> GROUP BY -> HAVING -> WINDOW -> QUALIFY -> DISTINCT -> ORDER BY -> LIMIT`.
//! 2. Both SELECT-list window aliases (`QUALIFY rn <= 2`) and direct window expressions
//!    (`QUALIFY RANK() OVER (...) = 1`) are supported without leaking extra columns.
//! 3. Persistent (non-`TEMP`) `CREATE VIEW` and `CREATE TRIGGER` definitions containing `QUALIFY`
//!    are rejected so non-C syntax never enters `sqlite_schema`.
#![forbid(unsafe_code)]

use std::collections::HashMap;

use sqliters_syntax::{Token, TokenKind, dequote, split_first_statement, tokenize};
use sqliters_types::{ErrorCode, Result, SqliteError};

use crate::db_set::DatabaseSet;

fn tokenize_no_eof(sql: &str) -> Result<Vec<Token<'_>>> {
    let mut toks = tokenize(sql)?;
    toks.retain(|t| t.kind != TokenKind::Eof);
    Ok(toks)
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Fast ASCII case-insensitive substring check to avoid tokenizing queries without `QUALIFY`.
fn contains_qualify_ascii(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    if bytes.len() < 7 {
        return false;
    }
    for win in bytes.windows(7) {
        if win.eq_ignore_ascii_case(b"qualify") {
            return true;
        }
    }
    false
}

/// Returns `true` if `tok` is an unquoted `QUALIFY` keyword candidate.
#[inline]
fn is_qualify_word(tok: &Token<'_>) -> bool {
    tok.kind == TokenKind::Id && tok.text.eq_ignore_ascii_case("qualify")
}

/// Returns `true` if `toks[idx]` is a `QUALIFY` clause keyword rather than a column/table
/// identifier (e.g., `SELECT qualify FROM qualify WHERE qualify = 1`).
fn is_qualify_clause_at(toks: &[Token<'_>], idx: usize) -> bool {
    if !is_qualify_word(&toks[idx]) || idx == 0 {
        return false;
    }
    // Must have at least one token following it (the predicate expression).
    if idx + 1 >= toks.len() {
        return false;
    }
    // If preceded by a keyword/operator that expects an identifier or expression, it's an ident.
    let prev = toks[idx - 1].kind;
    if matches!(
        prev,
        TokenKind::Select
            | TokenKind::Distinct
            | TokenKind::All
            | TokenKind::As
            | TokenKind::Dot
            | TokenKind::Comma
            | TokenKind::From
            | TokenKind::Join
            | TokenKind::On
            | TokenKind::Where
            | TokenKind::Having
            | TokenKind::And
            | TokenKind::Or
            | TokenKind::Not
            | TokenKind::By
            | TokenKind::Set
            | TokenKind::Into
            | TokenKind::Table
            | TokenKind::View
            | TokenKind::Trigger
            | TokenKind::Index
            | TokenKind::Eq
            | TokenKind::Ne
            | TokenKind::Lt
            | TokenKind::Le
            | TokenKind::Gt
            | TokenKind::Ge
            | TokenKind::Plus
            | TokenKind::Minus
            | TokenKind::Star
            | TokenKind::Slash
            | TokenKind::Rem
            | TokenKind::Concat
            | TokenKind::Lp
            | TokenKind::Case
            | TokenKind::When
            | TokenKind::Then
            | TokenKind::Else
            | TokenKind::In
            | TokenKind::Like
            | TokenKind::Glob
            | TokenKind::Between
            | TokenKind::Is
    ) {
        return false;
    }
    // If immediately followed by an operator, comma, dot, or clause keyword that follows a
    // column/table name (e.g. `FROM qualify WHERE ...` or `SELECT qualify, ...`), it's an ident.
    let next = toks[idx + 1].kind;
    if matches!(
        next,
        TokenKind::Comma
            | TokenKind::Dot
            | TokenKind::From
            | TokenKind::Where
            | TokenKind::Group
            | TokenKind::Having
            | TokenKind::Order
            | TokenKind::Limit
            | TokenKind::Semi
            | TokenKind::Rp
            | TokenKind::Eq
            | TokenKind::Ne
            | TokenKind::Lt
            | TokenKind::Le
            | TokenKind::Gt
            | TokenKind::Ge
            | TokenKind::As
            | TokenKind::On
            | TokenKind::Join
            | TokenKind::Inner
            | TokenKind::Left
            | TokenKind::Right
            | TokenKind::Full
            | TokenKind::Cross
            | TokenKind::Natural
            | TokenKind::Union
            | TokenKind::Intersect
            | TokenKind::Except
    ) {
        return false;
    }
    true
}

/// Checks whether `sql` contains any `QUALIFY` clause anywhere (at any parenthesis nesting).
fn has_any_qualify_clause(sql: &str) -> bool {
    let Ok(toks) = tokenize(sql) else {
        return false;
    };
    (0..toks.len()).any(|i| is_qualify_clause_at(&toks, i))
}

/// Checks if the first SQL statement in `sql` uses `QUALIFY` (when `x-sql-qualify` is active),
/// enforcing the persistent `CREATE VIEW` / `CREATE TRIGGER` guard (`K-8.3` / `K-8.4`) and
/// rewriting valid queries into standard C-compatible SQLite SQL.
///
/// Returns `Ok(None)` if no rewrite is needed, or `Ok(Some(full_sql_with_preserved_tail))`.
pub(crate) fn rewrite_if_qualify(sql: &str, db_set: &DatabaseSet) -> Result<Option<String>> {
    let (first_stmt, tail) = split_first_statement(sql);
    if !contains_qualify_ascii(first_stmt) {
        return Ok(None);
    }
    let Ok(toks) = tokenize(first_stmt) else {
        return Ok(None);
    };
    let end_tok = toks
        .iter()
        .rposition(|t| t.kind != TokenKind::Semi)
        .map_or(0, |p| p + 1);
    let toks = &toks[..end_tok];
    if toks.is_empty() {
        return Ok(None);
    }

    // Check C schema guard for persistent `CREATE VIEW` and `CREATE TRIGGER`.
    if toks[0].kind == TokenKind::Create {
        let mut i = 1usize;
        let is_temp = toks.get(i).is_some_and(|t| t.kind == TokenKind::Temp);
        if is_temp {
            i += 1;
        }
        let is_view = toks.get(i).is_some_and(|t| t.kind == TokenKind::View);
        let is_trigger = toks.get(i).is_some_and(|t| t.kind == TokenKind::Trigger);
        if (is_view || is_trigger) && !is_temp && has_any_qualify_clause(first_stmt) {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "QUALIFY clause is not allowed in persistent VIEW or TRIGGER definitions",
            ));
        }
        if is_view && is_temp && has_any_qualify_clause(first_stmt) {
            // Find the top-level `AS` keyword and rewrite the SELECT body after it.
            let mut depth = 0usize;
            for tok in &toks[i + 1..] {
                match tok.kind {
                    TokenKind::Lp => depth += 1,
                    TokenKind::Rp => depth = depth.saturating_sub(1),
                    TokenKind::As if depth == 0 => {
                        let body_start = tok.offset + tok.text.len();
                        let prefix = &first_stmt[..body_start];
                        let body = first_stmt[body_start..].trim_end();
                        let (body_no_semi, semi) = match body.strip_suffix(';') {
                            Some(b) => (b, ";"),
                            None => (body, ""),
                        };
                        if let Some(rewritten_body) = rewrite_query_fragment(body_no_semi, db_set)? {
                            return Ok(Some(format!("{prefix} {rewritten_body}{semi}{tail}")));
                        }
                        break;
                    }
                    _ => {}
                }
            }
            return Ok(None);
        }
        return Ok(None);
    }

    // Handle ad-hoc `SELECT` / `WITH ... SELECT` (and `EXPLAIN [QUERY PLAN] SELECT ...`).
    let (explain_prefix, query_part) = if toks[0].kind == TokenKind::Explain {
        let mut i = 1usize;
        if toks.get(i).is_some_and(|t| t.kind == TokenKind::Query)
            && toks.get(i + 1).is_some_and(|t| t.kind == TokenKind::Plan)
        {
            i += 2;
        }
        if i < toks.len() {
            (&first_stmt[..toks[i].offset], &first_stmt[toks[i].offset..])
        } else {
            return Ok(None);
        }
    } else {
        ("", first_stmt)
    };

    let trimmed_q = query_part.trim_end();
    let (q_no_semi, semi) = match trimmed_q.strip_suffix(';') {
        Some(b) => (b, ";"),
        None => (trimmed_q, ""),
    };
    let Some(rewritten) = rewrite_query_fragment(q_no_semi, db_set)? else {
        return Ok(None);
    };
    Ok(Some(format!("{explain_prefix}{rewritten}{semi}{tail}")))
}

/// Recursively rewrites any `QUALIFY` clauses inside `frag` (bottom-up: subqueries and CTE
/// bodies first, then the outer `SELECT`). Returns `Ok(None)` if `frag` contained no `QUALIFY`.
fn rewrite_query_fragment(frag: &str, db_set: &DatabaseSet) -> Result<Option<String>> {
    if !contains_qualify_ascii(frag) {
        return Ok(None);
    }
    let toks = tokenize(frag)?;
    if toks.is_empty() {
        return Ok(None);
    }

    // Step 1: Recursively rewrite parenthesized subqueries / CTE bodies `(SELECT ...)` / `(WITH ...)`.
    let mut current = frag.to_owned();
    let mut changed = false;
    let mut paren_spans: Vec<(usize, usize)> = Vec::new();
    let mut stack: Vec<(usize, bool)> = Vec::new();
    for (idx, tok) in toks.iter().enumerate() {
        if tok.kind == TokenKind::Lp {
            let is_subq = toks
                .get(idx + 1)
                .is_some_and(|n| matches!(n.kind, TokenKind::Select | TokenKind::With));
            stack.push((tok.offset + tok.text.len(), is_subq));
        } else if tok.kind == TokenKind::Rp {
            if let Some((start, is_subq)) = stack.pop() {
                // Only collect outermost subquery parens at depth 0 here; recursion handles inner ones.
                if is_subq && stack.is_empty() {
                    paren_spans.push((start, tok.offset));
                }
            }
        }
    }
    // Replace right-to-left so earlier byte offsets stay valid.
    for (start, end) in paren_spans.into_iter().rev() {
        let inner = &current[start..end];
        if let Some(rewritten_inner) = rewrite_query_fragment(inner, db_set)? {
            current.replace_range(start..end, &rewritten_inner);
            changed = true;
        }
    }

    // Step 2: Re-tokenize `current` and handle `WITH ... <main_select>` prefix if present.
    let toks = tokenize(&current)?;
    if toks.is_empty() {
        return Ok(changed.then_some(current));
    }

    let select_tok_idx = if toks[0].kind == TokenKind::With {
        let mut depth = 0usize;
        let mut pos = None;
        for (idx, tok) in toks.iter().enumerate().skip(1) {
            match tok.kind {
                TokenKind::Lp => depth += 1,
                TokenKind::Rp => depth = depth.saturating_sub(1),
                TokenKind::Select if depth == 0 => {
                    pos = Some(idx);
                    break;
                }
                _ => {}
            }
        }
        match pos {
            Some(p) => p,
            None => return Ok(changed.then_some(current)),
        }
    } else if toks[0].kind == TokenKind::Select {
        0
    } else {
        return Ok(changed.then_some(current));
    };

    let with_prefix = &current[..toks[select_tok_idx].offset];
    let main_select = &current[toks[select_tok_idx].offset..];

    if let Some(rewritten_main) = rewrite_single_select(main_select, db_set)? {
        Ok(Some(format!("{with_prefix}{rewritten_main}")))
    } else {
        Ok(changed.then_some(current))
    }
}

/// Rewrites a single `SELECT ... QUALIFY ...` (supporting compound `UNION`/`INTERSECT`/`EXCEPT`
/// arms individually).
fn rewrite_single_select(sql: &str, db_set: &DatabaseSet) -> Result<Option<String>> {
    let toks = tokenize(sql)?;
    if toks.is_empty() || toks[0].kind != TokenKind::Select {
        return Ok(None);
    }

    // Find top-level QUALIFY clause (depth 0, before any compound operator).
    let mut depth = 0usize;
    let mut from_idx: Option<usize> = None;
    let mut qualify_idx: Option<usize> = None;
    let mut after_qualify_idx: Option<usize> = None;
    let mut compound_idx: Option<usize> = None;

    for (idx, tok) in toks.iter().enumerate() {
        match tok.kind {
            TokenKind::Lp => depth += 1,
            TokenKind::Rp => depth = depth.saturating_sub(1),
            _ if depth == 0 => {
                if matches!(tok.kind, TokenKind::Union | TokenKind::Intersect | TokenKind::Except) {
                    compound_idx = Some(idx);
                    if qualify_idx.is_some() && after_qualify_idx.is_none() {
                        after_qualify_idx = Some(idx);
                    }
                    break;
                }
                if tok.kind == TokenKind::From && from_idx.is_none() {
                    from_idx = Some(idx);
                } else if qualify_idx.is_none() && is_qualify_clause_at(&toks, idx) {
                    qualify_idx = Some(idx);
                } else if qualify_idx.is_some()
                    && after_qualify_idx.is_none()
                    && matches!(tok.kind, TokenKind::Order | TokenKind::Limit)
                {
                    after_qualify_idx = Some(idx);
                }
            }
            _ => {}
        }
    }

    // If a compound operator was encountered, handle left arm (if it had QUALIFY) and right arm recursively.
    if let Some(c_idx) = compound_idx {
        let mut op_end = c_idx + 1;
        if toks[c_idx].kind == TokenKind::Union
            && toks.get(op_end).is_some_and(|t| t.kind == TokenKind::All)
        {
            op_end += 1;
        }
        let left_sql = sql[..toks[c_idx].offset].trim_end();
        let op_sql = &sql[toks[c_idx].offset..toks[op_end - 1].offset + toks[op_end - 1].text.len()];
        let right_sql = sql[toks[op_end - 1].offset + toks[op_end - 1].text.len()..].trim_start();
        let left_rw = rewrite_single_select(left_sql, db_set)?;
        let right_rw = rewrite_single_select(right_sql, db_set)?;
        if left_rw.is_none() && right_rw.is_none() {
            return Ok(None);
        }
        let l = left_rw.as_deref().unwrap_or(left_sql);
        let r = right_rw.as_deref().unwrap_or(right_sql);
        return Ok(Some(format!("{l} {op_sql} {r}")));
    }

    let Some(q_idx) = qualify_idx else {
        return Ok(None);
    };

    // Determine DISTINCT/ALL after SELECT.
    let (distinct_prefix, list_start_tok) = match toks.get(1).map(|t| t.kind) {
        Some(TokenKind::Distinct) => ("DISTINCT ", 2usize),
        Some(TokenKind::All) => ("", 2usize),
        _ => ("", 1usize),
    };
    if list_start_tok >= toks.len() {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "syntax error in SELECT ... QUALIFY",
        ));
    }

    let list_start_byte = toks[list_start_tok].offset;
    let list_end_byte = from_idx.map_or(toks[q_idx].offset, |fi| toks[fi].offset);
    let select_list_sql = sql[list_start_byte..list_end_byte].trim();
    let from_to_qualify_sql = from_idx
        .map(|fi| sql[toks[fi].offset..toks[q_idx].offset].trim())
        .unwrap_or("");

    let q_expr_start = toks[q_idx].offset + toks[q_idx].text.len();
    let q_expr_end = after_qualify_idx.map_or(sql.len(), |ai| toks[ai].offset);
    let qualify_expr_sql = sql[q_expr_start..q_expr_end].trim();
    if qualify_expr_sql.is_empty() {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "missing predicate expression after QUALIFY",
        ));
    }
    let tail_clauses_sql = after_qualify_idx
        .map(|ai| sql[toks[ai].offset..].trim())
        .unwrap_or("");

    // Check whether the QUALIFY expression itself contains an `OVER` window expression.
    let q_toks = tokenize(qualify_expr_sql)?;
    let qualify_has_over = q_toks.iter().any(|t| t.kind == TokenKind::Over);

    if !qualify_has_over {
        // Case A: QUALIFY references aliases/columns already projected by the SELECT list.
        let mut out = format!(
            "SELECT {distinct_prefix}* FROM (SELECT {select_list_sql} {from_to_qualify_sql}) WHERE ({qualify_expr_sql})"
        );
        if !tail_clauses_sql.is_empty() {
            out.push(' ');
            out.push_str(tail_clauses_sql);
        }
        return Ok(Some(out));
    }

    // Case B: QUALIFY contains direct window expression(s) (`OVER ...`).
    // Parse SELECT list items so we can project the exact original output columns without
    // exposing the hidden `__sqliters_qualify_pred__` column.
    let raw_items = split_top_level_commas(select_list_sql)?;
    let mut expanded_items: Vec<(String, String)> = Vec::new();
    let mut alias_exprs: HashMap<String, String> = HashMap::new();

    for item in raw_items {
        let trimmed = item.trim();
        if trimmed == "*" {
            // Expand single-table wildcard via schema lookup when available.
            let cols = resolve_wildcard_columns(from_to_qualify_sql, None, db_set)?;
            for col in cols {
                let q = quote_ident(&col);
                expanded_items.push((q, col));
            }
        } else if let Some(prefix) = trimmed.strip_suffix(".*") {
            let tbl = dequote(prefix.trim());
            let cols = resolve_wildcard_columns(from_to_qualify_sql, Some(&tbl), db_set)?;
            let q_tbl = quote_ident(&tbl);
            for col in cols {
                let q_col = quote_ident(&col);
                expanded_items.push((format!("{q_tbl}.{q_col}"), col));
            }
        } else {
            let (expr_sql, out_name, explicit_alias) = split_select_item_alias(trimmed)?;
            if let Some(alias) = explicit_alias {
                alias_exprs.insert(alias.to_ascii_lowercase(), expr_sql.clone());
            }
            expanded_items.push((expr_sql, out_name));
        }
    }

    let expanded_qualify = expand_aliases_in_expr(qualify_expr_sql, &alias_exprs)?;

    let mut inner_cols = Vec::with_capacity(expanded_items.len() + 1);
    let mut outer_cols = Vec::with_capacity(expanded_items.len());
    for (idx, (expr_sql, out_name)) in expanded_items.iter().enumerate() {
        let tmp = format!("__sqliters_q_c{idx}");
        inner_cols.push(format!("{expr_sql} AS {tmp}"));
        outer_cols.push(format!("{tmp} AS {}", quote_ident(out_name)));
    }
    inner_cols.push(format!("({expanded_qualify}) AS __sqliters_q_pred"));

    let mut out = format!(
        "SELECT {distinct_prefix}{} FROM (SELECT {} {from_to_qualify_sql}) WHERE __sqliters_q_pred",
        outer_cols.join(", "),
        inner_cols.join(", "),
    );
    if !tail_clauses_sql.is_empty() {
        out.push(' ');
        out.push_str(tail_clauses_sql);
    }
    Ok(Some(out))
}

fn split_top_level_commas(s: &str) -> Result<Vec<String>> {
    let toks = tokenize(s)?;
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut out = Vec::new();
    for tok in &toks {
        match tok.kind {
            TokenKind::Lp => depth += 1,
            TokenKind::Rp => depth = depth.saturating_sub(1),
            TokenKind::Comma if depth == 0 => {
                out.push(s[start..tok.offset].trim().to_owned());
                start = tok.offset + tok.text.len();
            }
            _ => {}
        }
    }
    let last = s[start..].trim();
    if !last.is_empty() {
        out.push(last.to_owned());
    }
    Ok(out)
}

/// Splits a SELECT item into `(expr_sql, output_column_name, Option<explicit_alias>)`.
fn split_select_item_alias(item: &str) -> Result<(String, String, Option<String>)> {
    let toks = tokenize_no_eof(item)?;
    if toks.is_empty() {
        return Ok((item.to_owned(), item.to_owned(), None));
    }
    let mut depth = 0usize;
    let mut top_as_idx = None;
    for (idx, tok) in toks.iter().enumerate() {
        match tok.kind {
            TokenKind::Lp => depth += 1,
            TokenKind::Rp => depth = depth.saturating_sub(1),
            TokenKind::As if depth == 0 => top_as_idx = Some(idx),
            _ => {}
        }
    }
    if let Some(as_idx) = top_as_idx
        && as_idx + 1 == toks.len() - 1
    {
        let expr_sql = item[..toks[as_idx].offset].trim().to_owned();
        let alias = dequote(toks[as_idx + 1].text);
        return Ok((expr_sql, alias.clone(), Some(alias)));
    }
    // Check bare trailing alias (`expr alias` without `AS`)
    if toks.len() >= 2 {
        let last = &toks[toks.len() - 1];
        let prev = &toks[toks.len() - 2];
        if matches!(last.kind, TokenKind::Id | TokenKind::QuotedId)
            && matches!(
                prev.kind,
                TokenKind::Rp
                    | TokenKind::Id
                    | TokenKind::QuotedId
                    | TokenKind::Integer
                    | TokenKind::Float
                    | TokenKind::StringLiteral
                    | TokenKind::Null
                    | TokenKind::End
            )
            && !matches!(prev.kind, TokenKind::Dot)
        {
            let expr_sql = item[..last.offset].trim().to_owned();
            let alias = dequote(last.text);
            return Ok((expr_sql, alias.clone(), Some(alias)));
        }
    }
    // No alias: derive SQLite-compatible output name (for `tbl.col` -> `col`, else raw trimmed).
    let out_name = if toks.len() == 1 && matches!(toks[0].kind, TokenKind::Id | TokenKind::QuotedId)
    {
        dequote(toks[0].text)
    } else if toks.len() == 3
        && toks[1].kind == TokenKind::Dot
        && matches!(toks[2].kind, TokenKind::Id | TokenKind::QuotedId)
    {
        dequote(toks[2].text)
    } else {
        item.to_owned()
    };
    Ok((item.to_owned(), out_name, None))
}

/// Replaces standalone identifier references to explicit SELECT aliases inside `expr` with
/// `(<aliased_expr>)` so expressions like `QUALIFY RANK() OVER (ORDER BY total DESC) = 1` work.
fn expand_aliases_in_expr(expr: &str, alias_exprs: &HashMap<String, String>) -> Result<String> {
    if alias_exprs.is_empty() {
        return Ok(expr.to_owned());
    }
    let toks = tokenize(expr)?;
    let mut out = expr.to_owned();
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    for (idx, tok) in toks.iter().enumerate() {
        if matches!(tok.kind, TokenKind::Id | TokenKind::QuotedId) {
            let preceded_by_dot = idx > 0 && toks[idx - 1].kind == TokenKind::Dot;
            let followed_by_lp = toks.get(idx + 1).is_some_and(|n| n.kind == TokenKind::Lp);
            if !preceded_by_dot && !followed_by_lp {
                let key = dequote(tok.text).to_ascii_lowercase();
                if let Some(target_expr) = alias_exprs.get(&key) {
                    replacements.push((
                        tok.offset,
                        tok.offset + tok.text.len(),
                        format!("({target_expr})"),
                    ));
                }
            }
        }
    }
    for (s, e, rep) in replacements.into_iter().rev() {
        out.replace_range(s..e, &rep);
    }
    Ok(out)
}

fn resolve_wildcard_columns(
    from_clause: &str,
    qualifier: Option<&str>,
    db_set: &DatabaseSet,
) -> Result<Vec<String>> {
    let toks = tokenize(from_clause)?;
    // Expect `FROM [schema.]<table> [AS alias]`
    if toks.len() < 2 || toks[0].kind != TokenKind::From {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "QUALIFY with wildcard SELECT * requires a named FROM table",
        ));
    }
    let target_table = if let Some(q) = qualifier {
        q.to_owned()
    } else if toks.get(2).is_some_and(|t| t.kind == TokenKind::Dot) && toks.len() >= 4 {
        dequote(toks[3].text)
    } else {
        dequote(toks[1].text)
    };

    for slot in db_set.slots() {
        if let Some(tab) = slot.schema.find_user_table(&target_table) {
            return Ok(tab.columns.iter().map(|c| c.name.clone()).collect());
        }
    }
    Err(SqliteError::new(
        ErrorCode::Error,
        format!("cannot expand wildcard in QUALIFY query for table: {target_table}"),
    ))
}
