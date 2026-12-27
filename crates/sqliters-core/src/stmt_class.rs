//! Lightweight token-head statement classification (`StmtHead`, `StmtCategory`), PRAGMA value
//! helpers, and `PRAGMA function_list` metadata (zero AST — all real parsing and syntax
//! diagnostics are performed by Lemon `parse.y` in `sqliters-codegen`).
#![forbid(unsafe_code)]

use sqliters_syntax::{QualifiedName, Token, TokenKind, dequote, tokenize};
use sqliters_types::Value;

use crate::db_set::DatabaseSet;
use crate::exec_ctx::*;
use crate::execution_context::FunctionRegistry;

/// Parsed PRAGMA argument extracted from the leading token stream (`PRAGMA name = val` / `(val)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PragmaArg {
    Integer(i64),
    Ident(String),
    String(String),
}

/// Lightweight, zero-AST statement head extracted from the first few tokens of one SQL statement.
///
/// Full parsing, syntax validation, `pzTail`, and semantic checks are performed once by
/// `sqliters-codegen` (`tokenize.c` + Lemon `parse.y`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StmtHead {
    Explain {
        query_plan: bool,
        inner: Box<StmtHead>,
    },
    Select,
    Insert {
        target: Option<QualifiedName>,
        has_returning: bool,
    },
    Update {
        target: Option<QualifiedName>,
        has_returning: bool,
    },
    Delete {
        target: Option<QualifiedName>,
        has_returning: bool,
    },
    CreateTable {
        temp: bool,
        is_virtual: bool,
        target: Option<QualifiedName>,
    },
    DropTable {
        target: Option<QualifiedName>,
    },
    Pragma {
        schema: Option<String>,
        name: String,
        value: Option<PragmaArg>,
    },
    Begin {
        deferred: bool,
    },
    Commit,
    Rollback {
        has_to: bool,
    },
    Savepoint,
    Release(String),
    Attach,
    Detach,
    Vacuum,
    /// `CREATE INDEX/VIEW/TRIGGER`, `DROP INDEX/VIEW/TRIGGER`, `ALTER`, `REINDEX`, `ANALYZE`
    WriteOther(String),
    /// Unrecognized / invalid leading token (syntax error reported by `sqliters-codegen`).
    Other(String),
}

/// Fast zero-allocation classification of common single-statement SQL heads (`INSERT INTO tbl`,
/// `UPDATE tbl`, `DELETE FROM tbl`, `SELECT`, `VALUES`, `BEGIN;`, `COMMIT;`) without running the
/// full lexer (`sqliters_syntax::tokenize`). Returns `None` to fall back to the full tokenizer
/// for any edge case (comments, quoted/qualified names, `RETURNING`, `OR`, `WITH`, `EXPLAIN`,
/// `PRAGMA`, DDL, etc.).
fn fast_head_from_sql(sql: &str) -> Option<StmtHead> {
    #[inline]
    fn skip_ws(b: &[u8], mut i: usize) -> usize {
        while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r' | 0x0c) {
            i += 1;
        }
        i
    }
    #[inline]
    fn is_ident_start(c: u8) -> bool {
        c.is_ascii_alphabetic() || c == b'_'
    }
    #[inline]
    fn is_ident_cont(c: u8) -> bool {
        c.is_ascii_alphanumeric() || c == b'_'
    }
    #[inline]
    fn read_word(b: &[u8], i: usize) -> Option<(&str, usize)> {
        if i >= b.len() || !is_ident_start(b[i]) {
            return None;
        }
        let mut j = i + 1;
        while j < b.len() && is_ident_cont(b[j]) {
            j += 1;
        }
        std::str::from_utf8(&b[i..j]).ok().map(|w| (w, j))
    }
    #[inline]
    fn contains_returning_ascii(b: &[u8]) -> bool {
        b.windows(9).any(|w| w.eq_ignore_ascii_case(b"returning"))
    }

    let b = sql.as_bytes();
    let i = skip_ws(b, 0);
    let (w0, i1) = read_word(b, i)?;
    if w0.eq_ignore_ascii_case("select") || w0.eq_ignore_ascii_case("values") {
        return Some(StmtHead::Select);
    }
    if w0.eq_ignore_ascii_case("insert") {
        let i2 = skip_ws(b, i1);
        let (w1, i3) = read_word(b, i2)?;
        if !w1.eq_ignore_ascii_case("into") {
            return None;
        }
        let i4 = skip_ws(b, i3);
        let (tbl, i5) = read_word(b, i4)?;
        let i6 = skip_ws(b, i5);
        // Reject qualified names (`db.tbl`), aliases (`AS`), or RETURNING.
        if i6 < b.len() && b[i6] == b'.' {
            return None;
        }
        if contains_returning_ascii(&b[i6..]) {
            return None;
        }
        return Some(StmtHead::Insert {
            target: Some(QualifiedName::unqualified(tbl.to_owned())),
            has_returning: false,
        });
    }
    if w0.eq_ignore_ascii_case("update") {
        let i2 = skip_ws(b, i1);
        let (tbl, i3) = read_word(b, i2)?;
        if tbl.eq_ignore_ascii_case("or") {
            return None;
        }
        let i4 = skip_ws(b, i3);
        if i4 < b.len() && b[i4] == b'.' {
            return None;
        }
        if contains_returning_ascii(&b[i4..]) {
            return None;
        }
        return Some(StmtHead::Update {
            target: Some(QualifiedName::unqualified(tbl.to_owned())),
            has_returning: false,
        });
    }
    if w0.eq_ignore_ascii_case("delete") {
        let i2 = skip_ws(b, i1);
        let (w1, i3) = read_word(b, i2)?;
        if !w1.eq_ignore_ascii_case("from") {
            return None;
        }
        let i4 = skip_ws(b, i3);
        let (tbl, i5) = read_word(b, i4)?;
        let i6 = skip_ws(b, i5);
        if i6 < b.len() && b[i6] == b'.' {
            return None;
        }
        if contains_returning_ascii(&b[i6..]) {
            return None;
        }
        return Some(StmtHead::Delete {
            target: Some(QualifiedName::unqualified(tbl.to_owned())),
            has_returning: false,
        });
    }
    if w0.eq_ignore_ascii_case("begin") {
        let i2 = skip_ws(b, i1);
        if i2 == b.len() || b[i2] == b';' {
            return Some(StmtHead::Begin { deferred: true });
        }
        return None;
    }
    if w0.eq_ignore_ascii_case("commit") || w0.eq_ignore_ascii_case("end") {
        let i2 = skip_ws(b, i1);
        if i2 == b.len() || b[i2] == b';' {
            return Some(StmtHead::Commit);
        }
        return None;
    }
    None
}

impl StmtHead {
    /// Extracts a lightweight [`StmtHead`] from the first SQL statement in `sql` without building
    /// an AST. Returns `None` only when `sql` contains nothing but whitespace, comments, or `;`.
    pub(crate) fn from_sql(sql: &str) -> Option<Self> {
        if let Some(head) = fast_head_from_sql(sql) {
            return Some(head);
        }
        let first = sqliters_syntax::split_first_statement(sql).0;
        let Ok(tokens) = tokenize(first) else {
            // Lexical error (unterminated literal/comment etc.): let `sqliters-codegen` report
            // C's exact error message and byte offset.
            return Some(Self::Other("SyntaxError".to_owned()));
        };
        let toks: Vec<&Token<'_>> = tokens
            .iter()
            .filter(|t| !matches!(t.kind, TokenKind::Semi | TokenKind::Eof))
            .collect();
        if toks.is_empty() {
            return None;
        }
        Some(parse_head_tokens(&toks))
    }

    pub(crate) fn inner_body(&self) -> &Self {
        let mut cur = self;
        while let Self::Explain { inner, .. } = cur {
            cur = inner;
        }
        cur
    }

    #[inline]
    pub(crate) fn is_explain_mode(&self) -> i32 {
        match self {
            Self::Explain { query_plan: true, .. } => 2,
            Self::Explain { .. } => 1,
            _ => 0,
        }
    }

    #[inline]
    pub(crate) fn is_select(&self) -> bool {
        matches!(self, Self::Select)
    }

    #[inline]
    pub(crate) fn is_dml(&self) -> bool {
        matches!(
            self,
            Self::Insert { .. } | Self::Update { .. } | Self::Delete { .. }
        )
    }

    #[inline]
    pub(crate) fn is_write_program_kind(&self) -> bool {
        matches!(
            self,
            Self::Insert { .. }
                | Self::Update { .. }
                | Self::Delete { .. }
                | Self::CreateTable { .. }
                | Self::DropTable { .. }
                | Self::WriteOther(_)
                | Self::Begin { .. }
                | Self::Commit
                | Self::Rollback { .. }
                | Self::Savepoint
                | Self::Release(_)
        )
    }

    pub(crate) fn dml_target(&self) -> Option<&QualifiedName> {
        match self {
            Self::Insert { target, .. }
            | Self::Update { target, .. }
            | Self::Delete { target, .. } => target.as_ref(),
            _ => None,
        }
    }

    pub(crate) fn stat1_target(&self) -> Option<&QualifiedName> {
        match self {
            Self::Insert { target, .. }
            | Self::Update { target, .. }
            | Self::Delete { target, .. }
            | Self::DropTable { target } => target.as_ref(),
            _ => None,
        }
    }

    pub(crate) fn has_returning(&self) -> bool {
        matches!(
            self,
            Self::Insert { has_returning: true, .. }
                | Self::Update { has_returning: true, .. }
                | Self::Delete { has_returning: true, .. }
        )
    }

    pub(crate) fn creates_temp_table(&self) -> bool {
        matches!(
            self,
            Self::CreateTable {
                temp,
                is_virtual: false,
                target,
            } if *temp
                || target
                    .as_ref()
                    .and_then(|t| t.schema.as_deref())
                    .is_some_and(|s| s.eq_ignore_ascii_case("temp"))
        )
    }

    pub(crate) fn kind_label(&self) -> String {
        match self {
            Self::Explain { .. } => "Explain".to_owned(),
            Self::Select => "Select".to_owned(),
            Self::Insert { .. } => "Insert".to_owned(),
            Self::Update { .. } => "Update".to_owned(),
            Self::Delete { .. } => "Delete".to_owned(),
            Self::CreateTable { is_virtual: true, .. } => "CreateVirtualTable".to_owned(),
            Self::CreateTable { .. } => "CreateTable".to_owned(),
            Self::DropTable { .. } => "DropTable".to_owned(),
            Self::Pragma { name, .. } => format!("Pragma {}", name.to_ascii_lowercase()),
            Self::Begin { .. } => "Begin".to_owned(),
            Self::Commit => "Commit".to_owned(),
            Self::Rollback { .. } => "Rollback".to_owned(),
            Self::Savepoint => "Savepoint".to_owned(),
            Self::Release(_) => "Release".to_owned(),
            Self::Attach => "AttachDatabase".to_owned(),
            Self::Detach => "DetachDatabase".to_owned(),
            Self::Vacuum => "Vacuum".to_owned(),
            Self::WriteOther(k) | Self::Other(k) => k.clone(),
        }
    }
}

fn parse_qname_at(toks: &[&Token<'_>], idx: usize) -> Option<QualifiedName> {
    let t0 = toks.get(idx)?;
    let name0 = dequote(t0.text);
    if toks.get(idx + 1).is_some_and(|t| t.kind == TokenKind::Dot)
        && let Some(t2) = toks.get(idx + 2)
    {
        Some(QualifiedName::qualified(name0, dequote(t2.text)))
    } else {
        Some(QualifiedName::unqualified(name0))
    }
}

fn tokens_have_top_level_returning(toks: &[&Token<'_>]) -> bool {
    let mut depth = 0usize;
    for t in toks {
        match t.kind {
            TokenKind::Lp => depth += 1,
            TokenKind::Rp => depth = depth.saturating_sub(1),
            _ if depth == 0 && t.text.eq_ignore_ascii_case("returning") => return true,
            _ => {}
        }
    }
    false
}

fn parse_pragma_value_tokens(toks: &[&Token<'_>], check_pragma: bool) -> Option<PragmaArg> {
    if toks.is_empty() {
        return None;
    }
    let mut neg = false;
    let mut idx = 0usize;
    if toks[idx].kind == TokenKind::Minus {
        neg = true;
        idx += 1;
    } else if toks[idx].kind == TokenKind::Plus {
        idx += 1;
    }
    let tok = toks.get(idx)?;
    match tok.kind {
        TokenKind::Integer | TokenKind::Float if check_pragma => {
            let digits = if tok.kind == TokenKind::Float {
                tok.text
                    .split(|ch: char| !ch.is_ascii_digit())
                    .next()
                    .unwrap_or_default()
            } else {
                tok.text
            };
            match sqliters_syntax::token::parse_int_literal(digits) {
                Ok(Some(value)) if (0..=i64::from(i32::MAX)).contains(&value) => {
                    Some(PragmaArg::Integer(value))
                }
                _ => Some(PragmaArg::String(if neg {
                    format!("-{}", tok.text)
                } else {
                    tok.text.to_owned()
                })),
            }
        }
        TokenKind::Integer => {
            if let Ok(Some(n)) = sqliters_syntax::token::parse_int_literal(tok.text) {
                if let Some(signed) = n.checked_mul(if neg { -1 } else { 1 }) {
                    Some(PragmaArg::Integer(signed))
                } else {
                    Some(PragmaArg::String(if neg {
                        format!("-{}", tok.text)
                    } else {
                        tok.text.to_owned()
                    }))
                }
            } else {
                Some(PragmaArg::Ident(tok.text.to_owned()))
            }
        }
        TokenKind::Float => Some(PragmaArg::String(if neg {
            format!("-{}", tok.text)
        } else {
            tok.text.to_owned()
        })),
        TokenKind::StringLiteral | TokenKind::QuotedId => Some(PragmaArg::String(dequote(tok.text))),
        _ => {
            if neg {
                Some(PragmaArg::Ident(format!("-{}", dequote(tok.text))))
            } else {
                Some(PragmaArg::Ident(dequote(tok.text)))
            }
        }
    }
}

fn parse_head_tokens(toks: &[&Token<'_>]) -> StmtHead {
    let Some(first) = toks.first() else {
        return StmtHead::Other(String::new());
    };
    match first.kind {
        TokenKind::Explain => {
            let (query_plan, rest) = if toks.get(1).is_some_and(|t| t.kind == TokenKind::Query)
                && toks.get(2).is_some_and(|t| t.kind == TokenKind::Plan)
            {
                (true, &toks[3..])
            } else {
                (false, &toks[1..])
            };
            StmtHead::Explain {
                query_plan,
                inner: Box::new(parse_head_tokens(rest)),
            }
        }
        TokenKind::Select | TokenKind::Values => StmtHead::Select,
        TokenKind::With => {
            let mut depth = 0usize;
            for (i, t) in toks.iter().enumerate().skip(1) {
                match t.kind {
                    TokenKind::Lp => depth += 1,
                    TokenKind::Rp => depth = depth.saturating_sub(1),
                    TokenKind::Select
                    | TokenKind::Values
                    | TokenKind::Insert
                    | TokenKind::Replace
                    | TokenKind::Update
                    | TokenKind::Delete
                        if depth == 0 =>
                    {
                        return parse_head_tokens(&toks[i..]);
                    }
                    _ => {}
                }
            }
            StmtHead::Select
        }
        TokenKind::Insert | TokenKind::Replace => {
            let mut i = 1;
            if first.kind == TokenKind::Insert
                && toks.get(i).is_some_and(|t| t.kind == TokenKind::Or)
            {
                i += 2;
            }
            if toks.get(i).is_some_and(|t| t.kind == TokenKind::Into) {
                i += 1;
            }
            StmtHead::Insert {
                target: parse_qname_at(toks, i),
                has_returning: tokens_have_top_level_returning(toks),
            }
        }
        TokenKind::Update => {
            let mut i = 1;
            if toks.get(i).is_some_and(|t| t.kind == TokenKind::Or) {
                i += 2;
            }
            StmtHead::Update {
                target: parse_qname_at(toks, i),
                has_returning: tokens_have_top_level_returning(toks),
            }
        }
        TokenKind::Delete => {
            let mut i = 1;
            if toks.get(i).is_some_and(|t| t.kind == TokenKind::From) {
                i += 1;
            }
            StmtHead::Delete {
                target: parse_qname_at(toks, i),
                has_returning: tokens_have_top_level_returning(toks),
            }
        }
        TokenKind::Create => {
            let mut i = 1;
            let mut temp = false;
            if toks.get(i).is_some_and(|t| t.kind == TokenKind::Temp) {
                temp = true;
                i += 1;
            }
            let is_virtual = toks.get(i).is_some_and(|t| t.kind == TokenKind::Virtual);
            if is_virtual {
                i += 1;
            }
            if toks.get(i).is_some_and(|t| t.kind == TokenKind::Unique) {
                i += 1;
            }
            match toks.get(i).map(|t| t.kind) {
                Some(TokenKind::Table) => {
                    let mut j = i + 1;
                    if toks.get(j).is_some_and(|t| t.kind == TokenKind::If)
                        && toks.get(j + 1).is_some_and(|t| t.kind == TokenKind::Not)
                        && toks.get(j + 2).is_some_and(|t| t.kind == TokenKind::Exists)
                    {
                        j += 3;
                    }
                    StmtHead::CreateTable {
                        temp,
                        is_virtual,
                        target: parse_qname_at(toks, j),
                    }
                }
                Some(TokenKind::Index) => StmtHead::WriteOther("CreateIndex".to_owned()),
                Some(TokenKind::View) => StmtHead::WriteOther("CreateView".to_owned()),
                Some(TokenKind::Trigger) => StmtHead::WriteOther("CreateTrigger".to_owned()),
                _ => StmtHead::WriteOther("Create".to_owned()),
            }
        }
        TokenKind::Drop => match toks.get(1).map(|t| t.kind) {
            Some(TokenKind::Table) => {
                let mut j = 2;
                if toks.get(j).is_some_and(|t| t.kind == TokenKind::If)
                    && toks.get(j + 1).is_some_and(|t| t.kind == TokenKind::Exists)
                {
                    j += 2;
                }
                StmtHead::DropTable {
                    target: parse_qname_at(toks, j),
                }
            }
            Some(TokenKind::Index) => StmtHead::WriteOther("DropIndex".to_owned()),
            Some(TokenKind::View) => StmtHead::WriteOther("DropView".to_owned()),
            Some(TokenKind::Trigger) => StmtHead::WriteOther("DropTrigger".to_owned()),
            _ => StmtHead::WriteOther("Drop".to_owned()),
        },
        TokenKind::Alter => StmtHead::WriteOther("AlterTable".to_owned()),
        TokenKind::Reindex => StmtHead::WriteOther("Reindex".to_owned()),
        TokenKind::Analyze => StmtHead::WriteOther("Analyze".to_owned()),
        TokenKind::Begin => {
            let deferred = !toks.get(1).is_some_and(|t| {
                matches!(t.kind, TokenKind::Immediate | TokenKind::Exclusive)
            });
            StmtHead::Begin { deferred }
        }
        TokenKind::Commit | TokenKind::End => StmtHead::Commit,
        TokenKind::Rollback => {
            let has_to = toks.iter().skip(1).any(|t| t.kind == TokenKind::To);
            StmtHead::Rollback { has_to }
        }
        TokenKind::Savepoint => StmtHead::Savepoint,
        TokenKind::Release => {
            let mut i = 1;
            if toks.get(i).is_some_and(|t| t.kind == TokenKind::Savepoint) {
                i += 1;
            }
            let name = toks.get(i).map(|t| dequote(t.text)).unwrap_or_default();
            StmtHead::Release(name)
        }
        TokenKind::Attach => StmtHead::Attach,
        TokenKind::Detach => StmtHead::Detach,
        TokenKind::Vacuum => StmtHead::Vacuum,
        TokenKind::Pragma => {
            let mut i = 1;
            let (schema, name) = if toks.get(i + 1).is_some_and(|t| t.kind == TokenKind::Dot) {
                let s = toks.get(i).map(|t| dequote(t.text));
                i += 2;
                let n = toks.get(i).map(|t| dequote(t.text)).unwrap_or_default();
                i += 1;
                (s, n)
            } else {
                let n = toks.get(i).map(|t| dequote(t.text)).unwrap_or_default();
                i += 1;
                (None, n)
            };
            let check_pragma = name.eq_ignore_ascii_case("integrity_check")
                || name.eq_ignore_ascii_case("quick_check")
                || {
                    #[cfg(feature = "x-integrity-check-fk")]
                    {
                        name.eq_ignore_ascii_case("x_full_integrity_check")
                    }
                    #[cfg(not(feature = "x-integrity-check-fk"))]
                    {
                        false
                    }
                };
            let value = match toks.get(i).map(|t| t.kind) {
                Some(TokenKind::Eq) => parse_pragma_value_tokens(&toks[i + 1..], check_pragma),
                Some(TokenKind::Lp) => {
                    let end = toks[i + 1..]
                        .iter()
                        .position(|t| t.kind == TokenKind::Rp)
                        .map_or(toks.len(), |pos| i + 1 + pos);
                    parse_pragma_value_tokens(&toks[i + 1..end], check_pragma)
                }
                _ => None,
            };
            StmtHead::Pragma {
                schema,
                name,
                value,
            }
        }
        _ => StmtHead::Other(first.text.to_owned()),
    }
}

/// Classify `stmt` into its execution lease category.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StmtCategory {
    /// `BEGIN`, `COMMIT`, `ROLLBACK`, `SAVEPOINT`, `RELEASE`
    Control,
    /// Pragmas / `ATTACH` / `DETACH` that manage their own locks without a wrapper tx
    NoLockPragma,
    /// `SELECT`, `EXPLAIN`, and read-transaction `PRAGMA`s
    Read,
    /// `INSERT`, `UPDATE`, `DELETE`, DDL, `REINDEX`, `ANALYZE`, and header-writing `PRAGMA`s
    Write,
    /// `VACUUM [schema] [INTO expr]`
    Vacuum,
}

/// Returns `true` when `stmt` verifies `sqlite_schema` cookie on `step()` (`OP_Transaction` `P3 != 0`).
pub(crate) fn stmt_requires_schema(stmt: &StmtHead) -> bool {
    match stmt {
        StmtHead::Begin { .. }
        | StmtHead::Commit
        | StmtHead::Rollback { .. }
        | StmtHead::Savepoint
        | StmtHead::Release(_)
        | StmtHead::Attach
        | StmtHead::Detach => false,
        StmtHead::Pragma { name, value, .. } => match name.to_ascii_uppercase().as_str() {
            "TABLE_INFO" | "TABLE_XINFO" => value.is_some(),
            "INDEX_LIST" | "INDEX_INFO" | "FOREIGN_KEY_LIST" | "FOREIGN_KEY_CHECK"
            | "INTEGRITY_CHECK" | "QUICK_CHECK" | "WAL_CHECKPOINT" => true,
            #[cfg(feature = "x-integrity-check-fk")]
            "X_FULL_INTEGRITY_CHECK" => true,
            _ => false,
        },
        _ => true,
    }
}

/// Classifies `stmt` into its execution lease category.
pub(crate) fn classify_stmt_category(stmt: &StmtHead) -> StmtCategory {
    match stmt {
        StmtHead::Begin { .. }
        | StmtHead::Commit
        | StmtHead::Rollback { .. }
        | StmtHead::Savepoint
        | StmtHead::Release(_) => StmtCategory::Control,
        StmtHead::Attach | StmtHead::Detach => StmtCategory::NoLockPragma,
        StmtHead::Vacuum => StmtCategory::Vacuum,
        StmtHead::Select | StmtHead::Explain { .. } => StmtCategory::Read,
        StmtHead::Pragma { name, value, .. } => match name.to_ascii_uppercase().as_str() {
            "TABLE_INFO" | "TABLE_XINFO" if value.is_none() => StmtCategory::NoLockPragma,
            "INTEGRITY_CHECK" | "QUICK_CHECK" | "PAGE_COUNT" | "MAX_PAGE_COUNT"
            | "FREELIST_COUNT" | "FOREIGN_KEY_LIST" | "FOREIGN_KEY_CHECK" | "TABLE_INFO"
            | "TABLE_XINFO" | "INDEX_LIST" | "INDEX_INFO" | "INDEX_XINFO" | "DATA_VERSION"
            | "TABLE_LIST" => StmtCategory::Read,
            #[cfg(feature = "x-integrity-check-fk")]
            "X_FULL_INTEGRITY_CHECK" => StmtCategory::Read,
            "INCREMENTAL_VACUUM" => StmtCategory::Write,
            "USER_VERSION" | "APPLICATION_ID" | "DEFAULT_CACHE_SIZE" | "SCHEMA_VERSION" => {
                if value.is_some() {
                    StmtCategory::Write
                } else {
                    StmtCategory::Read
                }
            }
            _ => StmtCategory::NoLockPragma,
        },
        StmtHead::Insert { .. }
        | StmtHead::Update { .. }
        | StmtHead::Delete { .. }
        | StmtHead::CreateTable { .. }
        | StmtHead::DropTable { .. }
        | StmtHead::WriteOther(_)
        | StmtHead::Other(_) => StmtCategory::Write,
    }
}

pub(crate) fn is_check_pragma(stmt: &StmtHead) -> bool {
    matches!(stmt, StmtHead::Pragma { name, .. }
        if name.eq_ignore_ascii_case("integrity_check") || name.eq_ignore_ascii_case("quick_check"))
}

pub(crate) fn pragma_to_string(pv: &PragmaArg) -> String {
    match pv {
        PragmaArg::Integer(i) => i.to_string(),
        PragmaArg::Ident(s) | PragmaArg::String(s) => s.clone(),
    }
}

/// Token-level check for whether `sql` references the `TEMP` catalog (`temp.*`,
/// `sqlite_temp_master`/`sqlite_temp_schema`, or `CREATE TEMP ...`), replacing the old AST walker.
pub(crate) fn sql_references_temp_catalog(
    head: &StmtHead,
    sql: &str,
    db_set: &DatabaseSet,
) -> bool {
    if matches!(head, StmtHead::Explain { .. }) {
        return false;
    }
    if head.creates_temp_table() {
        return true;
    }
    if let StmtHead::Pragma { schema, name, .. } = head {
        if schema
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("temp"))
        {
            return true;
        }
        if name.eq_ignore_ascii_case("table_list")
            || name.eq_ignore_ascii_case("integrity_check")
            || name.eq_ignore_ascii_case("quick_check")
            || name.eq_ignore_ascii_case("foreign_key_check")
            || {
                #[cfg(feature = "x-integrity-check-fk")]
                {
                    name.eq_ignore_ascii_case("x_full_integrity_check")
                }
                #[cfg(not(feature = "x-integrity-check-fk"))]
                {
                    false
                }
            }
        {
            return false;
        }
    }
    let Ok(tokens) = tokenize(sql) else {
        return false;
    };
    let temp_schema = &db_set.slots()[sqliters_types::DatabaseId::TEMP.index()].schema;
    for (i, tok) in tokens.iter().enumerate() {
        if matches!(tok.kind, TokenKind::Id | TokenKind::QuotedId | TokenKind::Temp) {
            let ident = dequote(tok.text);
            if ident.eq_ignore_ascii_case("sqlite_temp_master")
                || ident.eq_ignore_ascii_case("sqlite_temp_schema")
            {
                return true;
            }
            if ident.eq_ignore_ascii_case("temp")
                && tokens.get(i + 1).is_some_and(|t| t.kind == TokenKind::Dot)
            {
                return true;
            }
            if temp_schema.loaded
                && (temp_schema.find_user_table(&ident).is_some()
                    || temp_schema.find_view(&ident).is_some()
                    || temp_schema.find_virtual_table(&ident).is_some())
            {
                return true;
            }
        }
    }
    false
}

pub(crate) fn pragma_function_list(functions: &FunctionRegistry) -> QueryOutput {
    let mut rows = Vec::with_capacity(crate::vtab::SQLITE_BUILTIN_FUNCTION_LIST.len());
    for &(fname, ftype, narg, flags) in crate::vtab::enabled_builtin_function_list() {
        rows.push(vec![
            Value::Text(fname.to_owned()),
            Value::Integer(1),
            Value::Text(ftype.to_owned()),
            Value::Text("utf8".to_owned()),
            Value::Integer(narg),
            Value::Integer(flags),
        ]);
    }
    for (fname, ftype, narg, flags) in functions.pragma_function_entries() {
        rows.push(vec![
            Value::Text(fname),
            Value::Integer(0),
            Value::Text(ftype.to_owned()),
            Value::Text("utf8".to_owned()),
            Value::Integer(narg),
            Value::Integer(flags),
        ]);
    }
    QueryOutput {
        column_names: vec![
            "name".to_owned(),
            "builtin".to_owned(),
            "type".to_owned(),
            "enc".to_owned(),
            "narg".to_owned(),
            "flags".to_owned(),
        ],
        rows,
    }
}
