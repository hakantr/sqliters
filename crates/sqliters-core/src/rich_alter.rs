//! Opt-in atomic 12-step rich `ALTER TABLE` DDL migrations (`x-rich-alter-table`, U-C07 / U-D02).
//!
//! Supports:
//! - `ALTER TABLE [schema.]<tbl> ALTER [COLUMN] <col> SET NOT NULL | DROP NOT NULL`
//! - `ALTER TABLE [schema.]<tbl> ALTER [COLUMN] <col> SET DEFAULT <expr> | DROP DEFAULT`
//! - `ALTER TABLE [schema.]<tbl> ALTER [COLUMN] <col> [SET DATA] TYPE <new_type>`
//! - `ALTER TABLE [schema.]<tbl> ADD [CONSTRAINT <name>] CHECK (...) | UNIQUE (...) | FOREIGN KEY ...`
//! - `ALTER TABLE [schema.]<tbl> DROP CONSTRAINT <name>`
//!
//! Executes SQLite's documented 12-step table rebuild inside an internal `SAVEPOINT`, preserving
//! indexes, triggers, `WITHOUT ROWID`/`STRICT` options, and leaving standard C-compatible SQL in
//! `sqlite_schema`. Any constraint/data/FK failure rolls back the savepoint atomically.
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU64, Ordering};

use sqliters_syntax::{Token, TokenKind, dequote, split_first_statement, tokenize};
use sqliters_types::{ErrorCode, Result, SqliteError, Value};

use crate::Connection;

static NEXT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub(crate) enum RichAlterAction {
    SetNotNull { col: String },
    DropNotNull { col: String },
    SetDefault { col: String, expr_sql: String },
    DropDefault { col: String },
    SetType { col: String, new_type: String },
    AddConstraint { constraint_sql: String, is_fk: bool },
    DropConstraint { name: String },
}

#[derive(Debug, Clone)]
pub(crate) struct RichAlterCmd {
    pub(crate) schema: Option<String>,
    pub(crate) table: String,
    pub(crate) action: RichAlterAction,
}

fn tokenize_no_eof(sql: &str) -> Result<Vec<Token<'_>>> {
    let mut toks = tokenize(sql)?;
    toks.retain(|t| t.kind != TokenKind::Eof);
    Ok(toks)
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn is_ident_like(tok: &Token<'_>) -> bool {
    !matches!(
        tok.kind,
        TokenKind::Semi
            | TokenKind::Lp
            | TokenKind::Rp
            | TokenKind::Comma
            | TokenKind::Dot
            | TokenKind::Plus
            | TokenKind::Minus
            | TokenKind::Star
            | TokenKind::Slash
            | TokenKind::Rem
            | TokenKind::Eq
            | TokenKind::Ne
            | TokenKind::Lt
            | TokenKind::Le
            | TokenKind::Gt
            | TokenKind::Ge
            | TokenKind::BitAnd
            | TokenKind::BitOr
            | TokenKind::BitNot
            | TokenKind::LShift
            | TokenKind::RShift
            | TokenKind::Concat
            | TokenKind::Arrow
            | TokenKind::DoubleArrow
            | TokenKind::Integer
            | TokenKind::Float
            | TokenKind::BlobLiteral
            | TokenKind::Variable
    )
}

/// Checks whether the first SQL statement in `sql` is a rich `ALTER TABLE` command handled by
/// `x-rich-alter-table`. Returns `Ok(None)` for standard SQLite statements (including standard
/// `ALTER TABLE RENAME / ADD COLUMN / DROP COLUMN`), or `Ok(Some((cmd, consumed_bytes)))`.
pub(crate) fn try_parse_first_rich_alter(sql: &str) -> Result<Option<(RichAlterCmd, usize)>> {
    let (first_stmt, tail) = split_first_statement(sql);
    let consumed = sql.len() - tail.len();
    let trimmed = first_stmt.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let Ok(tokens) = tokenize_no_eof(first_stmt) else {
        return Ok(None);
    };
    // Strip trailing semicolons from token slice
    let end_tok = tokens
        .iter()
        .rposition(|t| t.kind != TokenKind::Semi)
        .map_or(0, |p| p + 1);
    let toks = &tokens[..end_tok];
    if toks.len() < 4 || toks[0].kind != TokenKind::Alter || toks[1].kind != TokenKind::Table {
        return Ok(None);
    }

    // Parse `[schema.]<table>`
    let mut i = 2usize;
    if i >= toks.len() || !is_ident_like(&toks[i]) {
        return Ok(None);
    }
    let (schema, table) = if toks.get(i + 1).is_some_and(|t| t.kind == TokenKind::Dot) {
        if i + 2 >= toks.len() || !is_ident_like(&toks[i + 2]) {
            return Ok(None);
        }
        let s = dequote(toks[i].text);
        let t = dequote(toks[i + 2].text);
        i += 3;
        (Some(s), t)
    } else {
        let t = dequote(toks[i].text);
        i += 1;
        (None, t)
    };

    if i >= toks.len() {
        return Ok(None);
    }

    // 1) ALTER [COLUMN] <col> (SET NOT NULL | DROP NOT NULL | SET DEFAULT <expr> | DROP DEFAULT | [SET DATA] TYPE <type>)
    if toks[i].kind == TokenKind::Alter {
        i += 1;
        if toks.get(i).is_some_and(|t| t.kind == TokenKind::ColumnKw) {
            i += 1;
        }
        if i >= toks.len() || !is_ident_like(&toks[i]) {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "syntax error in ALTER TABLE ... ALTER COLUMN",
            ));
        }
        let col = dequote(toks[i].text);
        i += 1;
        if i >= toks.len() {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "incomplete ALTER TABLE ... ALTER COLUMN statement",
            ));
        }
        let action = if toks[i].kind == TokenKind::Set {
            i += 1;
            if i + 1 < toks.len()
                && toks[i].kind == TokenKind::Not
                && toks[i + 1].kind == TokenKind::Null
                && i + 2 == toks.len()
            {
                RichAlterAction::SetNotNull { col }
            } else if i < toks.len() && toks[i].kind == TokenKind::Default {
                i += 1;
                if i >= toks.len() {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        "missing expression after SET DEFAULT",
                    ));
                }
                let start = toks[i].offset;
                let end = toks[toks.len() - 1].offset + toks[toks.len() - 1].text.len();
                let expr_sql = first_stmt[start..end].trim().to_owned();
                RichAlterAction::SetDefault { col, expr_sql }
            } else if i + 1 < toks.len()
                && toks[i].text.eq_ignore_ascii_case("data")
                && toks[i + 1].text.eq_ignore_ascii_case("type")
            {
                i += 2;
                if i >= toks.len() {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        "missing datatype after SET DATA TYPE",
                    ));
                }
                let start = toks[i].offset;
                let end = toks[toks.len() - 1].offset + toks[toks.len() - 1].text.len();
                let new_type = first_stmt[start..end].trim().to_owned();
                RichAlterAction::SetType { col, new_type }
            } else {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "unsupported ALTER COLUMN SET clause",
                ));
            }
        } else if toks[i].kind == TokenKind::Drop {
            i += 1;
            if i + 1 < toks.len()
                && toks[i].kind == TokenKind::Not
                && toks[i + 1].kind == TokenKind::Null
                && i + 2 == toks.len()
            {
                RichAlterAction::DropNotNull { col }
            } else if i < toks.len()
                && toks[i].kind == TokenKind::Default
                && i + 1 == toks.len()
            {
                RichAlterAction::DropDefault { col }
            } else {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "unsupported ALTER COLUMN DROP clause",
                ));
            }
        } else if toks[i].text.eq_ignore_ascii_case("type") {
            i += 1;
            if i >= toks.len() {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "missing datatype after TYPE",
                ));
            }
            let start = toks[i].offset;
            let end = toks[toks.len() - 1].offset + toks[toks.len() - 1].text.len();
            let new_type = first_stmt[start..end].trim().to_owned();
            RichAlterAction::SetType { col, new_type }
        } else {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "unsupported ALTER COLUMN action",
            ));
        };
        return Ok(Some((
            RichAlterCmd {
                schema,
                table,
                action,
            },
            consumed,
        )));
    }

    // 2) ADD [CONSTRAINT <name>] (CHECK (...) | UNIQUE (...) | FOREIGN KEY (...))
    if toks[i].kind == TokenKind::Add {
        let start_clause = i + 1;
        if start_clause >= toks.len() {
            return Ok(None);
        }
        let mut j = start_clause;
        if toks[j].kind == TokenKind::Constraint {
            j += 2; // skip CONSTRAINT <name>
        }
        let is_table_constraint = toks.get(j).is_some_and(|t| {
            matches!(t.kind, TokenKind::Check | TokenKind::Unique)
                || (t.kind == TokenKind::Foreign
                    && toks.get(j + 1).is_some_and(|n| n.kind == TokenKind::Key))
        });
        if is_table_constraint {
            let is_fk = toks[j].kind == TokenKind::Foreign;
            let start = toks[start_clause].offset;
            let end = toks[toks.len() - 1].offset + toks[toks.len() - 1].text.len();
            let constraint_sql = first_stmt[start..end].trim().to_owned();
            return Ok(Some((
                RichAlterCmd {
                    schema,
                    table,
                    action: RichAlterAction::AddConstraint {
                        constraint_sql,
                        is_fk,
                    },
                },
                consumed,
            )));
        }
        return Ok(None);
    }

    // 3) DROP CONSTRAINT <name>
    if toks[i].kind == TokenKind::Drop
        && toks.get(i + 1).is_some_and(|t| t.kind == TokenKind::Constraint)
    {
        if i + 2 >= toks.len() || i + 3 != toks.len() || !is_ident_like(&toks[i + 2]) {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "syntax error in ALTER TABLE ... DROP CONSTRAINT",
            ));
        }
        let name = dequote(toks[i + 2].text);
        return Ok(Some((
            RichAlterCmd {
                schema,
                table,
                action: RichAlterAction::DropConstraint { name },
            },
            consumed,
        )));
    }

    Ok(None)
}

/// Split a `CREATE TABLE ... (<items>) <tail>` DDL string into `(items, tail_options)`.
fn parse_create_table_parts(ddl: &str) -> Result<(Vec<String>, String)> {
    let toks = tokenize_no_eof(ddl)?;
    let lp_idx = toks
        .iter()
        .position(|t| t.kind == TokenKind::Lp)
        .ok_or_else(|| SqliteError::new(ErrorCode::Error, "malformed table DDL"))?;
    let mut depth = 0usize;
    let mut rp_idx = None;
    let mut item_start = toks[lp_idx].offset + toks[lp_idx].text.len();
    let mut items = Vec::new();
    for (idx, tok) in toks.iter().enumerate().skip(lp_idx) {
        match tok.kind {
            TokenKind::Lp => depth += 1,
            TokenKind::Rp => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let piece = ddl[item_start..tok.offset].trim();
                    if !piece.is_empty() {
                        items.push(piece.to_owned());
                    }
                    rp_idx = Some(idx);
                    break;
                }
            }
            TokenKind::Comma if depth == 1 => {
                let piece = ddl[item_start..tok.offset].trim();
                if !piece.is_empty() {
                    items.push(piece.to_owned());
                }
                item_start = tok.offset + tok.text.len();
            }
            _ => {}
        }
    }
    let rp = rp_idx.ok_or_else(|| SqliteError::new(ErrorCode::Error, "unbalanced parentheses in table DDL"))?;
    let tail_start = toks[rp].offset + toks[rp].text.len();
    let tail = ddl[tail_start..].trim().trim_end_matches(';').trim().to_owned();
    Ok((items, tail))
}

fn is_table_constraint_item(item: &str) -> bool {
    let Ok(toks) = tokenize_no_eof(item) else {
        return false;
    };
    let Some(first) = toks.first() else {
        return false;
    };
    matches!(
        first.kind,
        TokenKind::Constraint
            | TokenKind::Primary
            | TokenKind::Unique
            | TokenKind::Check
            | TokenKind::Foreign
    )
}

fn column_item_name(item: &str) -> Option<String> {
    if is_table_constraint_item(item) {
        return None;
    }
    let toks = tokenize_no_eof(item).ok()?;
    toks.first().map(|t| dequote(t.text))
}

fn is_col_constraint_start(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Constraint
            | TokenKind::Primary
            | TokenKind::Not
            | TokenKind::Null
            | TokenKind::Unique
            | TokenKind::Check
            | TokenKind::Default
            | TokenKind::Collate
            | TokenKind::References
            | TokenKind::Generated
            | TokenKind::As
    )
}

/// Given `toks` of a single column definition and an index `start` at the start of a column
/// constraint (either `CONSTRAINT <name> ...` or directly the constraint keyword), returns the
/// exclusive token index where that constraint ends.
fn col_constraint_end(toks: &[Token<'_>], mut idx: usize) -> usize {
    if idx < toks.len() && toks[idx].kind == TokenKind::Constraint {
        idx = (idx + 2).min(toks.len());
    }
    if idx >= toks.len() {
        return idx;
    }
    let skip_parens = |mut k: usize| -> usize {
        if k < toks.len() && toks[k].kind == TokenKind::Lp {
            let mut d = 0usize;
            while k < toks.len() {
                if toks[k].kind == TokenKind::Lp {
                    d += 1;
                } else if toks[k].kind == TokenKind::Rp {
                    d = d.saturating_sub(1);
                    if d == 0 {
                        return k + 1;
                    }
                }
                k += 1;
            }
        }
        k
    };
    let skip_on_conflict = |k: usize| -> usize {
        if k + 2 < toks.len()
            && toks[k].kind == TokenKind::On
            && toks[k + 1].kind == TokenKind::Conflict
        {
            k + 3
        } else {
            k
        }
    };
    match toks[idx].kind {
        TokenKind::Not => {
            idx += 1;
            if idx < toks.len() && toks[idx].kind == TokenKind::Null {
                idx += 1;
            }
            skip_on_conflict(idx)
        }
        TokenKind::Null => idx + 1,
        TokenKind::Unique => skip_on_conflict(idx + 1),
        TokenKind::Primary => {
            idx += 1;
            if idx < toks.len() && toks[idx].kind == TokenKind::Key {
                idx += 1;
            }
            if idx < toks.len() && matches!(toks[idx].kind, TokenKind::Asc | TokenKind::Desc) {
                idx += 1;
            }
            idx = skip_on_conflict(idx);
            if idx < toks.len() && toks[idx].kind == TokenKind::Autoincrement {
                idx += 1;
            }
            idx
        }
        TokenKind::Check => skip_parens(idx + 1),
        TokenKind::Default => {
            idx += 1;
            if idx >= toks.len() {
                return idx;
            }
            if toks[idx].kind == TokenKind::Lp {
                skip_parens(idx)
            } else if matches!(toks[idx].kind, TokenKind::Plus | TokenKind::Minus) {
                (idx + 2).min(toks.len())
            } else {
                idx + 1
            }
        }
        TokenKind::Collate => (idx + 2).min(toks.len()),
        TokenKind::References => {
            idx += 2; // REFERENCES <table>
            if idx < toks.len() && toks[idx].kind == TokenKind::Lp {
                idx = skip_parens(idx);
            }
            while idx < toks.len() {
                if toks[idx].kind == TokenKind::On
                    && idx + 2 < toks.len()
                    && matches!(toks[idx + 1].kind, TokenKind::Delete | TokenKind::Update)
                {
                    idx += 2;
                    if idx + 1 < toks.len()
                        && matches!(toks[idx].kind, TokenKind::Set | TokenKind::No)
                    {
                        idx += 2;
                    } else if idx < toks.len() {
                        idx += 1;
                    }
                } else if toks[idx].kind == TokenKind::Match && idx + 1 < toks.len() {
                    idx += 2;
                } else if toks[idx].kind == TokenKind::Not
                    && idx + 1 < toks.len()
                    && toks[idx + 1].kind == TokenKind::Deferrable
                {
                    idx += 2;
                    if idx + 1 < toks.len() && toks[idx].kind == TokenKind::Initially {
                        idx += 2;
                    }
                } else if toks[idx].kind == TokenKind::Deferrable {
                    idx += 1;
                    if idx + 1 < toks.len() && toks[idx].kind == TokenKind::Initially {
                        idx += 2;
                    }
                } else {
                    break;
                }
            }
            idx
        }
        TokenKind::Generated | TokenKind::As => {
            if toks[idx].kind == TokenKind::Generated {
                idx += 1;
                if idx < toks.len() && toks[idx].kind == TokenKind::Always {
                    idx += 1;
                }
            }
            if idx < toks.len() && toks[idx].kind == TokenKind::As {
                idx = skip_parens(idx + 1);
            }
            if idx < toks.len()
                && (toks[idx].kind == TokenKind::Virtual
                    || toks[idx].text.eq_ignore_ascii_case("stored"))
            {
                idx += 1;
            }
            idx
        }
        _ => idx + 1,
    }
}

fn remove_byte_span(s: &str, start: usize, end: usize) -> String {
    let before = s[..start].trim_end();
    let after = s[end..].trim_start();
    if before.is_empty() {
        after.to_owned()
    } else if after.is_empty() {
        before.to_owned()
    } else {
        format!("{before} {after}")
    }
}

fn replace_byte_span(s: &str, start: usize, end: usize, replacement: &str) -> String {
    let before = s[..start].trim_end();
    let after = s[end..].trim_start();
    let mut out = String::new();
    if !before.is_empty() {
        out.push_str(before);
        out.push(' ');
    }
    out.push_str(replacement.trim());
    if !after.is_empty() {
        out.push(' ');
        out.push_str(after);
    }
    out
}

/// Find the token range `[start, end)` of the column's declared datatype (after column name and
/// before the first column constraint).
fn col_type_token_span(toks: &[Token<'_>]) -> (usize, usize) {
    let mut i = 1usize;
    let mut depth = 0usize;
    while i < toks.len() {
        if depth == 0 && is_col_constraint_start(toks[i].kind) {
            break;
        }
        if toks[i].kind == TokenKind::Lp {
            depth += 1;
        } else if toks[i].kind == TokenKind::Rp {
            depth = depth.saturating_sub(1);
        }
        i += 1;
    }
    (1, i)
}

fn find_col_constraint_kind(toks: &[Token<'_>], target: TokenKind) -> Option<(usize, usize)> {
    let (_, mut i) = col_type_token_span(toks);
    while i < toks.len() {
        let start = i;
        let kw_idx = if toks[i].kind == TokenKind::Constraint && i + 2 < toks.len() {
            i + 2
        } else {
            i
        };
        let end = col_constraint_end(toks, i);
        if kw_idx < toks.len() && toks[kw_idx].kind == target {
            if target != TokenKind::Not
                || toks.get(kw_idx + 1).is_some_and(|t| t.kind == TokenKind::Null)
            {
                return Some((start, end));
            }
        }
        if end <= i {
            i += 1;
        } else {
            i = end;
        }
    }
    None
}

fn find_named_col_constraint(toks: &[Token<'_>], name: &str) -> Option<(usize, usize)> {
    let (_, mut i) = col_type_token_span(toks);
    while i < toks.len() {
        let end = col_constraint_end(toks, i);
        if toks[i].kind == TokenKind::Constraint
            && i + 1 < toks.len()
            && dequote(toks[i + 1].text).eq_ignore_ascii_case(name)
        {
            return Some((i, end));
        }
        if end <= i {
            i += 1;
        } else {
            i = end;
        }
    }
    None
}

fn rewrite_create_table_ddl(
    orig_ddl: &str,
    tmp_table: &str,
    schema_prefix: Option<&str>,
    action: &RichAlterAction,
) -> Result<(String, bool)> {
    let (mut items, tail) = parse_create_table_parts(orig_ddl)?;
    let is_strict = tokenize_no_eof(&tail)
        .ok()
        .is_some_and(|ts| ts.iter().any(|t| t.text.eq_ignore_ascii_case("strict")));

    let find_col_idx = |items: &[String], col: &str| -> Result<usize> {
        items
            .iter()
            .position(|it| column_item_name(it).is_some_and(|n| n.eq_ignore_ascii_case(col)))
            .ok_or_else(|| SqliteError::new(ErrorCode::Error, format!("no such column: {col}")))
    };

    match action {
        RichAlterAction::SetNotNull { col } => {
            let idx = find_col_idx(&items, col)?;
            let toks = tokenize_no_eof(&items[idx])?;
            if find_col_constraint_kind(&toks, TokenKind::Not).is_none() {
                items[idx].push_str(" NOT NULL");
            }
        }
        RichAlterAction::DropNotNull { col } => {
            let idx = find_col_idx(&items, col)?;
            let toks = tokenize_no_eof(&items[idx])?;
            if let Some((s, e)) = find_col_constraint_kind(&toks, TokenKind::Not) {
                let start = toks[s].offset;
                let end = toks[e - 1].offset + toks[e - 1].text.len();
                items[idx] = remove_byte_span(&items[idx], start, end);
            }
        }
        RichAlterAction::SetDefault { col, expr_sql } => {
            let idx = find_col_idx(&items, col)?;
            let toks = tokenize_no_eof(&items[idx])?;
            let formatted_default = format!("DEFAULT {expr_sql}");
            if let Some((s, e)) = find_col_constraint_kind(&toks, TokenKind::Default) {
                let start = toks[s].offset;
                let end = toks[e - 1].offset + toks[e - 1].text.len();
                items[idx] = replace_byte_span(&items[idx], start, end, &formatted_default);
            } else {
                items[idx].push(' ');
                items[idx].push_str(&formatted_default);
            }
        }
        RichAlterAction::DropDefault { col } => {
            let idx = find_col_idx(&items, col)?;
            let toks = tokenize_no_eof(&items[idx])?;
            if let Some((s, e)) = find_col_constraint_kind(&toks, TokenKind::Default) {
                let start = toks[s].offset;
                let end = toks[e - 1].offset + toks[e - 1].text.len();
                items[idx] = remove_byte_span(&items[idx], start, end);
            }
        }
        RichAlterAction::SetType { col, new_type } => {
            let idx = find_col_idx(&items, col)?;
            let toks = tokenize_no_eof(&items[idx])?;
            let (ts, te) = col_type_token_span(&toks);
            if ts < te {
                let start = toks[ts].offset;
                let end = toks[te - 1].offset + toks[te - 1].text.len();
                items[idx] = replace_byte_span(&items[idx], start, end, new_type);
            } else {
                // Untyped column: insert type right after column name token
                let name_end = toks[0].offset + toks[0].text.len();
                items[idx] = replace_byte_span(&items[idx], name_end, name_end, new_type);
            }
        }
        RichAlterAction::AddConstraint { constraint_sql, .. } => {
            items.push(constraint_sql.clone());
        }
        RichAlterAction::DropConstraint { name } => {
            let mut removed = false;
            // First look for a table-level `CONSTRAINT <name> ...`
            if let Some(pos) = items.iter().position(|it| {
                tokenize_no_eof(it).ok().is_some_and(|toks| {
                    toks.len() >= 2
                        && toks[0].kind == TokenKind::Constraint
                        && dequote(toks[1].text).eq_ignore_ascii_case(name)
                })
            }) {
                items.remove(pos);
                removed = true;
            } else {
                // Next look for an inline column-level `CONSTRAINT <name> ...`
                for item in &mut items {
                    if is_table_constraint_item(item) {
                        continue;
                    }
                    let toks = tokenize_no_eof(item)?;
                    if let Some((s, e)) = find_named_col_constraint(&toks, name) {
                        let start = toks[s].offset;
                        let end = toks[e - 1].offset + toks[e - 1].text.len();
                        *item = remove_byte_span(item, start, end);
                        removed = true;
                        break;
                    }
                }
            }
            if !removed {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("no such constraint: {name}"),
                ));
            }
        }
    }

    let qualified_tmp = match schema_prefix {
        Some(s) => format!("{}.{}", quote_ident(s), quote_ident(tmp_table)),
        None => quote_ident(tmp_table),
    };
    let mut new_ddl = format!("CREATE TABLE {qualified_tmp} ({})", items.join(", "));
    if !tail.is_empty() {
        new_ddl.push(' ');
        new_ddl.push_str(&tail);
    }
    Ok((new_ddl, is_strict))
}

fn schema_table_for(schema: &str) -> String {
    if schema.eq_ignore_ascii_case("temp") {
        "sqlite_temp_schema".to_owned()
    } else {
        format!("{}.sqlite_schema", quote_ident(schema))
    }
}

fn resolve_target_schema(conn: &Connection, cmd: &RichAlterCmd) -> Result<(String, String)> {
    if let Some(s) = &cmd.schema {
        let stbl = schema_table_for(s);
        let res = conn.query(
            &format!("SELECT sql FROM {stbl} WHERE type = 'table' AND name = ?1 COLLATE NOCASE"),
            &[Value::Text(cmd.table.clone())],
        )?;
        let Some(sql) = res.rows.first().and_then(|r| r.get_str(0)) else {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("no such table: {}.{}", s, cmd.table),
            ));
        };
        return Ok((s.clone(), sql.to_owned()));
    }
    // Search `temp`, then `main`, then attached databases (matching SQLite resolution order).
    let dbs = conn.query("PRAGMA database_list", &[])?;
    let mut order: Vec<String> = Vec::new();
    if dbs
        .rows
        .iter()
        .any(|r| r.get_str(1).is_some_and(|n| n.eq_ignore_ascii_case("temp")))
    {
        order.push("temp".to_owned());
    }
    for row in &dbs.rows {
        if let Some(name) = row.get_str(1)
            && !name.eq_ignore_ascii_case("temp")
        {
            order.push(name.to_owned());
        }
    }
    if order.is_empty() {
        order.push("main".to_owned());
    }
    for s in order {
        let stbl = schema_table_for(&s);
        if let Ok(res) = conn.query(
            &format!("SELECT sql FROM {stbl} WHERE type = 'table' AND name = ?1 COLLATE NOCASE"),
            &[Value::Text(cmd.table.clone())],
        ) && let Some(sql) = res.rows.first().and_then(|r| r.get_str(0))
        {
            return Ok((s, sql.to_owned()));
        }
    }
    Err(SqliteError::new(
        ErrorCode::Error,
        format!("no such table: {}", cmd.table),
    ))
}

fn query_pragma_i64(conn: &Connection, pragma: &str) -> i64 {
    conn.query(pragma, &[])
        .ok()
        .and_then(|r| r.rows.first().and_then(|row| row.get_i64(0)))
        .unwrap_or(0)
}

/// Executes a parsed [`RichAlterCmd`] atomically using SQLite's 12-step table rebuild protocol
/// inside an internal `SAVEPOINT`.
pub(crate) fn execute_rich_alter(conn: &Connection, cmd: &RichAlterCmd) -> Result<()> {
    let (schema, orig_ddl) = resolve_target_schema(conn, cmd)?;
    let stbl = schema_table_for(&schema);
    let q_schema = quote_ident(&schema);
    let q_table = quote_ident(&cmd.table);

    let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!("__sqliters_rich_alter_tmp_{seq}");
    let q_tmp = quote_ident(&tmp_name);

    let (new_create_sql, orig_is_strict) = rewrite_create_table_ddl(
        &orig_ddl,
        &tmp_name,
        if schema.eq_ignore_ascii_case("temp") {
            Some("temp")
        } else {
            Some(schema.as_str())
        },
        &cmd.action,
    )?;

    // Gather writable (non-generated) column names before rebuilding.
    let col_res = conn.query(&format!("PRAGMA {q_schema}.table_xinfo({q_table})"), &[])?;
    let mut copy_cols = Vec::new();
    for row in &col_res.rows {
        let hidden = row.get_i64(6).unwrap_or(0);
        if hidden == 0
            && let Some(cname) = row.get_str(1)
        {
            copy_cols.push(quote_ident(cname));
        }
    }
    let cols_csv = copy_cols.join(", ");

    // Save non-autoindex indexes and triggers belonging to this table.
    let obj_res = conn.query(
        &format!(
            "SELECT sql FROM {stbl} WHERE tbl_name = ?1 COLLATE NOCASE AND type IN ('index', 'trigger') AND sql IS NOT NULL"
        ),
        &[Value::Text(cmd.table.clone())],
    )?;
    let saved_objects: Vec<String> = obj_res
        .rows
        .iter()
        .filter_map(|r| r.get_str(0).map(str::to_owned))
        .collect();

    // Save connection pragma states we temporarily adjust for the 12-step rebuild.
    let saved_fk = query_pragma_i64(conn, "PRAGMA foreign_keys");
    let saved_legacy = query_pragma_i64(conn, "PRAGMA legacy_alter_table");
    #[cfg(feature = "x-default-strict")]
    let saved_strict_tables = query_pragma_i64(conn, "PRAGMA x_strict_tables");

    let sp_name = format!("__sqliters_rich_alter_sp_{seq}");
    // SQLite only honors `PRAGMA foreign_keys` changes outside a transaction, so adjust pragmas
    // before opening the internal savepoint and restore them after releasing/rolling back.
    conn.execute("PRAGMA foreign_keys = OFF; PRAGMA legacy_alter_table = ON;")?;
    #[cfg(feature = "x-default-strict")]
    if !orig_is_strict && saved_strict_tables != 0 {
        conn.execute("PRAGMA x_strict_tables = OFF;")?;
    }
    #[cfg(not(feature = "x-default-strict"))]
    let _ = orig_is_strict;

    conn.execute(&format!("SAVEPOINT {sp_name};"))?;

    let migration_res: Result<()> = (|| {
        // 1. Create replacement table with updated DDL.
        conn.execute(&new_create_sql)?;

        // 2. Copy all rows (validates NOT NULL, CHECK, UNIQUE, STRICT types on existing data).
        if !cols_csv.is_empty() {
            conn.execute(&format!(
                "INSERT INTO {q_schema}.{q_tmp} ({cols_csv}) SELECT {cols_csv} FROM {q_schema}.{q_table};"
            ))?;
        }

        // 3. Drop old table & rename replacement table to original name.
        conn.execute(&format!("DROP TABLE {q_schema}.{q_table};"))?;
        conn.execute(&format!(
            "ALTER TABLE {q_schema}.{q_tmp} RENAME TO {q_table};"
        ))?;

        // 4. Recreate indexes and triggers.
        for obj_sql in &saved_objects {
            conn.execute(obj_sql)?;
        }

        // 5. Verify foreign keys if FKs were enabled or a new FK constraint was added.
        let need_fk_check = saved_fk != 0
            || matches!(
                cmd.action,
                RichAlterAction::AddConstraint { is_fk: true, .. }
            );
        if need_fk_check {
            let fk_rows = conn.query(
                &format!("PRAGMA {q_schema}.foreign_key_check({q_table})"),
                &[],
            )?;
            if !fk_rows.rows.is_empty() {
                return Err(SqliteError::new(
                    ErrorCode::Constraint,
                    "FOREIGN KEY constraint failed",
                ));
            }
        }
        Ok(())
    })();

    let final_res = match migration_res {
        Ok(()) => conn.execute(&format!("RELEASE SAVEPOINT {sp_name};")).map(|_| ()),
        Err(err) => {
            let _ = conn.execute(&format!(
                "ROLLBACK TO SAVEPOINT {sp_name}; RELEASE SAVEPOINT {sp_name};"
            ));
            Err(err)
        }
    };

    // Always restore pragma flags cleanly after the savepoint ends.
    let _ = conn.execute(&format!(
        "PRAGMA foreign_keys = {saved_fk}; PRAGMA legacy_alter_table = {saved_legacy};"
    ));
    #[cfg(feature = "x-default-strict")]
    if !orig_is_strict && saved_strict_tables != 0 {
        let _ = conn.execute(&format!("PRAGMA x_strict_tables = {saved_strict_tables};"));
    }

    final_res
}
