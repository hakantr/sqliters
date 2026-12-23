//! Recursive-descent SQL statement parser and Pratt precedence-climbing expression parser
//! modeled after `sqlite/src/parse.y`.
#![forbid(unsafe_code)]

use std::collections::HashMap;

use sqliters_types::{ErrorCode, Result, SQLITE_MAX_EXPR_DEPTH, SQLITE_MAX_FUNCTION_ARG, SqliteError};

use crate::ast::*;
use crate::complete::first_statement_end_offset;
use crate::token::{
    Token, TokenKind, decode_blob_literal, dequote, parse_float_literal, parse_int_literal,
    tokenize,
};

/// Byte span of a lexical token within the input SQL string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenSpan {
    pub offset: usize,
    pub len: usize,
}

/// Maps parsed identifier `String` allocations in an AST back to their exact lexical [`TokenSpan`]
/// in the source SQL string (used for structural `ALTER TABLE` SQL rewriting).
#[derive(Debug, Clone, Default)]
pub struct IdentSpanMap {
    by_ptr: HashMap<usize, TokenSpan>,
}

impl IdentSpanMap {
    /// Returns the source [`TokenSpan`] of an AST identifier string parsed by [`parse_one_with_spans`].
    #[inline]
    pub fn span_of(&self, ident: &str) -> Option<TokenSpan> {
        self.by_ptr.get(&(ident.as_ptr() as usize)).copied()
    }
}

thread_local! {
    static PARSE_NESTING: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Counts over the tokens of the last statement parsed on this thread (see
/// [`last_parse_counts`]).
#[derive(Clone, Copy, Default, Debug)]
pub struct ParseCounts {
    /// UNION, INTERSECT and EXCEPT keywords
    pub compound_ops: usize,
    /// host parameters (`?`, `?NNN`, `:AAA`, `@AAA`, `$AAA`)
    pub variables: usize,
    /// the largest `NNN` of a `?NNN`
    pub max_variable_number: u64,
}

thread_local! {
    static PARSE_COUNTS: std::cell::Cell<ParseCounts> = const {
        std::cell::Cell::new(ParseCounts { compound_ops: 0, variables: 0, max_variable_number: 0 })
    };
}

/// Upper bounds of what C's SQLITE_LIMIT_COMPOUND_SELECT and SQLITE_LIMIT_VARIABLE_NUMBER
/// checks count in the last statement parsed on this thread: a caller compares them with the
/// limits to know when C's own checks can apply.
pub fn last_parse_counts() -> ParseCounts {
    PARSE_COUNTS.with(std::cell::Cell::get)
}

fn note_parse_nesting(n: usize) {
    PARSE_NESTING.with(|c| if n > c.get() { c.set(n) });
}

/// An upper estimate of how deep the expressions of the last statement parsed on this thread
/// nest (recursion depth plus operator chains): a caller compares it with C's limits
/// (SQLITE_LIMIT_EXPR_DEPTH, SQLITE_LIMIT_PARSER_DEPTH) to know when C's own checks can apply.
pub fn last_parse_nesting() -> usize {
    PARSE_NESTING.with(std::cell::Cell::get)
}

thread_local! {
    static SCHEMA_PARSE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` with the parser in `db->init.busy` mode: the statements of a schema being read,
/// where parse.y ignores what it reports for new SQL (e.g. COLLATE / ASC / DESC after a name
/// of an `eidlist`).
pub fn with_schema_parse<R>(f: impl FnOnce() -> R) -> R {
    let prev = SCHEMA_PARSE.with(|c| c.replace(true));
    let r = f();
    SCHEMA_PARSE.with(|c| c.set(prev));
    r
}

/// Parses a single SQL statement from the beginning of `sql`, returning `(Some(stmt), remaining_tail)`
/// or `(None, "")` if `sql` contains only whitespace, comments, and/or empty semicolons.
pub fn parse_one(sql: &str) -> Result<(Option<Stmt>, &str)> {
    let (stmt, _spans, tail) = parse_one_inner(sql, false, false, SQLITE_MAX_FUNCTION_ARG)?;
    Ok((stmt, tail))
}

/// Parses a statement for preparation, where trigger body validation can consult the schema.
#[doc(hidden)]
pub fn parse_one_for_prepare(sql: &str) -> Result<(Option<Stmt>, &str)> {
    parse_one_for_prepare_limited(sql, SQLITE_MAX_FUNCTION_ARG)
}

/// Parses application SQL with its connection's function argument limit.
#[doc(hidden)]
pub fn parse_one_for_prepare_limited(sql: &str, function_arg_limit: usize) -> Result<(Option<Stmt>, &str)> {
    let (stmt, _spans, tail) = parse_one_inner(sql, false, true, function_arg_limit.min(SQLITE_MAX_FUNCTION_ARG))?;
    Ok((stmt, tail))
}

thread_local! {
    /// Set when the parser builds a parenthesized FROM list of more than one term (C's
    /// SF_NestedFrom subquery).
    static NESTED_FROM_SEEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the first statement of `sql` has a parenthesized FROM list of more than one term
/// that is not the leading term of its FROM clause (an SF_NestedFrom subquery in C).
pub fn sql_has_nested_from(sql: &str) -> bool {
    NESTED_FROM_SEEN.with(|c| c.set(false));
    let _ = parse_one(sql);
    NESTED_FROM_SEEN.with(std::cell::Cell::get)
}

/// Parses a single SQL statement while recording the exact source [`TokenSpan`] of every parsed
/// identifier in the returned [`IdentSpanMap`].
pub fn parse_one_with_spans(sql: &str) -> Result<(Option<Stmt>, IdentSpanMap, &str)> {
    parse_one_inner(sql, true, false, SQLITE_MAX_FUNCTION_ARG)
}

/// Returns the collation named by the root of one CREATE INDEX term.
pub fn parse_index_term_outer_collation(sql: &str) -> Result<Option<String>> {
    let mut tokens = tokenize(sql)?;
    disambiguate_window_keywords(&mut tokens);
    let mut parser = Parser::new(sql, &tokens, false);
    let expr = parser.parse_expr()?;
    if !parser.eat(TokenKind::Asc) {
        parser.eat(TokenKind::Desc);
    }
    parser.expect(TokenKind::Eof)?;
    Ok(match expr {
        Expr::Collate { collation, .. } => Some(collation),
        _ => None,
    })
}

fn parse_one_inner(
    sql: &str,
    track_spans: bool,
    defer_trigger_returning: bool,
    function_arg_limit: usize,
) -> Result<(Option<Stmt>, IdentSpanMap, &str)> {
    let prefix_end = first_statement_end_offset(sql);
    let prefix = &sql[..prefix_end];
    let mut tokens = match tokenize(prefix) {
        Ok(t) => t,
        Err(tok_err) => {
            // C runs the tokenizer and the parser together, so a syntax error in front of an
            // unrecognized token is the one reported: parse the text before the bad token.
            if let Some(off) = tok_err.offset
                && off > 0
                && prefix.is_char_boundary(off)
                && let Ok(mut head) = tokenize(&prefix[..off])
            {
                disambiguate_window_keywords(&mut head);
                let mut hp = Parser::new(&prefix[..off], &head, false);
                hp.function_arg_limit = function_arg_limit;
                while hp.eat(TokenKind::Semi) {}
                if !hp.at(TokenKind::Eof) {
                    match hp.parse_stmt() {
                        Err(e)
                            if e.offset.is_some_and(|o| o < off)
                                && e.message.ends_with("syntax error") =>
                        {
                            return Err(e);
                        }
                        Ok(_) if !hp.at(TokenKind::Semi) && !hp.at(TokenKind::Eof) => {
                            let tok = hp.peek();
                            return Err(hp.syntax_err_at(
                                tok,
                                format!("near \"{}\": syntax error", tok.text),
                            ));
                        }
                        _ => {}
                    }
                }
            }
            return Err(tok_err);
        }
    };
    disambiguate_window_keywords(&mut tokens);
    PARSE_NESTING.with(|c| c.set(0));
    PARSE_COUNTS.with(|c| {
        let mut counts = ParseCounts::default();
        for t in &tokens {
            match t.kind {
                TokenKind::Union | TokenKind::Intersect | TokenKind::Except => counts.compound_ops += 1,
                TokenKind::Variable => {
                    counts.variables += 1;
                    if let Some(n) = t.text.strip_prefix('?')
                        && !n.is_empty()
                    {
                        counts.max_variable_number =
                            counts.max_variable_number.max(n.parse::<u64>().unwrap_or(u64::MAX));
                    }
                }
                _ => {}
            }
        }
        c.set(counts);
    });
    let mut parser = Parser::new(prefix, &tokens, track_spans);
    parser.defer_trigger_returning = defer_trigger_returning;
    parser.function_arg_limit = function_arg_limit;
    while parser.eat(TokenKind::Semi) {}
    if parser.at(TokenKind::Eof) {
        return Ok((None, IdentSpanMap::default(), ""));
    }
    let stmt = parser.parse_stmt()?;
    if !parser.at(TokenKind::Semi) && !parser.at(TokenKind::Eof) {
        let tok = parser.peek();
        return Err(parser.syntax_err_at(tok, format!("near \"{}\": syntax error", tok.text)));
    }
    if let Some(kw) = parser.orphan_join_clause {
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("a JOIN clause is required before {kw}"),
        ));
    }
    let tail_off = if parser.at(TokenKind::Semi) {
        let semi = parser.advance();
        semi.offset + semi.text.len()
    } else {
        parser.peek().offset
    };
    Ok((Some(stmt), parser.ident_spans, &sql[tail_off..]))
}

/// Contextual lexer disambiguation for `WINDOW`, `OVER`, and `FILTER` (`analyzeWindowKeyword`,
/// `analyzeOverKeyword`, and `analyzeFilterKeyword` in `sqlite/src/tokenize.c:197-266, 686-695`).
fn disambiguate_window_keywords(tokens: &mut [Token<'_>]) {
    let is_get_token_id = |k: TokenKind| -> bool {
        k == TokenKind::StringLiteral
            || Parser::is_join_kw(k)
            || k == TokenKind::Window
            || k == TokenKind::Over
            || (Parser::can_be_ident(k) && k != TokenKind::Filter && k != TokenKind::Indexed)
    };

    let mut last_token: Option<TokenKind> = None;
    for i in 0..tokens.len() {
        let cur = tokens[i].kind;
        if cur == TokenKind::Eof {
            break;
        }
        if cur == TokenKind::Semi {
            last_token = Some(TokenKind::Semi);
            continue;
        }
        let next1 = tokens.get(i + 1).map_or(TokenKind::Eof, |t| t.kind);
        let next2 = tokens.get(i + 2).map_or(TokenKind::Eof, |t| t.kind);
        let resolved = match cur {
            TokenKind::Window => {
                if is_get_token_id(next1) && next2 == TokenKind::As {
                    TokenKind::Window
                } else {
                    TokenKind::Id
                }
            }
            TokenKind::Over => {
                if last_token == Some(TokenKind::Rp)
                    && (next1 == TokenKind::Lp || is_get_token_id(next1))
                {
                    TokenKind::Over
                } else {
                    TokenKind::Id
                }
            }
            TokenKind::Filter => {
                if last_token == Some(TokenKind::Rp) && next1 == TokenKind::Lp {
                    TokenKind::Filter
                } else {
                    TokenKind::Id
                }
            }
            other => other,
        };
        tokens[i].kind = resolved;
        last_token = Some(resolved);
    }
}

/// Parses all semicolon-separated SQL statements in `sql`.
pub fn parse_statements(mut sql: &str) -> Result<Vec<Stmt>> {
    let mut out = Vec::new();
    while !sql.is_empty() {
        let (maybe_stmt, tail) = parse_one(sql)?;
        if let Some(stmt) = maybe_stmt {
            out.push(stmt);
        }
        if tail.len() == sql.len() {
            break;
        }
        sql = tail;
    }
    Ok(out)
}

struct Parser<'a> {
    sql: &'a str,
    tokens: &'a [Token<'a>],
    pos: usize,
    expr_depth: usize,
    /// Nesting of SELECT statements (see `last_parse_nesting`).
    select_depth: usize,
    function_arg_limit: usize,
    max_param_idx: usize,
    named_params: HashMap<String, usize>,
    track_spans: bool,
    ident_spans: IdentSpanMap,
    orphan_join_clause: Option<&'static str>,
    in_trigger_body: bool,
    defer_trigger_returning: bool,
    /// `ccons ::= defer_subclause` before the column has a REFERENCES of its own:
    /// sqlite3DeferForeignKey applies it to the last foreign key of the table so far.
    pending_column_defer: Option<bool>,
}

impl<'a> Parser<'a> {
    fn new(sql: &'a str, tokens: &'a [Token<'a>], track_spans: bool) -> Self {
        Self {
            sql,
            tokens,
            pos: 0,
            expr_depth: 0,
            select_depth: 0,
            function_arg_limit: SQLITE_MAX_FUNCTION_ARG,
            max_param_idx: 0,
            named_params: HashMap::new(),
            track_spans,
            ident_spans: IdentSpanMap::default(),
            orphan_join_clause: None,
            in_trigger_body: false,
            defer_trigger_returning: false,
            pending_column_defer: None,
        }
    }

    #[inline]
    fn prev_token_end(&self) -> usize {
        if self.pos == 0 {
            0
        } else {
            let prev = self.tokens[self.pos - 1];
            prev.offset + prev.text.len()
        }
    }

    #[inline]
    fn peek(&self) -> Token<'a> {
        self.tokens.get(self.pos).copied().unwrap_or(Token {
            kind: TokenKind::Eof,
            text: "",
            offset: self.sql.len(),
        })
    }

    #[inline]
    fn peek_n(&self, n: usize) -> Token<'a> {
        self.tokens.get(self.pos + n).copied().unwrap_or(Token {
            kind: TokenKind::Eof,
            text: "",
            offset: self.sql.len(),
        })
    }

    #[inline]
    fn at(&self, kind: TokenKind) -> bool {
        self.peek().kind == kind
    }

    fn advance(&mut self) -> Token<'a> {
        let tok = self.peek();
        if self.pos < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn eat(&mut self, kind: TokenKind) -> bool {
        if self.at(kind) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, kind: TokenKind) -> Result<Token<'a>> {
        let tok = self.peek();
        if tok.kind == kind {
            self.advance();
            Ok(tok)
        } else {
            Err(self.syntax_err_at(tok, format!("near \"{}\": syntax error", tok.text)))
        }
    }

    fn check_function_arguments(&self, name: Token<'a>, count: usize) -> Result<()> {
        if count > self.function_arg_limit {
            return Err(self.syntax_err_at(name, format!("too many arguments on function {}", name.text)));
        }
        Ok(())
    }

    fn syntax_err_at(&self, tok: Token<'a>, msg: impl Into<String>) -> SqliteError {
        let mut s = msg.into();
        if tok.kind == TokenKind::Eof && s == "near \"\": syntax error" {
            s = "incomplete input".to_owned();
        }
        SqliteError::syntax(s, tok.offset)
    }

    fn alloc_ident_from_token(&mut self, tok: Token<'a>) -> String {
        let raw = dequote(tok.text);
        if self.track_spans {
            let mut owned = String::with_capacity(raw.len().max(1));
            owned.push_str(&raw);
            self.ident_spans.by_ptr.insert(
                owned.as_ptr() as usize,
                TokenSpan {
                    offset: tok.offset,
                    len: tok.text.len(),
                },
            );
            owned
        } else {
            raw
        }
    }

    /// Parses an identifier, allowing SQLite fallback keywords (`%fallback ID` in `parse.y`).
    fn parse_ident(&mut self) -> Result<String> {
        let tok = self.peek();
        if Self::can_be_ident(tok.kind) {
            self.advance();
            Ok(self.alloc_ident_from_token(tok))
        } else {
            Err(self.syntax_err_at(tok, format!("near \"{}\": syntax error", tok.text)))
        }
    }

    /// Parses the ID or STRING after COLLATE in SQLite's grammar.
    fn parse_collation_name(&mut self) -> Result<String> {
        let tok = self.peek();
        if tok.kind == TokenKind::StringLiteral {
            self.advance();
            Ok(self.alloc_ident_from_token(tok))
        } else {
            self.parse_ident()
        }
    }

    const fn is_join_kw(kind: TokenKind) -> bool {
        matches!(
            kind,
            TokenKind::Cross
                | TokenKind::Full
                | TokenKind::Inner
                | TokenKind::Left
                | TokenKind::Natural
                | TokenKind::Outer
                | TokenKind::Right
        )
    }

    /// Parses a DDL object/column name (`nm ::= id | STRING | JOIN_KW` in `parse.y`).
    fn parse_nm(&mut self) -> Result<String> {
        let tok = self.peek();
        if Self::can_be_ident(tok.kind)
            || Self::is_join_kw(tok.kind)
            || tok.kind == TokenKind::StringLiteral
        {
            self.advance();
            Ok(self.alloc_ident_from_token(tok))
        } else {
            Err(self.syntax_err_at(tok, format!("near \"{}\": syntax error", tok.text)))
        }
    }

    /// parse.y `eidlist ::= nm collate sortorder` (parserAddExprIdListTerm): a COLLATE or a
    /// sort order after the name is "syntax error after column name" unless a schema is
    /// being read (`db->init.busy`), which ignores them.
    fn parse_eidlist_item(&mut self) -> Result<String> {
        let tok = self.peek();
        let name = self.parse_nm()?;
        let mut decorated = false;
        if self.eat(TokenKind::Collate) {
            let _ = self.parse_collation_name()?;
            decorated = true;
        }
        if self.eat(TokenKind::Asc) || self.eat(TokenKind::Desc) {
            decorated = true;
        }
        if decorated && !SCHEMA_PARSE.with(std::cell::Cell::get) {
            return Err(self.syntax_err_at(
                tok,
                format!("syntax error after column name \"{}\"", tok.text),
            ));
        }
        Ok(name)
    }

    /// Parses `[schema.]object_name` into a structural [`QualifiedName`].
    fn parse_qualified_name(&mut self) -> Result<QualifiedName> {
        Ok(self.parse_qualified_name_with_offset()?.0)
    }

    /// Parses `[schema.]object_name`, returning `(QualifiedName, byte_offset_of_unqualified_name_token)`.
    fn parse_qualified_name_with_offset(&mut self) -> Result<(QualifiedName, usize)> {
        let (qn, off, _) = self.parse_qualified_name_with_token()?;
        Ok((qn, off))
    }

    /// Parses `[schema.]object_name`, returning `(QualifiedName, byte_offset_of_unqualified_name_token, raw_unqualified_token_text)`.
    fn parse_qualified_name_with_token(&mut self) -> Result<(QualifiedName, usize, &'a str)> {
        let first_tok = self.peek();
        let first = self.parse_nm()?;
        if self.eat(TokenKind::Dot) {
            let second_tok = self.peek();
            let second = self.parse_nm()?;
            Ok((
                QualifiedName::qualified(first, second),
                second_tok.offset,
                second_tok.text,
            ))
        } else {
            Ok((
                QualifiedName::unqualified(first),
                first_tok.offset,
                first_tok.text,
            ))
        }
    }

    const fn can_be_ident(kind: TokenKind) -> bool {
        matches!(
            kind,
            TokenKind::Id
                | TokenKind::QuotedId
                | TokenKind::True
                | TokenKind::False
                | TokenKind::Abort
                | TokenKind::Action
                | TokenKind::After
                | TokenKind::Always
                | TokenKind::Analyze
                | TokenKind::Asc
                | TokenKind::Attach
                | TokenKind::Before
                | TokenKind::Begin
                | TokenKind::By
                | TokenKind::Cascade
                | TokenKind::Cast
                | TokenKind::ColumnKw
                | TokenKind::Conflict
                | TokenKind::Current
                | TokenKind::Database
                | TokenKind::Deferred
                | TokenKind::Desc
                | TokenKind::Detach
                | TokenKind::Do
                | TokenKind::Each
                | TokenKind::End
                | TokenKind::Exclude
                | TokenKind::Exclusive
                | TokenKind::Explain
                | TokenKind::Fail
                | TokenKind::Filter
                | TokenKind::First
                | TokenKind::Following
                | TokenKind::For
                | TokenKind::Generated
                | TokenKind::Glob
                | TokenKind::Groups
                | TokenKind::If
                | TokenKind::Ignore
                | TokenKind::Immediate
                | TokenKind::Indexed
                | TokenKind::Initially
                | TokenKind::Instead
                | TokenKind::Key
                | TokenKind::Last
                | TokenKind::Like
                | TokenKind::Match
                | TokenKind::Materialized
                | TokenKind::No
                | TokenKind::Nothing
                | TokenKind::Nulls
                | TokenKind::Of
                | TokenKind::Offset
                | TokenKind::Others
                | TokenKind::Over
                | TokenKind::Partition
                | TokenKind::Plan
                | TokenKind::Pragma
                | TokenKind::Preceding
                | TokenKind::Query
                | TokenKind::Raise
                | TokenKind::Range
                | TokenKind::Recursive
                | TokenKind::Regexp
                | TokenKind::Reindex
                | TokenKind::Release
                | TokenKind::Rename
                | TokenKind::Replace
                | TokenKind::Restrict
                | TokenKind::Rollback
                | TokenKind::Row
                | TokenKind::Rowid
                | TokenKind::Rows
                | TokenKind::Savepoint
                | TokenKind::Strict
                | TokenKind::Temp
                | TokenKind::Ties
                | TokenKind::Trigger
                | TokenKind::Unbounded
                | TokenKind::Vacuum
                | TokenKind::View
                | TokenKind::Virtual
                | TokenKind::Window
                | TokenKind::Without
                // (parse.y's %fallback ID also lists WITH and CTIME_KW)
                | TokenKind::With
                | TokenKind::CurrentDate
                | TokenKind::CurrentTime
                | TokenKind::CurrentTimestamp
        )
    }

    const fn is_soft_alias_kw(kind: TokenKind) -> bool {
        matches!(
            kind,
            TokenKind::Current
                | TokenKind::Exclude
                | TokenKind::False
                | TokenKind::Following
                | TokenKind::Groups
                | TokenKind::Others
                | TokenKind::Partition
                | TokenKind::Preceding
                | TokenKind::Range
                | TokenKind::Row
                | TokenKind::Rows
                | TokenKind::Ties
                | TokenKind::True
                | TokenKind::Unbounded
        )
    }

    // ========================================================================
    // Top-level Statements
    // ========================================================================

    fn parse_stmt(&mut self) -> Result<Stmt> {
        let start_tok = self.peek();
        match start_tok.kind {
            TokenKind::Explain => {
                self.advance();
                let mut query_plan = false;
                if self.eat(TokenKind::Query) {
                    self.expect(TokenKind::Plan)?;
                    query_plan = true;
                }
                let inner = self.parse_stmt()?;
                Ok(Stmt::Explain {
                    query_plan,
                    stmt: Box::new(inner),
                })
            }
            TokenKind::Begin => {
                self.advance();
                let mode = if self.eat(TokenKind::Deferred) {
                    TransactionMode::Deferred
                } else if self.eat(TokenKind::Immediate) {
                    TransactionMode::Immediate
                } else if self.eat(TokenKind::Exclusive) {
                    TransactionMode::Exclusive
                } else {
                    TransactionMode::Deferred
                };
                self.parse_trans_opt()?;
                Ok(Stmt::Begin { mode })
            }
            TokenKind::Commit | TokenKind::End => {
                self.advance();
                self.parse_trans_opt()?;
                Ok(Stmt::Commit)
            }
            TokenKind::Rollback => {
                self.advance();
                self.parse_trans_opt()?;
                let savepoint = if self.eat(TokenKind::To) {
                    let _ = self.eat(TokenKind::Savepoint);
                    Some(self.parse_nm()?)
                } else {
                    None
                };
                Ok(Stmt::Rollback { savepoint })
            }
            TokenKind::Savepoint => {
                self.advance();
                Ok(Stmt::Savepoint(self.parse_nm()?))
            }
            TokenKind::Release => {
                self.advance();
                let _ = self.eat(TokenKind::Savepoint);
                Ok(Stmt::Release(self.parse_nm()?))
            }
            TokenKind::Attach => {
                self.advance();
                if self.at(TokenKind::Database)
                    && !matches!(
                        self.peek_n(1).kind,
                        TokenKind::As | TokenKind::Dot | TokenKind::Concat
                    )
                {
                    self.advance();
                }
                let expr = self.parse_expr()?;
                self.expect(TokenKind::As)?;
                let schema_name = self.parse_expr()?;
                let key = if self.eat(TokenKind::Key) {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                Ok(Stmt::AttachDatabase {
                    expr,
                    schema_name,
                    key,
                })
            }
            TokenKind::Detach => {
                self.advance();
                if self.at(TokenKind::Database)
                    && !matches!(
                        self.peek_n(1).kind,
                        TokenKind::Semi | TokenKind::Eof | TokenKind::Dot | TokenKind::Concat
                    )
                {
                    self.advance();
                }
                let schema_name = self.parse_expr()?;
                Ok(Stmt::DetachDatabase { schema_name })
            }
            TokenKind::Create => self.parse_create(start_tok.offset),
            TokenKind::Drop => self.parse_drop(),
            TokenKind::Alter => self.parse_alter(),
            TokenKind::Insert | TokenKind::Replace => self.parse_insert(Vec::new()),
            TokenKind::Select | TokenKind::Values => {
                Ok(Stmt::Select(self.parse_select_after_with(Vec::new())?))
            }
            TokenKind::With => {
                let ctes = self.parse_with_clause()?;
                match self.peek().kind {
                    TokenKind::Select | TokenKind::Values => {
                        Ok(Stmt::Select(self.parse_select_after_with(ctes)?))
                    }
                    TokenKind::Insert | TokenKind::Replace => self.parse_insert(ctes),
                    TokenKind::Update => Ok(Stmt::Update(self.parse_update(ctes)?)),
                    TokenKind::Delete => Ok(Stmt::Delete(self.parse_delete(ctes)?)),
                    _ => {
                        let tok = self.peek();
                        Err(self.syntax_err_at(tok, format!("near \"{}\": syntax error", tok.text)))
                    }
                }
            }
            TokenKind::Update => Ok(Stmt::Update(self.parse_update(Vec::new())?)),
            TokenKind::Delete => Ok(Stmt::Delete(self.parse_delete(Vec::new())?)),
            TokenKind::Pragma => self.parse_pragma(),
            TokenKind::Vacuum => {
                self.advance();
                let mut schema = None;
                let mut into = None;
                if !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
                    if self.at(TokenKind::Into) {
                        if matches!(self.peek_n(1).kind, TokenKind::Semi | TokenKind::Eof) {
                            let tok = self.advance();
                            schema = Some(dequote(tok.text));
                        } else {
                            self.advance();
                            into = Some(self.parse_expr()?);
                        }
                    } else {
                        let schema_tok = self.peek();
                        schema = if schema_tok.kind == TokenKind::StringLiteral {
                            self.advance();
                            Some(dequote(schema_tok.text))
                        } else {
                            Some(self.parse_ident()?)
                        };
                        if self.eat(TokenKind::Into) {
                            into = Some(self.parse_expr()?);
                        }
                    }
                }
                if !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
                    let tok = self.peek();
                    return Err(
                        self.syntax_err_at(tok, format!("near \"{}\": syntax error", tok.text))
                    );
                }
                Ok(Stmt::Vacuum { schema, into })
            }
            TokenKind::Analyze => {
                self.advance();
                let target = if !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
                    Some(self.parse_qualified_name()?)
                } else {
                    None
                };
                Ok(Stmt::Analyze(target))
            }
            TokenKind::Reindex => {
                self.advance();
                let target = if !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
                    Some(self.parse_qualified_name()?)
                } else {
                    None
                };
                Ok(Stmt::Reindex(target))
            }
            _ => Err(self.syntax_err_at(
                start_tok,
                format!("near \"{}\": syntax error", start_tok.text),
            )),
        }
    }

    fn parse_virtual_table_args(&mut self) -> Result<Vec<String>> {
        let mut args = Vec::new();
        let mut depth = 0usize;
        let mut start = None;
        loop {
            let token = self.peek();
            match token.kind {
                TokenKind::Eof => return Err(self.syntax_err_at(token, "near \"\": syntax error")),
                TokenKind::Comma | TokenKind::Rp if depth == 0 => {
                    // sqlite3VtabArgExtend takes the span from the first to the last token.
                    if let Some(start) = start.take() {
                        args.push(self.sql[start..self.prev_token_end()].to_owned());
                    }
                    self.advance();
                    if token.kind == TokenKind::Rp {
                        return Ok(args);
                    }
                    continue;
                }
                TokenKind::Lp => depth += 1,
                TokenKind::Rp => depth -= 1,
                _ => {}
            }
            start.get_or_insert(token.offset);
            self.advance();
        }
    }

    fn parse_create(&mut self, stmt_start: usize) -> Result<Stmt> {
        self.expect(TokenKind::Create)?;
        let temp = self.eat(TokenKind::Temp);
        let unique = self.eat(TokenKind::Unique);

        if !temp && !unique && self.eat(TokenKind::Virtual) {
            self.expect(TokenKind::Table)?;
            let if_not_exists = if self.eat(TokenKind::If) {
                self.expect(TokenKind::Not)?;
                self.expect(TokenKind::Exists)?;
                true
            } else {
                false
            };
            let (name, name_offset) = self.parse_qualified_name_with_offset()?;
            self.expect(TokenKind::Using)?;
            let module_name = self.parse_nm()?;
            let args = if self.eat(TokenKind::Lp) {
                self.parse_virtual_table_args()?
            } else {
                Vec::new()
            };
            let body_end = self.prev_token_end();
            let end_off = self.peek().offset;
            let catalog_sql = format!("CREATE VIRTUAL TABLE {}", &self.sql[name_offset..body_end]);
            let raw_sql = self.sql[stmt_start..end_off].trim().to_owned();
            return Ok(Stmt::CreateVirtualTable {
                if_not_exists,
                name,
                module_name,
                args,
                catalog_sql,
                raw_sql,
            });
        }

        if !unique && self.eat(TokenKind::Table) {
            let if_not_exists = if self.eat(TokenKind::If) {
                self.expect(TokenKind::Not)?;
                self.expect(TokenKind::Exists)?;
                true
            } else {
                false
            };
            let (name, name_offset) = self.parse_qualified_name_with_offset()?;
            if self.eat(TokenKind::As) {
                let query = self.parse_select_stmt()?;
                return Ok(Stmt::CreateTableAs {
                    temp,
                    if_not_exists,
                    name,
                    query: Box::new(query),
                });
            }
            self.expect(TokenKind::Lp)?;

            let mut columns = Vec::new();
            let mut constraints = Vec::new();

            loop {
                if self.at_table_constraint_start() {
                    self.parse_table_conslist(&mut constraints)?;
                    // create_table_args ::= LP columnlist conslist_opt RP: after the
                    // constraints a comma can only start another table constraint
                    if self.eat(TokenKind::Comma) {
                        let bad = self.peek();
                        return Err(self.syntax_err_at(
                            bad, format!("near \"{}\": syntax error", bad.text),
                        ));
                    }
                } else {
                    columns.push(self.parse_column_def()?);
                    let n_prior = columns.len() - 1;
                    if let Some(d) = self.pending_column_defer.take()
                        && let Some(ColumnConstraint::ForeignKey { deferred, .. }) = columns
                            [..n_prior]
                            .iter_mut()
                            .rev()
                            .flat_map(|c| c.constraints.iter_mut().rev())
                            .find(|c| matches!(c, ColumnConstraint::ForeignKey { .. }))
                    {
                        *deferred = d;
                    }
                }
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::Rp)?;

            let mut without_rowid = false;
            let mut strict = false;
            // parse.y: `table_option ::= WITHOUT nm | nm`: any name is an option, and one that
            // is not ROWID after WITHOUT, or not STRICT, is "unknown table option: <name>".
            let is_nm = |k: TokenKind| {
                k == TokenKind::StringLiteral || Self::is_join_kw(k) || Self::can_be_ident(k)
            };
            let unknown_option = |text: &str| {
                SqliteError::new(ErrorCode::Error, format!("unknown table option: {text}"))
            };
            loop {
                if self.eat(TokenKind::Without) {
                    if !self.eat(TokenKind::Rowid) {
                        let tok = self.peek();
                        if is_nm(tok.kind) {
                            return Err(unknown_option(tok.text));
                        }
                        self.expect(TokenKind::Rowid)?;
                    }
                    without_rowid = true;
                } else if self.eat(TokenKind::Strict) {
                    strict = true;
                } else if is_nm(self.peek().kind) {
                    return Err(unknown_option(self.peek().text));
                } else {
                    break;
                }
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }

            let body_end = self.prev_token_end();
            let end_off = self.peek().offset;
            let catalog_sql = format!("CREATE TABLE {}", &self.sql[name_offset..body_end]);
            let raw_sql = self.sql[stmt_start..end_off].trim().to_owned();
            return Ok(Stmt::CreateTable(CreateTableStmt {
                temp,
                if_not_exists,
                name,
                columns,
                constraints,
                without_rowid,
                strict,
                catalog_sql,
                raw_sql,
            }));
        }

        if !temp && self.eat(TokenKind::Index) {
            let if_not_exists = if self.eat(TokenKind::If) {
                self.expect(TokenKind::Not)?;
                self.expect(TokenKind::Exists)?;
                true
            } else {
                false
            };
            let (name, name_offset) = self.parse_qualified_name_with_offset()?;
            self.expect(TokenKind::On)?;
            let table_name = self.parse_nm()?;
            self.expect(TokenKind::Lp)?;
            let mut columns = Vec::new();
            loop {
                columns.push(self.parse_indexed_column()?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::Rp)?;
            let where_clause = if self.eat(TokenKind::Where) {
                Some(self.parse_expr()?)
            } else {
                None
            };
            let body_end = self.prev_token_end();
            let end_off = self.peek().offset;
            let prefix = if unique {
                "CREATE UNIQUE INDEX "
            } else {
                "CREATE INDEX "
            };
            let catalog_sql = format!("{prefix}{}", &self.sql[name_offset..body_end]);
            let raw_sql = self.sql[stmt_start..end_off].trim().to_owned();
            return Ok(Stmt::CreateIndex(CreateIndexStmt {
                unique,
                if_not_exists,
                name,
                table_name,
                columns,
                where_clause,
                catalog_sql,
                raw_sql,
            }));
        }

        if !unique && self.eat(TokenKind::View) {
            let if_not_exists = if self.eat(TokenKind::If) {
                self.expect(TokenKind::Not)?;
                self.expect(TokenKind::Exists)?;
                true
            } else {
                false
            };
            let (name, name_offset) = self.parse_qualified_name_with_offset()?;
            let columns = if self.eat(TokenKind::Lp) {
                let mut cols = Vec::new();
                loop {
                    let col_name = self.parse_eidlist_item()?;
                    cols.push(col_name);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(TokenKind::Rp)?;
                Some(cols)
            } else {
                None
            };
            self.expect(TokenKind::As)?;
            let query = self.parse_select_stmt()?;
            let body_end = self.prev_token_end();
            let end_off = self.peek().offset;
            let catalog_sql = format!("CREATE VIEW {}", &self.sql[name_offset..body_end]);
            let raw_sql = self.sql[stmt_start..end_off].trim().to_owned();
            return Ok(Stmt::CreateView(CreateViewStmt {
                temp,
                if_not_exists,
                name,
                columns,
                query: Box::new(query),
                catalog_sql,
                raw_sql,
            }));
        }

        if !unique && self.eat(TokenKind::Trigger) {
            let if_not_exists = if self.eat(TokenKind::If) {
                self.expect(TokenKind::Not)?;
                self.expect(TokenKind::Exists)?;
                true
            } else {
                false
            };
            let (name, name_offset, name_tok_str) = self.parse_qualified_name_with_token()?;
            let timing = if self.eat(TokenKind::Before) {
                TriggerTiming::Before
            } else if self.eat(TokenKind::After) {
                TriggerTiming::After
            } else if self.eat(TokenKind::Instead) {
                self.expect(TokenKind::Of)?;
                TriggerTiming::InsteadOf
            } else {
                TriggerTiming::Before
            };

            let event = if self.eat(TokenKind::Insert) {
                TriggerEvent::Insert
            } else if self.eat(TokenKind::Delete) {
                TriggerEvent::Delete
            } else if self.eat(TokenKind::Update) {
                if self.eat(TokenKind::Of) {
                    let mut cols = Vec::new();
                    loop {
                        cols.push(self.parse_nm()?);
                        if !self.eat(TokenKind::Comma) {
                            break;
                        }
                    }
                    TriggerEvent::Update {
                        columns: Some(cols),
                    }
                } else {
                    TriggerEvent::Update { columns: None }
                }
            } else {
                let tok = self.peek();
                return Err(self.syntax_err_at(tok, format!("near \"{}\": syntax error", tok.text)));
            };

            self.expect(TokenKind::On)?;
            let on_table = self.parse_qualified_name()?;
            let for_each_row = if self.eat(TokenKind::For) {
                self.expect(TokenKind::Each)?;
                self.expect(TokenKind::Row)?;
                true
            } else {
                false
            };
            self.in_trigger_body = true;
            let when_clause = if self.eat(TokenKind::When) {
                Some(self.parse_expr()?)
            } else {
                None
            };

            self.expect(TokenKind::Begin)?;
            let mut body = Vec::new();
            let mut step_spans = Vec::new();
            loop {
                // trigger_cmd ::= scanpt(B) ... scanpt(E): from the step's first token to the
                // token after it (the SEMI), as triggerSpanDup() copies it
                let step_start = self.peek().offset;
                body.push(self.parse_trigger_step()?);
                let step_end = self.peek().offset;
                step_spans.push(trigger_span_dup(&self.sql[step_start..step_end.max(step_start)]));
                self.expect(TokenKind::Semi)?;
                if self.at(TokenKind::End) {
                    break;
                }
            }
            let end_tok = self.expect(TokenKind::End)?;
            self.in_trigger_body = false;
            let body_end = end_tok.offset + end_tok.text.len();
            let end_off = self.peek().offset;
            let catalog_sql = format!("CREATE TRIGGER {}", &self.sql[name_offset..body_end]);
            let raw_sql = self.sql[stmt_start..end_off].trim().to_owned();
            return Ok(Stmt::CreateTrigger(CreateTriggerStmt {
                temp,
                if_not_exists,
                name,
                name_token_text: name_tok_str.to_owned(),
                timing,
                event,
                on_table,
                for_each_row,
                when_clause,
                body,
                step_spans,
                catalog_sql,
                raw_sql,
            }));
        }

        let tok = self.peek();
        Err(self.syntax_err_at(
            tok,
            format!("near \"{}\": unsupported CREATE object", tok.text),
        ))
    }

    /// The rest of `typetoken ::= typename LP signed RP` / `typename LP signed COMMA signed RP`
    /// after the LP.
    fn parse_typetoken_args(&mut self) -> Result<()> {
        self.parse_signed_number()?;
        if self.eat(TokenKind::Comma) {
            self.parse_signed_number()?;
        }
        self.expect(TokenKind::Rp)?;
        Ok(())
    }

    /// `signed ::= plus_num | minus_num`: an INTEGER or FLOAT with at most one sign.
    fn parse_signed_number(&mut self) -> Result<()> {
        if !self.eat(TokenKind::Plus) {
            self.eat(TokenKind::Minus);
        }
        let tok = self.peek();
        if !matches!(tok.kind, TokenKind::Integer | TokenKind::Float) {
            return Err(self.syntax_err_at(tok, format!("near \"{}\": syntax error", tok.text)));
        }
        self.advance();
        Ok(())
    }

    fn parse_column_def(&mut self) -> Result<ColumnDef> {
        let name = self.parse_nm()?;
        let mut type_start: Option<usize> = None;

        // Read zero or more type words plus optional `(N)` or `(N, M)` precision
        while !self.at(TokenKind::Comma)
            && !self.at(TokenKind::Rp)
            // GENERATED has no action of its own in the typename states, so lempar.c's
            // yy_find_shift_action falls back to ID (%fallback) and it is a type word there:
            // `a integer generated always, b`. Only after a constraint does it start `ccons`.
            && (!self.is_column_constraint_start() || self.at(TokenKind::Generated))
            && !self.at(TokenKind::Eof)
            && !self.at(TokenKind::Semi)
        {
            if self.at(TokenKind::Lp) {
                // typetoken ::= typename LP signed RP | typename LP signed COMMA signed RP
                if type_start.is_none() {
                    break;
                }
                self.advance();
                self.parse_typetoken_args()?;
                break;
            } else if Self::can_be_ident(self.peek().kind) || self.at(TokenKind::StringLiteral) {
                let tok = self.advance();
                if type_start.is_none() {
                    type_start = Some(tok.offset);
                }
            } else {
                break;
            }
        }

        let type_name = type_start.map_or_else(String::new, |start| {
            let mut raw = self.sql[start..self.prev_token_end()].trim();
            // sqlite3AddColumn: "Because keywords GENERATE ALWAYS can be converted into
            // identifiers by the parser, we can sometimes end up with a typename that ends
            // with "generated always". Check for this case and omit the surplus text."
            let ends_with = |s: &str, w: &str| {
                s.len() >= w.len() && s.as_bytes()[s.len() - w.len()..].eq_ignore_ascii_case(w.as_bytes())
            };
            if raw.len() >= 16 && ends_with(raw, "always") {
                raw = raw[..raw.len() - 6].trim_end_matches(|c: char| c.is_ascii_whitespace());
                if raw.len() >= 9 && ends_with(raw, "generated") {
                    raw = raw[..raw.len() - 9].trim_end_matches(|c: char| c.is_ascii_whitespace());
                }
            }
            let bytes = raw.as_bytes();
            let is_quote = |byte| matches!(byte, b'"' | b'\'' | b'[' | b'`');
            // sqlite3AddColumn uses sqlite3DequoteToken before looking up standard types.
            if bytes.len() >= 3
                && is_quote(bytes[0])
                && !bytes[1..bytes.len() - 1].iter().copied().any(is_quote)
                && let Some(name) = raw.get(1..raw.len() - 1)
            {
                return name.to_owned();
            }
            raw.to_owned()
        });
        let mut constraints = Vec::new();
        let mut default_src: Option<String> = None;
        // pParse->u1.cr.constraintName: `ccons ::= CONSTRAINT nm` only sets it (sqlite3AddColumn
        // clears it for each column); a CHECK takes the name in effect.
        let mut constraint_name: Option<String> = None;
        while self.is_column_constraint_start() || self.at(TokenKind::Null) {
            if self.eat(TokenKind::Constraint) {
                constraint_name = Some(self.parse_nm()?);
                continue;
            }
            let cname = constraint_name.clone();
            if self.eat(TokenKind::Primary) {
                self.expect(TokenKind::Key)?;
                let mut desc = false;
                if self.eat(TokenKind::Asc) {
                    desc = false;
                } else if self.eat(TokenKind::Desc) {
                    desc = true;
                }
                let conflict = self.parse_optional_on_conflict()?;
                let autoincrement = self.eat(TokenKind::Autoincrement);
                constraints.push(ColumnConstraint::PrimaryKey {
                    desc,
                    conflict,
                    autoincrement,
                });
            } else if self.at(TokenKind::Deferrable)
                || (self.at(TokenKind::Not) && self.peek_n(1).kind == TokenKind::Deferrable)
            {
                // ccons ::= defer_subclause: sqlite3DeferForeignKey(pParse, D) sets isDeferred
                // of the table's last foreign key (none: nothing happens)
                let not = self.eat(TokenKind::Not);
                self.expect(TokenKind::Deferrable)?;
                let mut d = false;
                if self.eat(TokenKind::Initially) {
                    if self.eat(TokenKind::Deferred) {
                        d = true;
                    } else if !self.eat(TokenKind::Immediate) {
                        let tok = self.peek();
                        return Err(self.syntax_err_at(tok, format!("near \"{}\": syntax error", tok.text)));
                    }
                }
                let d = !not && d;
                if let Some(ColumnConstraint::ForeignKey { deferred, .. }) = constraints
                    .iter_mut()
                    .rev()
                    .find(|c| matches!(c, ColumnConstraint::ForeignKey { .. }))
                {
                    *deferred = d;
                } else {
                    self.pending_column_defer = Some(d);
                }
            } else if self.eat(TokenKind::Not) {
                self.expect(TokenKind::Null)?;
                let conflict = self.parse_optional_on_conflict()?;
                constraints.push(ColumnConstraint::NotNull { conflict });
            } else if self.eat(TokenKind::Null) {
                constraints.push(ColumnConstraint::Null);
            } else if self.eat(TokenKind::Unique) {
                let conflict = self.parse_optional_on_conflict()?;
                constraints.push(ColumnConstraint::Unique { conflict });
            } else if self.eat(TokenKind::Check) {
                self.expect(TokenKind::Lp)?;
                let expr_start = self.peek().offset;
                let e = self.parse_expr()?;
                let expr_end = self.peek().offset;
                let expr_sql = self.sql[expr_start..expr_end].trim().to_owned();
                self.expect(TokenKind::Rp)?;
                constraints.push(ColumnConstraint::Check {
                    name: cname,
                    expr_sql,
                    expr: e,
                });
            } else if self.eat(TokenKind::Generated) {
                self.expect(TokenKind::Always)?;
                self.expect(TokenKind::As)?;
                self.expect(TokenKind::Lp)?;
                let e = self.parse_expr()?;
                self.expect(TokenKind::Rp)?;
                let mut stored = false;
                if self.eat(TokenKind::Virtual) {
                    stored = false;
                } else if self.peek().text.eq_ignore_ascii_case("STORED") {
                    self.advance();
                    stored = true;
                }
                constraints.push(ColumnConstraint::Generated { expr: e, stored });
            } else if self.eat(TokenKind::As) {
                self.expect(TokenKind::Lp)?;
                let e = self.parse_expr()?;
                self.expect(TokenKind::Rp)?;
                let mut stored = false;
                if self.eat(TokenKind::Virtual) {
                    stored = false;
                } else if self.peek().text.eq_ignore_ascii_case("STORED") {
                    self.advance();
                    stored = true;
                }
                constraints.push(ColumnConstraint::Generated { expr: e, stored });
            } else if self.eat(TokenKind::Default) {
                let mut span_start = self.peek().offset;
                let mut span_end = None;
                let expr = if self.eat(TokenKind::Lp) {
                    // The span begins after '(' even when comments precede the first expression token.
                    span_start = self.prev_token_end();
                    let e = self.parse_expr()?;
                    span_end = Some(self.peek().offset);
                    self.expect(TokenKind::Rp)?;
                    e
                } else if self.at(TokenKind::Plus) || self.at(TokenKind::Minus) {
                    let sign_tok = self.advance();
                    // `-9223372036854775808` is an integer, although its magnitude alone is
                    // not (`valueFromExpr` folds the sign into the literal).
                    let lit = self.peek();
                    let min_int = sign_tok.kind == TokenKind::Minus
                        && lit.kind == TokenKind::Integer
                        && lit.text.replace('_', "").trim_start_matches('0') == "9223372036854775808";
                    let base = self.parse_primary_expr()?;
                    if min_int {
                        Expr::Integer(i64::MIN)
                    } else {
                        let op = if sign_tok.kind == TokenKind::Minus {
                            UnaryOp::Negate
                        } else {
                            UnaryOp::Plus
                        };
                        Expr::Unary {
                            op,
                            expr: Box::new(base),
                        }
                    }
                } else {
                    // `ccons ::= DEFAULT scantok id`: a bare or quoted identifier after DEFAULT
                    // is a string literal (`tokenExpr(pParse, TK_STRING, X)` in `parse.y`).
                    match self.parse_primary_expr()? {
                        Expr::Column(ColumnRef {
                            schema: None,
                            table: None,
                            column,
                            ..
                        }) => Expr::String(column),
                        other => other,
                    }
                };
                let span_end = span_end.unwrap_or_else(|| self.prev_token_end());
                default_src = self
                    .sql
                    .get(span_start..span_end.max(span_start))
                    .map(|t| t.trim_matches(|c: char| c.is_ascii_whitespace()).to_owned());
                constraints.push(ColumnConstraint::Default(expr));
            } else if self.eat(TokenKind::Collate) {
                constraints.push(ColumnConstraint::Collate(self.parse_collation_name()?));
            } else if self.eat(TokenKind::References) {
                // (ccons ::= REFERENCES nm eidlist_opt refargs: an id, a string or a join keyword)
                let ref_table = self.parse_nm()?;
                let mut ref_columns = Vec::new();
                if self.eat(TokenKind::Lp) {
                    loop {
                        ref_columns.push(self.parse_eidlist_item()?);
                        if !self.eat(TokenKind::Comma) {
                            break;
                        }
                    }
                    self.expect(TokenKind::Rp)?;
                }
                let (on_delete, on_update, deferred) = self.parse_fk_tail()?;
                constraints.push(ColumnConstraint::ForeignKey {
                    ref_table,
                    ref_columns,
                    on_delete,
                    on_update,
                    deferred,
                });
            } else {
                break;
            }
        }

        Ok(ColumnDef {
            name,
            type_name,
            constraints,
            default_src,
        })
    }

    fn is_column_constraint_start(&self) -> bool {
        matches!(
            self.peek().kind,
            TokenKind::Constraint
                | TokenKind::Primary
                | TokenKind::Not
                | TokenKind::Unique
                | TokenKind::Check
                | TokenKind::Default
                | TokenKind::Collate
                | TokenKind::References
                | TokenKind::Generated
                | TokenKind::As
                | TokenKind::Deferrable
        )
    }

    fn at_table_constraint_start(&self) -> bool {
        matches!(
            self.peek().kind,
            TokenKind::Constraint
                | TokenKind::Primary
                | TokenKind::Unique
                | TokenKind::Check
                | TokenKind::Foreign
        )
    }

    /// parse.y `conslist ::= conslist tconscomma tcons | tcons`: the comma between table
    /// constraints is optional (`tconscomma ::= .`) and clears the constraint name
    /// (`tconscomma ::= COMMA`); `tcons ::= CONSTRAINT nm` only sets it. Stops before a
    /// comma that is not followed by another table constraint.
    fn parse_table_conslist(&mut self, constraints: &mut Vec<TableConstraint>) -> Result<()> {
        let mut constraint_name: Option<String> = None;
        loop {
            if self.eat(TokenKind::Constraint) {
                constraint_name = Some(self.parse_nm()?);
            } else {
                constraints.push(self.parse_table_constraint(constraint_name.clone())?);
            }
            if self.at_table_constraint_start() {
                continue;
            }
            if self.at(TokenKind::Comma)
                && matches!(
                    self.peek_n(1).kind,
                    TokenKind::Constraint
                        | TokenKind::Primary
                        | TokenKind::Unique
                        | TokenKind::Check
                        | TokenKind::Foreign
                )
            {
                self.advance();
                constraint_name = None;
                continue;
            }
            return Ok(());
        }
    }

    fn parse_table_constraint(&mut self, cname: Option<String>) -> Result<TableConstraint> {
        if self.eat(TokenKind::Primary) {
            self.expect(TokenKind::Key)?;
            self.expect(TokenKind::Lp)?;
            let mut columns = Vec::new();
            loop {
                columns.push(self.parse_indexed_column()?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            let autoincrement = self.eat(TokenKind::Autoincrement);
            self.expect(TokenKind::Rp)?;
            let conflict = self.parse_optional_on_conflict()?;
            Ok(TableConstraint::PrimaryKey { columns, conflict, autoincrement })
        } else if self.eat(TokenKind::Unique) {
            self.expect(TokenKind::Lp)?;
            let mut columns = Vec::new();
            loop {
                columns.push(self.parse_indexed_column()?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::Rp)?;
            let conflict = self.parse_optional_on_conflict()?;
            Ok(TableConstraint::Unique { columns, conflict })
        } else if self.eat(TokenKind::Check) {
            self.expect(TokenKind::Lp)?;
            let expr_start = self.peek().offset;
            let expr = self.parse_expr()?;
            let expr_end = self.peek().offset;
            let expr_sql = self.sql[expr_start..expr_end].trim().to_owned();
            self.expect(TokenKind::Rp)?;
            // SQLite legacy quirk (`conflict-16.2`): ON CONFLICT is allowed on table CHECK constraints (ignored)
            let _ = self.parse_optional_on_conflict()?;
            Ok(TableConstraint::Check {
                name: cname,
                expr_sql,
                expr,
            })
        } else if self.eat(TokenKind::Foreign) {
            self.expect(TokenKind::Key)?;
            self.expect(TokenKind::Lp)?;
            let mut columns = Vec::new();
            loop {
                columns.push(self.parse_eidlist_item()?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::Rp)?;
            self.expect(TokenKind::References)?;
            // (tcons ::= FOREIGN KEY LP eidlist RP REFERENCES nm ...)
            let ref_table = self.parse_nm()?;
            let mut ref_columns = Vec::new();
            if self.eat(TokenKind::Lp) {
                loop {
                    ref_columns.push(self.parse_eidlist_item()?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(TokenKind::Rp)?;
            }
            let (on_delete, on_update, deferred) = self.parse_fk_tail()?;
            Ok(TableConstraint::ForeignKey {
                columns,
                ref_table,
                ref_columns,
                on_delete,
                on_update,
                deferred,
            })
        } else {
            let tok = self.peek();
            Err(self.syntax_err_at(tok, "expected table constraint"))
        }
    }

    fn parse_fk_tail(&mut self) -> Result<(FkAction, FkAction, bool)> {
        let mut on_delete = FkAction::NoAction;
        let mut on_update = FkAction::NoAction;
        let mut deferred = false;

        loop {
            if self.at(TokenKind::On)
                && matches!(self.peek_n(1).kind, TokenKind::Delete | TokenKind::Update)
            {
                self.advance();
                let is_delete = if self.eat(TokenKind::Delete) {
                    true
                } else {
                    self.expect(TokenKind::Update)?;
                    false
                };
                let act = self.parse_fk_action()?;
                if is_delete {
                    on_delete = act;
                } else {
                    on_update = act;
                }
            } else if self.eat(TokenKind::Match) {
                let tok = self.peek();
                if tok.kind == TokenKind::Eof {
                    return Err(self.syntax_err_at(tok, "expected MATCH type"));
                }
                self.advance();
            } else if self.at(TokenKind::Not) && self.peek_n(1).kind == TokenKind::Deferrable {
                self.advance();
                self.advance();
                if self.eat(TokenKind::Initially)
                    && !self.eat(TokenKind::Deferred)
                    && !self.eat(TokenKind::Immediate)
                {
                    let tok = self.peek();
                    return Err(self.syntax_err_at(tok, "expected DEFERRED or IMMEDIATE"));
                }
                deferred = false;
            } else if self.eat(TokenKind::Deferrable) {
                if self.eat(TokenKind::Initially) {
                    if self.eat(TokenKind::Deferred) {
                        deferred = true;
                    } else if self.eat(TokenKind::Immediate) {
                        deferred = false;
                    } else {
                        let tok = self.peek();
                        return Err(self.syntax_err_at(tok, "expected DEFERRED or IMMEDIATE"));
                    }
                } else {
                    deferred = false;
                }
            } else {
                break;
            }
        }

        Ok((on_delete, on_update, deferred))
    }

    fn parse_fk_action(&mut self) -> Result<FkAction> {
        if self.eat(TokenKind::Set) {
            if self.eat(TokenKind::Null) {
                Ok(FkAction::SetNull)
            } else if self.eat(TokenKind::Default) {
                Ok(FkAction::SetDefault)
            } else {
                let tok = self.peek();
                Err(self.syntax_err_at(tok, "expected NULL or DEFAULT after SET"))
            }
        } else if self.eat(TokenKind::Cascade) {
            Ok(FkAction::Cascade)
        } else if self.eat(TokenKind::Restrict) {
            Ok(FkAction::Restrict)
        } else if self.eat(TokenKind::No) {
            self.expect(TokenKind::Action)?;
            Ok(FkAction::NoAction)
        } else {
            let tok = self.peek();
            Err(self.syntax_err_at(tok, "expected foreign key action"))
        }
    }

    fn parse_optional_on_conflict(&mut self) -> Result<ConflictAction> {
        if self.eat(TokenKind::On) {
            self.expect(TokenKind::Conflict)?;
            self.parse_conflict_action()
        } else {
            Ok(ConflictAction::Abort)
        }
    }

    fn parse_conflict_action(&mut self) -> Result<ConflictAction> {
        let tok = self.peek();
        let action = match tok.kind {
            TokenKind::Rollback => ConflictAction::Rollback,
            TokenKind::Abort => ConflictAction::Abort,
            TokenKind::Fail => ConflictAction::Fail,
            TokenKind::Ignore => ConflictAction::Ignore,
            TokenKind::Replace => ConflictAction::Replace,
            _ => return Err(self.syntax_err_at(tok, "expected conflict resolution action")),
        };
        self.advance();
        Ok(action)
    }

    fn parse_indexed_column(&mut self) -> Result<IndexedColumn> {
        let mut raw_expr = self.parse_expr()?;
        let mut collation = None;
        while let Expr::Collate { expr, collation: c } = raw_expr {
            collation = Some(c);
            raw_expr = *expr;
        }
        if self.eat(TokenKind::Collate) {
            collation = Some(self.parse_collation_name()?);
        }
        let (name, name_double_quoted, expr) = match raw_expr {
            Expr::Column(ColumnRef {
                schema: None,
                table: None,
                column,
                double_quoted,
            }) => (column, double_quoted, None),
            Expr::String(s) => (s, false, None),
            other => (String::new(), false, Some(other)),
        };
        let mut desc = false;
        if self.eat(TokenKind::Asc) {
            desc = false;
        } else if self.eat(TokenKind::Desc) {
            desc = true;
        }
        let nulls_last = if self.eat(TokenKind::Nulls) {
            if self.eat(TokenKind::First) {
                Some(false)
            } else {
                self.expect(TokenKind::Last)?;
                Some(true)
            }
        } else {
            None
        };
        Ok(IndexedColumn {
            name,
            name_double_quoted,
            expr,
            collation,
            desc,
            nulls_last,
        })
    }

    fn parse_drop(&mut self) -> Result<Stmt> {
        self.expect(TokenKind::Drop)?;
        if self.eat(TokenKind::Table) {
            let if_exists = if self.eat(TokenKind::If) {
                self.expect(TokenKind::Exists)?;
                true
            } else {
                false
            };
            let name = self.parse_qualified_name()?;
            Ok(Stmt::DropTable { if_exists, name })
        } else if self.eat(TokenKind::Index) {
            let if_exists = if self.eat(TokenKind::If) {
                self.expect(TokenKind::Exists)?;
                true
            } else {
                false
            };
            let name = self.parse_qualified_name()?;
            Ok(Stmt::DropIndex { if_exists, name })
        } else if self.eat(TokenKind::View) {
            let if_exists = if self.eat(TokenKind::If) {
                self.expect(TokenKind::Exists)?;
                true
            } else {
                false
            };
            let name = self.parse_qualified_name()?;
            Ok(Stmt::DropView { if_exists, name })
        } else if self.eat(TokenKind::Trigger) {
            let if_exists = if self.eat(TokenKind::If) {
                self.expect(TokenKind::Exists)?;
                true
            } else {
                false
            };
            let name = self.parse_qualified_name()?;
            Ok(Stmt::DropTrigger { if_exists, name })
        } else {
            let tok = self.peek();
            Err(self.syntax_err_at(tok, "expected TABLE, INDEX, VIEW, or TRIGGER after DROP"))
        }
    }

    fn parse_alter(&mut self) -> Result<Stmt> {
        self.expect(TokenKind::Alter)?;
        self.expect(TokenKind::Table)?;
        let table = self.parse_qualified_name()?;
        if self.eat(TokenKind::Rename) {
            if self.eat(TokenKind::To) {
                let new_name = self.parse_nm()?;
                Ok(Stmt::AlterTable {
                    table,
                    action: AlterTableAction::RenameTo(new_name),
                })
            } else {
                let _ = self.eat(TokenKind::ColumnKw);
                let old_name = self.parse_nm()?;
                self.expect(TokenKind::To)?;
                let new_name_quoted = matches!(self.peek().text.as_bytes().first(), Some(b'"' | b'\'' | b'`' | b'['));
                let new_name = self.parse_nm()?;
                Ok(Stmt::AlterTable {
                    table,
                    action: AlterTableAction::RenameColumn { old_name, new_name, new_name_quoted },
                })
            }
        } else if self.at(TokenKind::Add)
            && matches!(self.peek_n(1).kind, TokenKind::Constraint | TokenKind::Check)
        {
            self.advance();
            let first = self.peek().offset;
            let name = if self.eat(TokenKind::Constraint) {
                Some(self.parse_nm()?)
            } else {
                None
            };
            self.expect(TokenKind::Check)?;
            let lp = self.peek();
            self.expect(TokenKind::Lp)?;
            let expr_start = lp.offset + lp.text.len();
            let expr = self.parse_expr()?;
            let rp = self.peek();
            self.expect(TokenKind::Rp)?;
            let expr_sql = self.sql[expr_start..rp.offset].to_owned();
            let _ = self.parse_optional_on_conflict()?;
            let end = self.alter_last_token_offset(first);
            Ok(Stmt::AlterTable {
                table,
                action: AlterTableAction::AddCheck {
                    name,
                    expr,
                    expr_sql,
                    constraint_sql: self.sql[first..end].to_owned(),
                },
            })
        } else if self.at(TokenKind::Alter) {
            self.advance();
            let _ = self.eat(TokenKind::ColumnKw);
            let column = self.parse_nm()?;
            if self.eat(TokenKind::Drop) {
                self.expect(TokenKind::Not)?;
                self.expect(TokenKind::Null)?;
                Ok(Stmt::AlterTable {
                    table,
                    action: AlterTableAction::DropNotNull(column),
                })
            } else {
                self.expect(TokenKind::Set)?;
                let first = self.peek().offset;
                self.expect(TokenKind::Not)?;
                self.expect(TokenKind::Null)?;
                let _ = self.parse_optional_on_conflict()?;
                let end = self.alter_last_token_offset(first);
                Ok(Stmt::AlterTable {
                    table,
                    action: AlterTableAction::SetNotNull {
                        column,
                        constraint_sql: self.sql[first..end].to_owned(),
                    },
                })
            }
        } else if self.eat(TokenKind::Add) {
            let _ = self.eat(TokenKind::ColumnKw);
            let def_start = self.peek().offset;
            let col = self.parse_column_def()?;
            // `parse.y`: the column definition token runs from the column name to the end of
            // the last token the parser has seen when the statement is reduced — the
            // terminating `;`, or the end of the input when there is none.
            let next = self.peek();
            let def_end = match next.kind {
                TokenKind::Semi => next.offset + next.text.len(),
                TokenKind::Eof => self.sql.len(),
                _ => next.offset,
            }
            .clamp(def_start, self.sql.len());
            // `sqlite3AlterFinishAddColumn`: drop trailing `;` and whitespace (never the first
            // byte).
            let raw = &self.sql.as_bytes()[def_start..def_end];
            let mut keep = raw.len();
            while keep > 1
                && matches!(
                    raw[keep - 1],
                    b';' | b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r'
                )
            {
                keep -= 1;
            }
            let column_sql = String::from_utf8_lossy(&raw[..keep]).into_owned();
            Ok(Stmt::AlterTable {
                table,
                action: AlterTableAction::AddColumn {
                    column: col,
                    column_sql,
                },
            })
        } else if self.at(TokenKind::Drop) && self.peek_n(1).kind == TokenKind::Constraint {
            self.advance();
            self.advance();
            let name = self.parse_nm()?;
            Ok(Stmt::AlterTable {
                table,
                action: AlterTableAction::DropConstraint(name),
            })
        } else if self.eat(TokenKind::Drop) {
            let _ = self.eat(TokenKind::ColumnKw);
            let col_name = self.parse_nm()?;
            Ok(Stmt::AlterTable {
                table,
                action: AlterTableAction::DropColumn(col_name),
            })
        } else {
            let tok = self.peek();
            Err(self.syntax_err_at(tok, "expected RENAME, ADD, or DROP in ALTER TABLE"))
        }
    }

    /// parse.y `trans_opt ::= | TRANSACTION | TRANSACTION nm` (the name is ignored).
    fn parse_trans_opt(&mut self) -> Result<()> {
        if self.eat(TokenKind::Transaction) {
            let k = self.peek().kind;
            if Self::can_be_ident(k) || Self::is_join_kw(k) || k == TokenKind::StringLiteral {
                let _ = self.parse_nm()?;
            }
        }
        Ok(())
    }

    /// `pParse->sLastToken` when an ALTER TABLE statement is reduced: the start of the token
    /// that follows it (the terminating `;`, or the end of the input).
    fn alter_last_token_offset(&self, from: usize) -> usize {
        let next = self.peek();
        match next.kind {
            TokenKind::Eof => self.sql.len(),
            _ => next.offset,
        }
        .clamp(from, self.sql.len())
    }

    fn parse_insert(&mut self, ctes: Vec<CommonTableExpr>) -> Result<Stmt> {
        let or_conflict = if self.eat(TokenKind::Replace) {
            Some(ConflictAction::Replace)
        } else {
            self.expect(TokenKind::Insert)?;
            if self.eat(TokenKind::Or) {
                Some(self.parse_conflict_action()?)
            } else {
                None
            }
        };
        self.expect(TokenKind::Into)?;
        let table = self.parse_qualified_name()?;
        let alias = if self.eat(TokenKind::As) {
            Some(self.parse_nm()?)
        } else {
            None
        };

        let columns = if self.at(TokenKind::Lp) && self.peek_n(1).kind != TokenKind::Select {
            self.expect(TokenKind::Lp)?;
            let mut cols = Vec::new();
            loop {
                cols.push(self.parse_nm()?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::Rp)?;
            Some(cols)
        } else {
            None
        };

        let source = if self.eat(TokenKind::Default) {
            self.expect(TokenKind::Values)?;
            InsertSource::DefaultValues
        } else if self.at(TokenKind::Values) && self.peek_n(1).kind == TokenKind::Lp {
            self.advance();
            let rows = self.parse_values_rows()?;
            // If followed by UNION/ORDER BY/LIMIT, treat as Select
            if matches!(
                self.peek().kind,
                TokenKind::Union
                    | TokenKind::Intersect
                    | TokenKind::Except
                    | TokenKind::Order
                    | TokenKind::Limit
            ) {
                let mut order_by = Vec::new();
                let mut limit = None;
                let mut compounds = Vec::new();
                while let Some(op) = self.eat_compound_op() {
                    if !order_by.is_empty() {
                        return Err(SqliteError::new(
                            ErrorCode::Error,
                            format!(
                                "ORDER BY clause should come after {} not before",
                                op.as_sql_str()
                            ),
                        ));
                    }
                    if limit.is_some() {
                        return Err(SqliteError::new(
                            ErrorCode::Error,
                            format!(
                                "LIMIT clause should come after {} not before",
                                op.as_sql_str()
                            ),
                        ));
                    }
                    let rhs = self.parse_select_core()?;
                    let values_arm = matches!(rhs, SelectCore::Values(_));
                    compounds.push((op, rhs));
                    if !values_arm {
                        order_by = self.parse_optional_order_by()?;
                        limit = self.parse_optional_limit()?;
                    }
                }
                InsertSource::Select(Box::new(SelectStmt {
                    ctes: Vec::new(),
                    body: SelectBody {
                        head: SelectCore::Values(rows),
                        compounds,
                    },
                    order_by,
                    limit,
                }))
            } else {
                InsertSource::Values(rows)
            }
        } else {
            InsertSource::Select(Box::new(self.parse_select_stmt()?))
        };

        let upsert_clauses = if matches!(source, InsertSource::DefaultValues) {
            Vec::new()
        } else {
            self.parse_upsert_clauses()?
        };
        let returning = self.parse_optional_returning()?;
        Ok(Stmt::Insert(InsertStmt {
            ctes,
            or_conflict,
            table,
            alias,
            columns,
            source,
            upsert_clauses,
            returning,
        }))
    }

    fn parse_upsert_target_column(&mut self) -> Result<IndexedColumn> {
        let mut raw_expr = self.parse_expr()?;
        let mut collation = None;
        while let Expr::Collate { expr, collation: c } = raw_expr {
            collation = Some(c);
            raw_expr = *expr;
        }
        if self.eat(TokenKind::Collate) {
            collation = Some(self.parse_collation_name()?);
        }
        let (name, expr) = match raw_expr {
            Expr::Column(ColumnRef {
                schema: None,
                table: None,
                column,
                ..
            }) => (column, None),
            other => (String::new(), Some(other)),
        };
        let mut desc = false;
        if self.eat(TokenKind::Asc) {
            desc = false;
        } else if self.eat(TokenKind::Desc) {
            desc = true;
        }
        let nulls_last = if self.eat(TokenKind::Nulls) {
            if self.eat(TokenKind::First) {
                Some(false)
            } else {
                self.expect(TokenKind::Last)?;
                Some(true)
            }
        } else {
            None
        };
        Ok(IndexedColumn {
            name,
            name_double_quoted: false,
            expr,
            collation,
            desc,
            nulls_last,
        })
    }

    fn parse_upsert_clauses(&mut self) -> Result<Vec<UpsertClause>> {
        let mut clauses = Vec::new();
        while self.eat(TokenKind::On) {
            self.expect(TokenKind::Conflict)?;
            let target = if self.eat(TokenKind::Lp) {
                let mut cols = Vec::new();
                loop {
                    cols.push(self.parse_upsert_target_column()?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(TokenKind::Rp)?;
                let where_clause = if self.eat(TokenKind::Where) {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                Some(UpsertTarget {
                    columns: cols,
                    where_clause,
                })
            } else {
                None
            };

            self.expect(TokenKind::Do)?;
            let action = if self.eat(TokenKind::Nothing) {
                UpsertAction::DoNothing
            } else if self.eat(TokenKind::Update) {
                self.expect(TokenKind::Set)?;
                let assignments = self.parse_set_assignments()?;
                let where_clause = if self.eat(TokenKind::Where) {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                UpsertAction::DoUpdate {
                    assignments,
                    where_clause,
                }
            } else {
                let tok = self.peek();
                return Err(self.syntax_err_at(tok, format!("near \"{}\": syntax error", tok.text)));
            };

            let is_targetless = target.is_none();
            clauses.push(UpsertClause { target, action });
            if is_targetless {
                break;
            }
        }
        Ok(clauses)
    }

    fn parse_set_assignments(&mut self) -> Result<Vec<SetAssignment>> {
        let mut assignments = Vec::new();
        loop {
            if self.eat(TokenKind::Lp) {
                let mut columns = Vec::new();
                loop {
                    columns.push(self.parse_nm()?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(TokenKind::Rp)?;
                self.expect(TokenKind::Eq)?;
                let expr = self.parse_expr()?;
                assignments.push(SetAssignment {
                    columns,
                    row_value: true,
                    expr,
                });
            } else {
                let col = self.parse_nm()?;
                self.expect(TokenKind::Eq)?;
                let expr = self.parse_expr()?;
                assignments.push(SetAssignment {
                    columns: vec![col],
                    row_value: false,
                    expr,
                });
            }
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        Ok(assignments)
    }

    fn check_trigger_indexed_by(&mut self) -> Result<()> {
        if self.eat(TokenKind::Indexed) {
            self.expect(TokenKind::By)?;
            let _ = self.parse_nm()?;
            return Err(SqliteError::new(
                ErrorCode::Error,
                "the INDEXED BY clause is not allowed on UPDATE or DELETE statements within triggers",
            ));
        }
        if self.at(TokenKind::Not) && self.peek_n(1).kind == TokenKind::Indexed {
            self.advance();
            self.advance();
            return Err(SqliteError::new(
                ErrorCode::Error,
                "the NOT INDEXED clause is not allowed on UPDATE or DELETE statements within triggers",
            ));
        }
        Ok(())
    }

    fn parse_trigger_step(&mut self) -> Result<TriggerStep> {
        let tok = self.peek();
        match tok.kind {
            TokenKind::Select | TokenKind::Values | TokenKind::With => {
                Ok(TriggerStep::Select(self.parse_select_stmt()?))
            }
            TokenKind::Insert | TokenKind::Replace => {
                let or_conflict = if self.eat(TokenKind::Replace) {
                    Some(ConflictAction::Replace)
                } else {
                    self.expect(TokenKind::Insert)?;
                    if self.eat(TokenKind::Or) {
                        Some(self.parse_conflict_action()?)
                    } else {
                        None
                    }
                };
                self.expect(TokenKind::Into)?;
                let table = self.parse_qualified_name()?;
                let alias = if self.eat(TokenKind::As) {
                    Some(self.parse_nm()?)
                } else {
                    None
                };
                let columns = if self.at(TokenKind::Lp) && self.peek_n(1).kind != TokenKind::Select
                {
                    self.expect(TokenKind::Lp)?;
                    let mut cols = Vec::new();
                    loop {
                        cols.push(self.parse_nm()?);
                        if !self.eat(TokenKind::Comma) {
                            break;
                        }
                    }
                    self.expect(TokenKind::Rp)?;
                    Some(cols)
                } else {
                    None
                };
                let source = if self.at(TokenKind::Values) && self.peek_n(1).kind == TokenKind::Lp {
                    self.advance();
                    let rows = self.parse_values_rows()?;
                    if matches!(
                        self.peek().kind,
                        TokenKind::Union
                            | TokenKind::Intersect
                            | TokenKind::Except
                            | TokenKind::Order
                            | TokenKind::Limit
                    ) {
                        let mut order_by = Vec::new();
                        let mut limit = None;
                        let mut compounds = Vec::new();
                        while let Some(op) = self.eat_compound_op() {
                            if !order_by.is_empty() {
                                return Err(SqliteError::new(
                                    ErrorCode::Error,
                                    format!(
                                        "ORDER BY clause should come after {} not before",
                                        op.as_sql_str()
                                    ),
                                ));
                            }
                            if limit.is_some() {
                                return Err(SqliteError::new(
                                    ErrorCode::Error,
                                    format!(
                                        "LIMIT clause should come after {} not before",
                                        op.as_sql_str()
                                    ),
                                ));
                            }
                            let rhs = self.parse_select_core()?;
                            let values_arm = matches!(rhs, SelectCore::Values(_));
                            compounds.push((op, rhs));
                            if !values_arm {
                                order_by = self.parse_optional_order_by()?;
                                limit = self.parse_optional_limit()?;
                            }
                        }
                        InsertSource::Select(Box::new(SelectStmt {
                            ctes: Vec::new(),
                            body: SelectBody {
                                head: SelectCore::Values(rows),
                                compounds,
                            },
                            order_by,
                            limit,
                        }))
                    } else {
                        InsertSource::Values(rows)
                    }
                } else if matches!(self.peek().kind, TokenKind::Select | TokenKind::With) {
                    InsertSource::Select(Box::new(self.parse_select_stmt()?))
                } else {
                    let bad = self.peek();
                    return Err(
                        self.syntax_err_at(bad, format!("near \"{}\": syntax error", bad.text))
                    );
                };
                let upsert_clauses = self.parse_upsert_clauses()?;
                let returning = self.parse_optional_returning()?;
                if !returning.is_empty() && !self.defer_trigger_returning {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        "cannot use RETURNING in a trigger",
                    ));
                }
                Ok(TriggerStep::Insert(InsertStmt {
                    ctes: Vec::new(),
                    or_conflict,
                    table,
                    alias,
                    columns,
                    source,
                    upsert_clauses,
                    returning,
                }))
            }
            TokenKind::Update => {
                self.expect(TokenKind::Update)?;
                let or_conflict = if self.eat(TokenKind::Or) {
                    Some(self.parse_conflict_action()?)
                } else {
                    None
                };
                let table = self.parse_qualified_name()?;
                let alias = if self.eat(TokenKind::As) {
                    Some(self.parse_nm()?)
                } else {
                    None
                };
                self.check_trigger_indexed_by()?;
                self.expect(TokenKind::Set)?;
                let assignments = self.parse_set_assignments()?;
                let from = if self.eat(TokenKind::From) {
                    Some(self.parse_from_clause()?)
                } else {
                    None
                };
                let selection = if self.eat(TokenKind::Where) {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                Ok(TriggerStep::Update(UpdateStmt {
                    ctes: Vec::new(),
                    or_conflict,
                    table,
                    alias,
                    indexed_by: None,
                    assignments,
                    from,
                    selection,
                    returning: Vec::new(),
                }))
            }
            TokenKind::Delete => {
                self.expect(TokenKind::Delete)?;
                self.expect(TokenKind::From)?;
                let table = self.parse_qualified_name()?;
                let alias = if self.eat(TokenKind::As) {
                    Some(self.parse_nm()?)
                } else {
                    None
                };
                self.check_trigger_indexed_by()?;
                let selection = if self.eat(TokenKind::Where) {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                Ok(TriggerStep::Delete(DeleteStmt {
                    ctes: Vec::new(),
                    table,
                    alias,
                    indexed_by: None,
                    selection,
                    returning: Vec::new(),
                }))
            }
            _ => Err(self.syntax_err_at(tok, format!("near \"{}\": syntax error", tok.text))),
        }
    }

    fn parse_values_rows(&mut self) -> Result<Vec<Vec<Expr>>> {
        let mut rows = Vec::new();
        loop {
            self.expect(TokenKind::Lp)?;
            let mut row = Vec::new();
            loop {
                row.push(self.parse_expr()?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::Rp)?;
            rows.push(row);
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        Ok(rows)
    }

    fn parse_update(&mut self, ctes: Vec<CommonTableExpr>) -> Result<UpdateStmt> {
        self.expect(TokenKind::Update)?;
        let or_conflict = if self.eat(TokenKind::Or) {
            Some(self.parse_conflict_action()?)
        } else {
            None
        };
        let table = self.parse_qualified_name()?;
        let alias = self.parse_optional_table_alias(&[TokenKind::Set])?;
        let indexed_by = self.parse_optional_index_hint()?;
        self.expect(TokenKind::Set)?;

        let assignments = self.parse_set_assignments()?;
        let from = if self.eat(TokenKind::From) {
            Some(self.parse_from_clause()?)
        } else {
            None
        };
        let selection = if self.eat(TokenKind::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = self.parse_optional_returning()?;
        #[cfg(feature = "update-delete-limit")]
        {
            let _ = self.parse_optional_order_by()?;
            let _ = self.parse_optional_limit()?;
        }

        Ok(UpdateStmt {
            ctes,
            or_conflict,
            table,
            alias,
            indexed_by,
            assignments,
            from,
            selection,
            returning,
        })
    }

    fn parse_delete(&mut self, ctes: Vec<CommonTableExpr>) -> Result<DeleteStmt> {
        self.expect(TokenKind::Delete)?;
        self.expect(TokenKind::From)?;
        let table = self.parse_qualified_name()?;
        #[cfg(feature = "update-delete-limit")]
        let alias = self.parse_optional_table_alias(&[
            TokenKind::Where,
            TokenKind::Returning,
            TokenKind::Order,
            TokenKind::Limit,
        ])?;
        #[cfg(not(feature = "update-delete-limit"))]
        let alias = self.parse_optional_table_alias(&[TokenKind::Where, TokenKind::Returning])?;
        let indexed_by = self.parse_optional_index_hint()?;
        let selection = if self.eat(TokenKind::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = self.parse_optional_returning()?;
        #[cfg(feature = "update-delete-limit")]
        {
            let _ = self.parse_optional_order_by()?;
            let _ = self.parse_optional_limit()?;
        }
        Ok(DeleteStmt {
            ctes,
            table,
            alias,
            indexed_by,
            selection,
            returning,
        })
    }

    fn parse_optional_returning(&mut self) -> Result<Vec<ResultColumn>> {
        if !self.eat(TokenKind::Returning) {
            return Ok(Vec::new());
        }
        self.parse_projection()
    }

    fn parse_pragma(&mut self) -> Result<Stmt> {
        self.expect(TokenKind::Pragma)?;
        let qn = self.parse_qualified_name()?;
        let value = if self.eat(TokenKind::Eq) {
            Some(self.parse_pragma_value(&qn.name)?)
        } else if self.eat(TokenKind::Lp) {
            let v = self.parse_pragma_value(&qn.name)?;
            self.expect(TokenKind::Rp)?;
            Some(v)
        } else {
            None
        };
        Ok(Stmt::Pragma {
            schema: qn.schema,
            name: qn.name,
            value,
        })
    }

    fn parse_pragma_value(&mut self, name: &str) -> Result<PragmaValue> {
        let header_cookie = name.eq_ignore_ascii_case("user_version")
            || name.eq_ignore_ascii_case("application_id");
        let check_pragma = name.eq_ignore_ascii_case("integrity_check")
            || name.eq_ignore_ascii_case("quick_check");
        let keep_token_text = header_cookie || name.eq_ignore_ascii_case("max_page_count");
        let sign = if self.eat(TokenKind::Minus) {
            Some(-1i64)
        } else if self.eat(TokenKind::Plus) {
            Some(1i64)
        } else {
            None
        };
        let neg = sign.unwrap_or(1);
        let tok = self.peek();
        // parse.y:1732–1741 permits signs only on number tokens. A syntax
        // error must be reported before the PRAGMA can open TEMP or set flags.
        if sign.is_some() && !matches!(tok.kind, TokenKind::Integer | TokenKind::Float) {
            return Err(self.syntax_err_at(tok, "invalid PRAGMA value"));
        }
        if tok.kind == TokenKind::Nothing {
            return Err(self.syntax_err_at(tok, "invalid PRAGMA value"));
        }
        // SQLite's PRAGMA grammar accepts numeric tokens, but excludes QNUMBER.
        if (header_cookie || check_pragma)
            && matches!(tok.kind, TokenKind::Integer | TokenKind::Float)
            && tok.text.as_bytes().contains(&b'_')
        {
            return Err(self.syntax_err_at(tok, "invalid PRAGMA value"));
        }
        match tok.kind {
            TokenKind::Integer | TokenKind::Float if check_pragma => {
                self.advance();
                // pragma.c reads the original number token with sqlite3GetInt32.
                // A decimal or exponent after its initial digits does not affect
                // the limit. parse.y carries a preceding minus separately.
                let digits = if tok.kind == TokenKind::Float {
                    tok.text.split(|ch: char| !ch.is_ascii_digit()).next().unwrap_or_default()
                } else {
                    tok.text
                };
                match parse_int_literal(digits) {
                    Ok(Some(value)) if (0..=i64::from(i32::MAX)).contains(&value) =>
                        Ok(PragmaValue::Integer(value)),
                    _ => Ok(PragmaValue::String(if neg < 0 {
                        format!("-{}", tok.text)
                    } else {
                        tok.text.to_owned()
                    })),
                }
            }
            TokenKind::Integer if !keep_token_text => {
                self.advance();
                // parse.y nmnum is a token here, not an integer expression.
                // PRAGMA accepts a hex token even when its value exceeds i64.
                match parse_int_literal(tok.text) {
                    Ok(value) if value.unwrap_or(0).checked_mul(neg).is_some() =>
                        Ok(PragmaValue::Integer(value.unwrap_or(0) * neg)),
                    _ => Ok(PragmaValue::String(if neg < 0 {
                        format!("-{}", tok.text)
                    } else {
                        tok.text.to_owned()
                    })),
                }
            }
            TokenKind::Integer | TokenKind::Float => {
                self.advance();
                let s = if neg < 0 {
                    format!("-{}", tok.text)
                } else {
                    tok.text.to_owned()
                };
                Ok(PragmaValue::String(s))
            }
            TokenKind::StringLiteral => {
                self.advance();
                Ok(PragmaValue::String(dequote(tok.text)))
            }
            TokenKind::True if !keep_token_text && !check_pragma => {
                self.advance();
                Ok(PragmaValue::Integer(1))
            }
            TokenKind::False if !keep_token_text && !check_pragma => {
                self.advance();
                Ok(PragmaValue::Integer(0))
            }
            TokenKind::QuotedId if check_pragma => {
                // pragma.c cannot read a number from a quoted token. It passes
                // the dequoted spelling to sqlite3LocateTable.
                self.advance();
                Ok(PragmaValue::String(dequote(tok.text)))
            }
            TokenKind::QuotedId | TokenKind::Id | TokenKind::True | TokenKind::False => {
                self.advance();
                Ok(PragmaValue::Ident(dequote(tok.text)))
            }
            _ if Self::can_be_ident(tok.kind)
                || Self::is_join_kw(tok.kind)
                || matches!(tok.kind, TokenKind::On | TokenKind::Delete | TokenKind::Default
                    | TokenKind::CurrentDate | TokenKind::CurrentTime | TokenKind::CurrentTimestamp | TokenKind::With) =>
            {
                self.advance();
                Ok(PragmaValue::Ident(dequote(tok.text)))
            }
            _ => Err(self.syntax_err_at(tok, "invalid PRAGMA value")),
        }
    }

    // ========================================================================
    // SELECT & Clauses
    // ========================================================================

    fn parse_with_clause(&mut self) -> Result<Vec<CommonTableExpr>> {
        self.expect(TokenKind::With)?;
        let _ = self.eat(TokenKind::Recursive);
        let mut ctes: Vec<CommonTableExpr> = Vec::new();
        loop {
            let name = self.parse_ident()?;
            if ctes.iter().any(|c| c.name.eq_ignore_ascii_case(&name)) {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("duplicate WITH table name: {name}"),
                ));
            }
            let columns = if self.eat(TokenKind::Lp) {
                let mut cols = Vec::new();
                loop {
                    cols.push(self.parse_eidlist_item()?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(TokenKind::Rp)?;
                Some(cols)
            } else {
                None
            };
            self.expect(TokenKind::As)?;
            let materialized = if self.eat(TokenKind::Materialized) {
                Some(true)
            } else if self.eat(TokenKind::Not) {
                self.expect(TokenKind::Materialized)?;
                Some(false)
            } else {
                None
            };
            self.expect(TokenKind::Lp)?;
            let query = self.parse_select_stmt()?;
            self.expect(TokenKind::Rp)?;
            ctes.push(CommonTableExpr {
                name,
                columns,
                materialized,
                query,
            });
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        Ok(ctes)
    }

    fn parse_select_stmt(&mut self) -> Result<SelectStmt> {
        // (a nested SELECT adds far more to C's expression height than one level: C reaches
        // its limit after about 42 nested subqueries)
        self.select_depth += 1;
        note_parse_nesting(self.select_depth * 12);
        let res = (|| {
            let ctes = if self.at(TokenKind::With) {
                self.parse_with_clause()?
            } else {
                Vec::new()
            };
            self.parse_select_after_with(ctes)
        })();
        self.select_depth -= 1;
        res
    }

    fn parse_select_after_with(&mut self, ctes: Vec<CommonTableExpr>) -> Result<SelectStmt> {
        let head = self.parse_select_core()?;
        // (parse.y: ORDER BY and LIMIT belong to `oneselect ::= SELECT ...`, not to `values`)
        let values_arm = matches!(head, SelectCore::Values(_));
        let mut order_by = if values_arm { Vec::new() } else { self.parse_optional_order_by()? };
        let mut limit = if values_arm { None } else { self.parse_optional_limit()? };
        let mut compounds = Vec::new();
        while let Some(op) = self.eat_compound_op() {
            if !order_by.is_empty() {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!(
                        "ORDER BY clause should come after {} not before",
                        op.as_sql_str()
                    ),
                ));
            }
            if limit.is_some() {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!(
                        "LIMIT clause should come after {} not before",
                        op.as_sql_str()
                    ),
                ));
            }
            let rhs = self.parse_select_core()?;
            let values_arm = matches!(rhs, SelectCore::Values(_));
            compounds.push((op, rhs));
            if !values_arm {
                order_by = self.parse_optional_order_by()?;
                limit = self.parse_optional_limit()?;
            }
        }

        Ok(SelectStmt {
            ctes,
            body: SelectBody { head, compounds },
            order_by,
            limit,
        })
    }

    fn eat_compound_op(&mut self) -> Option<CompoundOp> {
        if self.eat(TokenKind::Union) {
            if self.eat(TokenKind::All) {
                Some(CompoundOp::UnionAll)
            } else {
                Some(CompoundOp::Union)
            }
        } else if self.eat(TokenKind::Intersect) {
            Some(CompoundOp::Intersect)
        } else if self.eat(TokenKind::Except) {
            Some(CompoundOp::Except)
        } else {
            None
        }
    }

    fn parse_select_core(&mut self) -> Result<SelectCore> {
        if self.eat(TokenKind::Values) {
            return Ok(SelectCore::Values(self.parse_values_rows()?));
        }

        self.expect(TokenKind::Select)?;
        let mut distinct = false;
        if self.eat(TokenKind::Distinct) {
            distinct = true;
        } else {
            let _ = self.eat(TokenKind::All);
        }

        // SELECT allows nm.* and requires a column name in three-part expressions.
        let projection = self.parse_projection()?;

        let from = if self.eat(TokenKind::From) {
            Some(self.parse_from_clause()?)
        } else {
            None
        };

        let selection = if self.eat(TokenKind::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let mut group_by = Vec::new();
        let mut having = None;
        if self.eat(TokenKind::Group) {
            self.expect(TokenKind::By)?;
            loop {
                group_by.push(self.parse_expr()?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            if self.eat(TokenKind::Having) {
                having = Some(self.parse_expr()?);
            }
        } else if self.eat(TokenKind::Having) {
            having = Some(self.parse_expr()?);
        }

        let windows = if self.eat(TokenKind::Window) {
            self.parse_windowdefn_list()?
        } else {
            Vec::new()
        };

        Ok(SelectCore::Select {
            distinct,
            projection,
            from,
            selection,
            group_by,
            having,
            windows,
        })
    }

    fn parse_windowdefn_list(&mut self) -> Result<Vec<(String, WindowSpec)>> {
        let mut defs = Vec::new();
        loop {
            let name = self.parse_nm()?;
            self.expect(TokenKind::As)?;
            self.expect(TokenKind::Lp)?;
            let spec = self.parse_window_spec()?;
            self.expect(TokenKind::Rp)?;
            defs.push((name, spec));
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        Ok(defs)
    }

    fn parse_window_spec(&mut self) -> Result<WindowSpec> {
        if self.at(TokenKind::Rp) {
            return Ok(WindowSpec::default());
        }
        let base_window = if matches!(
            self.peek().kind,
            TokenKind::Partition
                | TokenKind::Order
                | TokenKind::Range
                | TokenKind::Rows
                | TokenKind::Groups
        ) {
            None
        } else {
            Some(self.parse_nm()?)
        };

        let mut partition_by = Vec::new();
        if self.eat(TokenKind::Partition) {
            self.expect(TokenKind::By)?;
            loop {
                partition_by.push(self.parse_expr()?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
        }

        let order_by = self.parse_optional_order_by()?;
        let frame = self.parse_optional_window_frame()?;

        Ok(WindowSpec {
            base_window,
            partition_by,
            order_by,
            frame,
        })
    }

    fn parse_optional_window_frame(&mut self) -> Result<Option<WindowFrame>> {
        let units = if self.eat(TokenKind::Rows) {
            WindowFrameUnits::Rows
        } else if self.eat(TokenKind::Range) {
            WindowFrameUnits::Range
        } else if self.eat(TokenKind::Groups) {
            WindowFrameUnits::Groups
        } else {
            return Ok(None);
        };

        let (start, end) = if self.eat(TokenKind::Between) {
            let s = self.parse_window_frame_bound(true)?;
            self.expect(TokenKind::And)?;
            let e = self.parse_window_frame_bound(false)?;
            (s, e)
        } else {
            let s = self.parse_window_frame_bound(true)?;
            (s, WindowFrameBound::CurrentRow)
        };

        let exclude = if self.eat(TokenKind::Exclude) {
            if self.eat(TokenKind::No) {
                self.expect(TokenKind::Others)?;
                WindowFrameExclude::NoOthers
            } else if self.eat(TokenKind::Current) {
                self.expect(TokenKind::Row)?;
                WindowFrameExclude::CurrentRow
            } else if self.eat(TokenKind::Group) {
                WindowFrameExclude::Group
            } else if self.eat(TokenKind::Ties) {
                WindowFrameExclude::Ties
            } else {
                let bad = self.peek();
                return Err(self.syntax_err_at(bad, format!("near \"{}\": syntax error", bad.text)));
            }
        } else {
            WindowFrameExclude::NoOthers
        };

        // Match `sqlite3WindowAlloc` (`sqlite/src/window.c:1221-1226`):
        let invalid_order = matches!(
            (&start, &end),
            (WindowFrameBound::CurrentRow, WindowFrameBound::Preceding(_))
                | (
                    WindowFrameBound::Following(_),
                    WindowFrameBound::Preceding(_) | WindowFrameBound::CurrentRow
                )
        );
        if invalid_order {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "unsupported frame specification",
            ));
        }

        Ok(Some(WindowFrame {
            units,
            start,
            end,
            exclude,
        }))
    }

    fn parse_window_frame_bound(&mut self, is_start: bool) -> Result<WindowFrameBound> {
        if self.eat(TokenKind::Unbounded) {
            if is_start {
                self.expect(TokenKind::Preceding)?;
                return Ok(WindowFrameBound::UnboundedPreceding);
            } else {
                self.expect(TokenKind::Following)?;
                return Ok(WindowFrameBound::UnboundedFollowing);
            }
        }
        if self.at(TokenKind::Current) && self.peek_n(1).kind == TokenKind::Row {
            self.advance();
            self.advance();
            return Ok(WindowFrameBound::CurrentRow);
        }
        let expr = self.parse_expr()?;
        if self.eat(TokenKind::Preceding) {
            Ok(WindowFrameBound::Preceding(Box::new(expr)))
        } else if self.eat(TokenKind::Following) {
            Ok(WindowFrameBound::Following(Box::new(expr)))
        } else {
            let bad = self.peek();
            Err(self.syntax_err_at(bad, format!("near \"{}\": syntax error", bad.text)))
        }
    }

    fn parse_projection(&mut self) -> Result<Vec<ResultColumn>> {
        let mut cols = Vec::new();
        loop {
            if self.eat(TokenKind::Star) {
                cols.push(ResultColumn::Star);
            } else if (Self::can_be_ident(self.peek().kind) || Self::is_join_kw(self.peek().kind))
                && self.peek_n(1).kind == TokenKind::Dot
                && self.peek_n(2).kind == TokenKind::Star
            {
                let tbl = self.parse_nm()?;
                self.expect(TokenKind::Dot)?;
                self.expect(TokenKind::Star)?;
                cols.push(ResultColumn::TableStar {
                    schema: None,
                    table: tbl,
                });
            } else {
                let expr_start = self.peek().offset;
                let expr = self.parse_expr()?;
                let expr_end = self.prev_token_end();
                let alias = if self.eat(TokenKind::As) {
                    Some(self.parse_nm()?)
                } else if self.at(TokenKind::Id)
                    || self.at(TokenKind::QuotedId)
                    || self.at(TokenKind::StringLiteral)
                    || Self::is_soft_alias_kw(self.peek().kind)
                {
                    // Implicit alias `SELECT expr alias` when not a clause keyword
                    let tok = self.advance();
                    Some(self.alloc_ident_from_token(tok))
                } else {
                    None
                };
                let span_text = if alias.is_none() && expr_end >= expr_start {
                    Some(self.sql[expr_start..expr_end].to_owned())
                } else {
                    None
                };
                cols.push(ResultColumn::Expr {
                    expr,
                    alias,
                    span_text,
                });
            }
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        Ok(cols)
    }

    fn parse_from_clause(&mut self) -> Result<FromClause> {
        let (head, flattened) = self.parse_from_head()?;
        if self.eat(TokenKind::On) {
            let _ = self.parse_expr()?;
            if self.orphan_join_clause.is_none() {
                self.orphan_join_clause = Some("ON");
            }
        } else if self.eat(TokenKind::Using) {
            self.expect(TokenKind::Lp)?;
            loop {
                let _ = self.parse_ident()?;
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::Rp)?;
            if self.orphan_join_clause.is_none() {
                self.orphan_join_clause = Some("USING");
            }
        }
        let mut joins = flattened;

        loop {
            let (natural, join_type) = if self.eat(TokenKind::Join) || self.eat(TokenKind::Comma) {
                (false, Some(JoinType::Inner))
            } else if matches!(
                self.peek().kind,
                TokenKind::Natural
                    | TokenKind::Left
                    | TokenKind::Right
                    | TokenKind::Full
                    | TokenKind::Outer
                    | TokenKind::Inner
                    | TokenKind::Cross
            ) {
                let n_kw = if self.peek_n(1).kind == TokenKind::Join {
                    1
                } else if self.peek_n(2).kind == TokenKind::Join {
                    2
                } else if self.peek_n(3).kind == TokenKind::Join {
                    3
                } else {
                    0
                };
                if n_kw == 0 {
                    self.advance();
                    let bad = self.peek();
                    return Err(
                        self.syntax_err_at(bad, format!("near \"{}\": syntax error", bad.text))
                    );
                }
                const JT_INNER: u8 = 0x01;
                const JT_CROSS: u8 = 0x02;
                const JT_NATURAL: u8 = 0x04;
                const JT_LEFT: u8 = 0x08;
                const JT_RIGHT: u8 = 0x10;
                const JT_OUTER: u8 = 0x20;
                const JT_ERROR: u8 = 0x80;
                let mut mask: u8 = 0;
                let mut words = Vec::with_capacity(n_kw);
                for _ in 0..n_kw {
                    let wt = self.advance();
                    words.push(wt.text);
                    if wt.text.eq_ignore_ascii_case("natural") {
                        mask |= JT_NATURAL;
                    } else if wt.text.eq_ignore_ascii_case("left") {
                        mask |= JT_LEFT | JT_OUTER;
                    } else if wt.text.eq_ignore_ascii_case("outer") {
                        mask |= JT_OUTER;
                    } else if wt.text.eq_ignore_ascii_case("right") {
                        mask |= JT_RIGHT | JT_OUTER;
                    } else if wt.text.eq_ignore_ascii_case("full") {
                        mask |= JT_LEFT | JT_RIGHT | JT_OUTER;
                    } else if wt.text.eq_ignore_ascii_case("inner") {
                        mask |= JT_INNER;
                    } else if wt.text.eq_ignore_ascii_case("cross") {
                        mask |= JT_INNER | JT_CROSS;
                    } else {
                        mask |= JT_ERROR;
                    }
                }
                self.expect(TokenKind::Join)?;
                if (mask & (JT_INNER | JT_OUTER)) == (JT_INNER | JT_OUTER)
                    || (mask & JT_ERROR) != 0
                    || (mask & (JT_OUTER | JT_LEFT | JT_RIGHT)) == JT_OUTER
                {
                    return Err(SqliteError::new(
                        sqliters_types::ErrorCode::Error,
                        format!("unknown join type: {}", words.join(" ")),
                    ));
                }
                let is_nat = (mask & JT_NATURAL) != 0;
                let jt = if (mask & (JT_LEFT | JT_RIGHT)) == (JT_LEFT | JT_RIGHT) {
                    JoinType::Full
                } else if (mask & JT_LEFT) != 0 {
                    JoinType::Left
                } else if (mask & JT_RIGHT) != 0 {
                    JoinType::Right
                } else if (mask & JT_CROSS) != 0 && !is_nat {
                    JoinType::Cross
                } else {
                    JoinType::Inner
                };
                (is_nat, Some(jt))
            } else {
                (false, None)
            };

            let Some(jt) = join_type else {
                break;
            };

            let right = self.parse_table_or_subquery()?;
            let constraint = if self.eat(TokenKind::On) {
                Some(JoinConstraint::On(self.parse_expr()?))
            } else if self.eat(TokenKind::Using) {
                self.expect(TokenKind::Lp)?;
                let mut cols = Vec::new();
                loop {
                    cols.push(self.parse_ident()?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(TokenKind::Rp)?;
                Some(JoinConstraint::Using(cols))
            } else {
                None
            };

            joins.push(JoinClause {
                join_type: jt,
                natural,
                right,
                constraint,
            });
        }

        Ok(FromClause { head, joins })
    }

    /// The first term of a FROM clause. parse.y's
    /// `seltablist ::= stl_prefix LP seltablist RP as on_using` takes the parenthesized list
    /// itself in place of the empty prefix when it has no alias and no ON / USING (`A = F`):
    /// `FROM (t1, t2) JOIN t3` is `FROM t1, t2 JOIN t3`. The terms after the first one are
    /// returned for the caller to continue with.
    fn parse_from_head(&mut self) -> Result<(TableOrSubquery, Vec<JoinClause>)> {
        if self.at(TokenKind::Lp)
            && !matches!(self.peek_n(1).kind, TokenKind::Select | TokenKind::Values | TokenKind::With)
        {
            let saved = (
                self.pos,
                self.max_param_idx,
                self.named_params.clone(),
                self.orphan_join_clause,
            );
            self.advance();
            if let Ok(list) = self.parse_from_clause()
                && !list.joins.is_empty()
                && self.eat(TokenKind::Rp)
            {
                let after_rp = self.pos;
                let alias = self.parse_optional_table_alias(&[]);
                if matches!(alias, Ok(None))
                    && !matches!(self.peek().kind, TokenKind::On | TokenKind::Using)
                {
                    self.pos = after_rp;
                    return Ok((list.head, list.joins));
                }
            }
            // Otherwise the list is a single term (or C's SF_NestedFrom subquery, which the
            // engine does not build): parse it as before.
            (self.pos, self.max_param_idx, self.named_params, self.orphan_join_clause) = saved;
        }
        Ok((self.parse_table_or_subquery()?, Vec::new()))
    }

    fn parse_table_or_subquery(&mut self) -> Result<TableOrSubquery> {
        if self.eat(TokenKind::Lp) {
            if matches!(
                self.peek().kind,
                TokenKind::Select | TokenKind::Values | TokenKind::With
            ) {
                let subq = self.parse_select_stmt()?;
                self.expect(TokenKind::Rp)?;
                let alias = self.parse_optional_table_alias(&[])?;
                return Ok(TableOrSubquery::Subquery {
                    query: Box::new(subq),
                    alias,
                });
            }
            // parse.y "seltablist ::= stl_prefix LP seltablist RP as on_using": a list of more
            // than one term is a SF_NestedFrom subquery "SELECT * FROM <list>"
            let fc = self.parse_from_clause()?;
            self.expect(TokenKind::Rp)?;
            if !fc.joins.is_empty() {
                NESTED_FROM_SEEN.with(|c| c.set(true));
                let alias = self.parse_optional_table_alias(&[])?;
                return Ok(TableOrSubquery::Subquery {
                    query: Box::new(SelectStmt {
                        ctes: Vec::new(),
                        body: SelectBody {
                            head: SelectCore::Select {
                                distinct: false,
                                projection: vec![ResultColumn::Star],
                                from: Some(fc),
                                selection: None,
                                group_by: Vec::new(),
                                having: None,
                                windows: Vec::new(),
                            },
                            compounds: Vec::new(),
                        },
                        order_by: Vec::new(),
                        limit: None,
                    }),
                    alias,
                });
            }
            let mut inner = fc.head;
            if let Some(outer_alias) = self.parse_optional_table_alias(&[])? {
                match &mut inner {
                    TableOrSubquery::Table { alias, .. }
                    | TableOrSubquery::TableFunction { alias, .. }
                    | TableOrSubquery::Subquery { alias, .. }
                        if alias.is_none() =>
                    {
                        *alias = Some(outer_alias);
                    }
                    _ => {
                        inner = TableOrSubquery::Subquery {
                            query: Box::new(SelectStmt {
                                ctes: Vec::new(),
                                body: SelectBody {
                                    head: SelectCore::Select {
                                        distinct: false,
                                        projection: vec![ResultColumn::Star],
                                        from: Some(FromClause {
                                            head: inner,
                                            joins: Vec::new(),
                                        }),
                                        selection: None,
                                        group_by: Vec::new(),
                                        having: None,
                                        windows: Vec::new(),
                                    },
                                    compounds: Vec::new(),
                                },
                                order_by: Vec::new(),
                                limit: None,
                            }),
                            alias: Some(outer_alias),
                        };
                    }
                }
            }
            return Ok(inner);
        }

        let name = self.parse_qualified_name()?;
        if self.eat(TokenKind::Lp) {
            let mut args = Vec::new();
            if !self.at(TokenKind::Rp) {
                loop {
                    args.push(self.parse_expr()?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
            }
            self.expect(TokenKind::Rp)?;
            let alias = self.parse_optional_table_alias(&[])?;
            return Ok(TableOrSubquery::TableFunction {
                schema: name.schema,
                name: name.name,
                args,
                alias,
            });
        }
        let alias = self.parse_optional_table_alias(&[])?;
        let indexed_by = self.parse_optional_index_hint()?;
        Ok(TableOrSubquery::Table {
            name,
            table_args: None,
            alias,
            indexed_by,
        })
    }

    fn parse_optional_index_hint(&mut self) -> Result<Option<IndexHint>> {
        if self.eat(TokenKind::Indexed) {
            self.expect(TokenKind::By)?;
            // (indexed_by ::= INDEXED BY nm: an id, a string or a join keyword)
            Ok(Some(IndexHint::IndexedBy(self.parse_nm()?)))
        } else if self.at(TokenKind::Not) && self.peek_n(1).kind == TokenKind::Indexed {
            self.advance();
            self.advance();
            Ok(Some(IndexHint::NotIndexed))
        } else {
            Ok(None)
        }
    }

    fn parse_optional_table_alias(&mut self, stop_tokens: &[TokenKind]) -> Result<Option<String>> {
        if self.eat(TokenKind::As) {
            return Ok(Some(self.parse_nm()?));
        }
        let next = self.peek().kind;
        if stop_tokens.contains(&next) {
            return Ok(None);
        }
        if matches!(next, TokenKind::Id | TokenKind::QuotedId)
            || Self::is_soft_alias_kw(next)
            || (stop_tokens.is_empty() && next == TokenKind::StringLiteral)
        {
            let tok = self.advance();
            return Ok(Some(self.alloc_ident_from_token(tok)));
        }
        Ok(None)
    }

    fn parse_optional_order_by(&mut self) -> Result<Vec<OrderByTerm>> {
        if !self.eat(TokenKind::Order) {
            return Ok(Vec::new());
        }
        self.expect(TokenKind::By)?;
        let mut terms = Vec::new();
        loop {
            let expr = self.parse_expr()?;
            let mut desc = false;
            if self.eat(TokenKind::Asc) {
                desc = false;
            } else if self.eat(TokenKind::Desc) {
                desc = true;
            }
            let nulls_last = if self.eat(TokenKind::Nulls) {
                if self.eat(TokenKind::First) {
                    Some(false)
                } else {
                    self.expect(TokenKind::Last)?;
                    Some(true)
                }
            } else {
                None
            };
            terms.push(OrderByTerm {
                expr,
                desc,
                nulls_last,
            });
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        Ok(terms)
    }

    fn parse_optional_limit(&mut self) -> Result<Option<LimitClause>> {
        if !self.eat(TokenKind::Limit) {
            return Ok(None);
        }
        let first = self.parse_expr()?;
        if self.eat(TokenKind::Offset) {
            let offset = self.parse_expr()?;
            Ok(Some(LimitClause {
                limit: first,
                offset: Some(offset),
            }))
        } else if self.eat(TokenKind::Comma) {
            // SQLite legacy `LIMIT offset, count` syntax!
            let count = self.parse_expr()?;
            Ok(Some(LimitClause {
                limit: count,
                offset: Some(first),
            }))
        } else {
            Ok(Some(LimitClause {
                limit: first,
                offset: None,
            }))
        }
    }

    // ========================================================================
    // Pratt Expression Parser (`sqlite/src/parse.y` operator precedences)
    // ========================================================================

    fn parse_expr(&mut self) -> Result<Expr> {
        self.parse_expr_bp(0)
    }

    fn parse_expr_bp(&mut self, min_bp: u8) -> Result<Expr> {
        // A guard against unbounded recursion, not C's check: C limits the height of the
        // expression tree as it builds the nodes (sqlite3ExprCheckHeight, parentheses add
        // none) and the depth of its parser stack (SQLITE_LIMIT_PARSER_DEPTH). Every level
        // of this recursion holds at least one entry of that stack, so C rejects whatever
        // passes this bound; the caller reports C's own error then.
        self.expr_depth += 1;
        if self.expr_depth > sqliters_types::limits::SQLITE_MAX_PARSER_DEPTH {
            self.expr_depth -= 1;
            return Err(SqliteError::new(
                sqliters_types::ErrorCode::Error,
                format!("Expression tree is too large (maximum depth {SQLITE_MAX_EXPR_DEPTH})"),
            ));
        }
        let res = self.parse_expr_bp_inner(min_bp);
        self.expr_depth -= 1;
        res
    }

    fn parse_expr_bp_inner(&mut self, min_bp: u8) -> Result<Expr> {
        let lhs_start = self.peek().offset;
        let mut lhs = self.parse_prefix_expr()?;
        let mut links = 0usize;

        loop {
            // (each pass may put one more operator node on top of `lhs`)
            links += 1;
            note_parse_nesting(self.expr_depth + links);
            let tok = self.peek();

            // Postfix COLLATE
            if tok.kind == TokenKind::Collate && 19 >= min_bp {
                self.advance();
                let collation = self.parse_collation_name()?;
                lhs = Expr::Collate {
                    expr: Box::new(lhs),
                    collation,
                };
                continue;
            }

            // Postfix ISNULL / NOTNULL / two-token `NOT NULL`
            if (tok.kind == TokenKind::IsNull || tok.kind == TokenKind::NotNull) && 7 >= min_bp {
                self.advance();
                lhs = Expr::IsNull {
                    expr: Box::new(lhs),
                    negated: tok.kind == TokenKind::NotNull,
                };
                continue;
            }
            if tok.kind == TokenKind::Not && self.peek_n(1).kind == TokenKind::Null && 7 >= min_bp {
                self.advance();
                self.advance();
                lhs = Expr::IsNull {
                    expr: Box::new(lhs),
                    negated: true,
                };
                continue;
            }

            // IS [NOT] NULL / IS [NOT] DISTINCT FROM / IS [NOT] rhs
            if tok.kind == TokenKind::Is && 7 >= min_bp {
                self.advance();
                let not = self.eat(TokenKind::Not);
                if self.eat(TokenKind::Null) {
                    lhs = Expr::IsNull {
                        expr: Box::new(lhs),
                        negated: not,
                    };
                    continue;
                }
                if self.eat(TokenKind::Distinct) {
                    self.expect(TokenKind::From)?;
                    let rhs = self.parse_expr_bp(8)?;
                    lhs = Expr::Binary {
                        left: Box::new(lhs),
                        op: if not { BinaryOp::Eq } else { BinaryOp::Ne },
                        // Wait: IS DISTINCT FROM is `IS NOT`, IS NOT DISTINCT FROM is `IS`!
                        right: Box::new(rhs),
                    };
                    if let Expr::Binary { ref mut op, .. } = lhs {
                        *op = if not { BinaryOp::Is } else { BinaryOp::IsNot };
                    }
                    continue;
                }
                let rhs = self.parse_expr_bp(8)?;
                lhs = Expr::Binary {
                    left: Box::new(lhs),
                    op: if not { BinaryOp::IsNot } else { BinaryOp::Is },
                    right: Box::new(rhs),
                };
                continue;
            }

            // [NOT] BETWEEN / [NOT] IN / [NOT] LIKE / [NOT] GLOB / [NOT] REGEXP / [NOT] MATCH
            if (tok.kind == TokenKind::Not
                && matches!(
                    self.peek_n(1).kind,
                    TokenKind::Between
                        | TokenKind::In
                        | TokenKind::Like
                        | TokenKind::Glob
                        | TokenKind::Regexp
                        | TokenKind::Match
                )
                || matches!(
                    tok.kind,
                    TokenKind::Between
                        | TokenKind::In
                        | TokenKind::Like
                        | TokenKind::Glob
                        | TokenKind::Regexp
                        | TokenKind::Match
                ))
                && 7 >= min_bp
            {
                let negated = self.eat(TokenKind::Not);
                let kw = self.advance();
                match kw.kind {
                    TokenKind::Between => {
                        // Parse bounds above AND (bp 5) so `AND` separates low and high!
                        // (parse.y: the low bound is any `expr` before the AND, `x BETWEEN a<>b AND c`
                        // included: the operators of BETWEEN's own level shift inside it)
                        let low = self.parse_expr_bp(6)?;
                        self.expect(TokenKind::And)?;
                        let high = self.parse_expr_bp(8)?;
                        lhs = Expr::Between {
                            expr: Box::new(lhs),
                            low: Box::new(low),
                            high: Box::new(high),
                            negated,
                        };
                    }
                    TokenKind::In => {
                        if self.eat(TokenKind::Lp) {
                            if self.eat(TokenKind::Rp) {
                                // parse.y: "A IN ()" is a constant (sqlite3ExprUnmapAndDelete
                                // of A), so ALTER TABLE RENAME leaves the names in A alone
                                // (TK_TRUEFALSE "false", or "true" for NOT IN), except that
                                // an A with a function in it (EP_HasFunc: it might be an
                                // aggregate) stays, as "false AND A" / "true OR A"
                                if expr_has_func(&lhs) {
                                    lhs = Expr::Binary {
                                        left: Box::new(Expr::Bool(negated)),
                                        op: if negated { BinaryOp::Or } else { BinaryOp::And },
                                        right: Box::new(lhs),
                                    };
                                } else {
                                    if self.track_spans {
                                        let end = kw.offset;
                                        self.ident_spans.by_ptr.retain(|_, span| {
                                            !(span.offset >= lhs_start && span.offset < end)
                                        });
                                    }
                                    lhs = Expr::Bool(negated);
                                }
                            } else if matches!(
                                self.peek().kind,
                                TokenKind::Select | TokenKind::Values | TokenKind::With
                            ) {
                                let subq = self.parse_select_stmt()?;
                                self.expect(TokenKind::Rp)?;
                                lhs = Expr::InSubquery {
                                    expr: Box::new(lhs),
                                    subquery: Box::new(subq),
                                    negated,
                                };
                            } else {
                                let mut list = Vec::new();
                                loop {
                                    list.push(self.parse_expr()?);
                                    if !self.eat(TokenKind::Comma) {
                                        break;
                                    }
                                }
                                self.expect(TokenKind::Rp)?;
                                // parse.y: a list that is one sub-select, "x IN ((SELECT ...))",
                                // is the sub-select on the right of IN (as PostgreSQL reads it)
                                lhs = if list.len() == 1 && matches!(list[0], Expr::Subquery(_)) {
                                    let Some(Expr::Subquery(subq)) = list.pop() else { unreachable!() };
                                    Expr::InSubquery { expr: Box::new(lhs), subquery: subq, negated }
                                } else if list.len() == 1
                                    && parse_time_constant(&list[0])
                                    && !matches!(list[0], Expr::Collate { .. })
                                    && !matches!(lhs, Expr::RowValue(_))
                                {
                                    // parse.y: "A IN (constant)" is "A == +constant" (NOT IN: the
                                    // NOT of that)
                                    let Some(rhs) = list.pop() else { unreachable!() };
                                    let eq = Expr::Binary {
                                        left: Box::new(lhs),
                                        op: BinaryOp::Eq,
                                        right: Box::new(Expr::Unary { op: UnaryOp::Plus, expr: Box::new(rhs) }),
                                    };
                                    if negated {
                                        Expr::Unary { op: UnaryOp::Not, expr: Box::new(eq) }
                                    } else {
                                        eq
                                    }
                                } else {
                                    Expr::InList {
                                        expr: Box::new(lhs),
                                        list,
                                        negated,
                                    }
                                };
                            }
                        } else {
                            // SQLite `expr [NOT] IN [schema.]table_name`
                            let table = self.parse_qualified_name()?;
                            // parse.y:1563 `expr in_op nm dbnm paren_exprlist`
                            let mut args = Vec::new();
                            if self.eat(TokenKind::Lp) {
                                loop {
                                    args.push(self.parse_expr()?);
                                    if !self.eat(TokenKind::Comma) {
                                        break;
                                    }
                                }
                                self.expect(TokenKind::Rp)?;
                            }
                            lhs = Expr::InTable {
                                expr: Box::new(lhs),
                                table,
                                args,
                                negated,
                            };
                        }
                    }
                    TokenKind::Like | TokenKind::Glob | TokenKind::Regexp | TokenKind::Match => {
                        let pattern = self.parse_expr_bp(8)?;
                        let escape = if self.eat(TokenKind::Escape) {
                            Some(Box::new(self.parse_expr_bp(8)?))
                        } else {
                            None
                        };
                        self.check_function_arguments(kw, 2 + usize::from(escape.is_some()))?;
                        let op = match kw.kind {
                            TokenKind::Glob => LikeOp::Glob,
                            TokenKind::Regexp => LikeOp::Regexp,
                            TokenKind::Match => LikeOp::Match,
                            _ => LikeOp::Like,
                        };
                        lhs = Expr::Like {
                            expr: Box::new(lhs),
                            pattern: Box::new(pattern),
                            escape,
                            op,
                            negated,
                        };
                    }
                    _ => unreachable!(),
                }
                continue;
            }

            // Standard binary operators
            let Some((op, l_bp, r_bp)) = Self::infix_binding_power(tok.kind) else {
                break;
            };
            if l_bp < min_bp {
                break;
            }
            self.advance();
            let rhs = self.parse_expr_bp(r_bp)?;
            lhs = Expr::Binary {
                left: Box::new(lhs),
                op,
                right: Box::new(rhs),
            };
        }

        Ok(lhs)
    }

    const fn infix_binding_power(kind: TokenKind) -> Option<(BinaryOp, u8, u8)> {
        match kind {
            TokenKind::Or => Some((BinaryOp::Or, 1, 2)),
            TokenKind::And => Some((BinaryOp::And, 3, 4)),
            TokenKind::Eq => Some((BinaryOp::Eq, 7, 8)),
            TokenKind::Ne => Some((BinaryOp::Ne, 7, 8)),
            TokenKind::Lt => Some((BinaryOp::Lt, 9, 10)),
            TokenKind::Le => Some((BinaryOp::Le, 9, 10)),
            TokenKind::Gt => Some((BinaryOp::Gt, 9, 10)),
            TokenKind::Ge => Some((BinaryOp::Ge, 9, 10)),
            TokenKind::BitAnd => Some((BinaryOp::BitAnd, 11, 12)),
            TokenKind::BitOr => Some((BinaryOp::BitOr, 11, 12)),
            TokenKind::LShift => Some((BinaryOp::ShiftLeft, 11, 12)),
            TokenKind::RShift => Some((BinaryOp::ShiftRight, 11, 12)),
            TokenKind::Plus => Some((BinaryOp::Add, 13, 14)),
            TokenKind::Minus => Some((BinaryOp::Subtract, 13, 14)),
            TokenKind::Star => Some((BinaryOp::Multiply, 15, 16)),
            TokenKind::Slash => Some((BinaryOp::Divide, 15, 16)),
            TokenKind::Rem => Some((BinaryOp::Remainder, 15, 16)),
            TokenKind::Concat => Some((BinaryOp::Concat, 17, 18)),
            TokenKind::Arrow => Some((BinaryOp::JsonExtract, 17, 18)),
            TokenKind::DoubleArrow => Some((BinaryOp::JsonExtractText, 17, 18)),
            _ => None,
        }
    }

    fn parse_prefix_expr(&mut self) -> Result<Expr> {
        let tok = self.peek();
        match tok.kind {
            TokenKind::Not => {
                self.advance();
                if self.eat(TokenKind::Exists) {
                    self.expect(TokenKind::Lp)?;
                    let subq = self.parse_select_stmt()?;
                    self.expect(TokenKind::Rp)?;
                    return Ok(Expr::Exists {
                        subquery: Box::new(subq),
                        negated: true,
                    });
                }
                let e = self.parse_expr_bp(5)?;
                Ok(Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(e),
                })
            }
            TokenKind::Minus => {
                self.advance();
                let start_pos = self.pos;
                let next_tok = self.peek();
                let next_is_hex = next_tok.kind == TokenKind::Integer
                    && (next_tok.text.starts_with("0x") || next_tok.text.starts_with("0X"));
                let rhs = self.parse_expr_bp(20)?;
                // Fold `-9223372036854775808` (including `-(9223372036854775808)` / `-(+9223372036854775808)`)
                // to `Expr::Integer(i64::MIN)` while keeping `-9223372036854775808.0` as `Expr::Float`.
                let is_i64_min_int_tokens = {
                    let slice = &self.tokens[start_pos..self.pos];
                    let mut int_count = 0usize;
                    let mut all_valid = !slice.is_empty();
                    for t in slice {
                        match t.kind {
                            TokenKind::Lp | TokenKind::Rp | TokenKind::Plus => {}
                            TokenKind::Integer
                                if !t.text.starts_with("0x")
                                    && !t.text.starts_with("0X")
                                    && t.text.replace('_', "").trim_start_matches('0') == "9223372036854775808" =>
                            {
                                int_count += 1;
                            }
                            _ => {
                                all_valid = false;
                                break;
                            }
                        }
                    }
                    all_valid && int_count == 1
                };
                if is_i64_min_int_tokens {
                    return Ok(Expr::Integer(i64::MIN));
                }
                if let Expr::Float(f) = rhs {
                    return Ok(Expr::Float(-f));
                }
                if let Expr::OversizedHex(h) = rhs {
                    let neg_h = if let Some(stripped) = h.strip_prefix('-') {
                        stripped.to_owned()
                    } else {
                        format!("-{h}")
                    };
                    if self.in_trigger_body {
                        return Ok(Expr::OversizedHex(neg_h));
                    }
                    return Err(SqliteError::new(
                        sqliters_types::ErrorCode::Error,
                        format!("hex literal too big: {neg_h}"),
                    ));
                }
                if let Expr::Integer(i) = rhs {
                    if i == i64::MIN && next_is_hex {
                        let neg_h = format!("-{}", next_tok.text);
                        if self.in_trigger_body {
                            return Ok(Expr::OversizedHex(neg_h));
                        }
                        return Err(SqliteError::new(
                            sqliters_types::ErrorCode::Error,
                            format!("hex literal too big: {neg_h}"),
                        ));
                    }
                    if let Some(neg) = i.checked_neg() {
                        return Ok(Expr::Integer(neg));
                    }
                }
                Ok(Expr::Unary {
                    op: UnaryOp::Negate,
                    expr: Box::new(rhs),
                })
            }
            TokenKind::Plus => {
                self.advance();
                let rhs = self.parse_expr_bp(20)?;
                Ok(Expr::Unary {
                    op: UnaryOp::Plus,
                    expr: Box::new(rhs),
                })
            }
            TokenKind::BitNot => {
                self.advance();
                let rhs = self.parse_expr_bp(20)?;
                Ok(Expr::Unary {
                    op: UnaryOp::BitNot,
                    expr: Box::new(rhs),
                })
            }
            _ => {
                // Special case `-9223372036854775808` where positive token became Float(9223372036854775808.0)
                self.parse_primary_expr()
            }
        }
    }

    fn parse_primary_expr(&mut self) -> Result<Expr> {
        let tok = self.peek();
        match tok.kind {
            TokenKind::Null => {
                self.advance();
                Ok(Expr::Null)
            }
            TokenKind::True | TokenKind::False
                if !matches!(self.peek_n(1).kind, TokenKind::Dot | TokenKind::Lp) =>
            {
                self.advance();
                Ok(Expr::Bool(tok.kind == TokenKind::True))
            }
            TokenKind::CurrentDate => {
                self.advance();
                Ok(Expr::CurrentTimeKw(CurrentTimeKind::Date))
            }
            TokenKind::CurrentTime => {
                self.advance();
                Ok(Expr::CurrentTimeKw(CurrentTimeKind::Time))
            }
            TokenKind::CurrentTimestamp => {
                self.advance();
                Ok(Expr::CurrentTimeKw(CurrentTimeKind::Timestamp))
            }
            TokenKind::Integer => {
                self.advance();
                match parse_int_literal(tok.text) {
                    Ok(Some(i)) => Ok(Expr::Integer(i)),
                    Ok(None) => Ok(Expr::Float(parse_float_literal(tok.text)?)),
                    Err(e)
                        if self.in_trigger_body
                            && (tok.text.starts_with("0x") || tok.text.starts_with("0X")) =>
                    {
                        let _ = e;
                        Ok(Expr::OversizedHex(tok.text.to_owned()))
                    }
                    Err(e) => Err(e),
                }
            }
            TokenKind::Float => {
                self.advance();
                Ok(Expr::Float(parse_float_literal(tok.text)?))
            }
            // The C grammar allows STRING as a name in table.column and schema.table.column.
            TokenKind::StringLiteral if self.peek_n(1).kind != TokenKind::Dot => {
                self.advance();
                Ok(Expr::String(dequote(tok.text)))
            }
            TokenKind::BlobLiteral => {
                self.advance();
                Ok(Expr::Blob(decode_blob_literal(tok.text)?))
            }
            TokenKind::Variable => {
                if tok.text.starts_with('#')
                    && tok.text.as_bytes().get(1).is_some_and(u8::is_ascii_digit)
                {
                    return Err(
                        self.syntax_err_at(tok, format!("near \"{}\": syntax error", tok.text))
                    );
                }
                self.advance();
                let param = self.resolve_bind_param(tok)?;
                Ok(Expr::Bind(param))
            }
            TokenKind::Exists => {
                self.advance();
                self.expect(TokenKind::Lp)?;
                let subq = self.parse_select_stmt()?;
                self.expect(TokenKind::Rp)?;
                Ok(Expr::Exists {
                    subquery: Box::new(subq),
                    negated: false,
                })
            }
            TokenKind::Raise if self.peek_n(1).kind == TokenKind::Lp => {
                self.advance();
                self.expect(TokenKind::Lp)?;
                let action_tok = self.peek();
                match action_tok.kind {
                    TokenKind::Ignore => {
                        self.advance();
                        self.expect(TokenKind::Rp)?;
                        Ok(Expr::Raise {
                            action: RaiseAction::Ignore,
                            message: None,
                        })
                    }
                    TokenKind::Rollback | TokenKind::Abort | TokenKind::Fail => {
                        self.advance();
                        let action = match action_tok.kind {
                            TokenKind::Rollback => RaiseAction::Rollback,
                            TokenKind::Abort => RaiseAction::Abort,
                            TokenKind::Fail => RaiseAction::Fail,
                            _ => unreachable!(),
                        };
                        self.expect(TokenKind::Comma)?;
                        let msg = self.parse_expr()?;
                        self.expect(TokenKind::Rp)?;
                        Ok(Expr::Raise {
                            action,
                            message: Some(Box::new(msg)),
                        })
                    }
                    _ => Err(self.syntax_err_at(
                        action_tok,
                        format!("near \"{}\": syntax error", action_tok.text),
                    )),
                }
            }
            TokenKind::Cast => {
                self.advance();
                self.expect(TokenKind::Lp)?;
                let expr = self.parse_expr()?;
                self.expect(TokenKind::As)?;
                // CAST LP expr AS typetoken RP: typetoken is empty, or typename (ids) with an
                // optional "(signed)" or "(signed, signed)"
                let mut type_parts = Vec::new();
                loop {
                    if self.at(TokenKind::Lp) && !type_parts.is_empty() {
                        self.advance();
                        self.parse_typetoken_args()?;
                        break;
                    } else if Self::can_be_ident(self.peek().kind) || self.at(TokenKind::StringLiteral) {
                        type_parts.push(self.advance().text.to_owned());
                    } else {
                        break;
                    }
                }
                self.expect(TokenKind::Rp)?;
                Ok(Expr::Cast {
                    expr: Box::new(expr),
                    type_name: type_parts.join(" "),
                })
            }
            TokenKind::Case => {
                self.advance();
                let operand = if !self.at(TokenKind::When) {
                    Some(Box::new(self.parse_expr()?))
                } else {
                    None
                };
                let mut branches = Vec::new();
                while self.eat(TokenKind::When) {
                    let cond = self.parse_expr()?;
                    self.expect(TokenKind::Then)?;
                    let val = self.parse_expr()?;
                    branches.push((cond, val));
                }
                if branches.is_empty() {
                    return Err(self.syntax_err_at(tok, "CASE requires at least one WHEN branch"));
                }
                let else_expr = if self.eat(TokenKind::Else) {
                    Some(Box::new(self.parse_expr()?))
                } else {
                    None
                };
                self.expect(TokenKind::End)?;
                Ok(Expr::Case {
                    operand,
                    branches,
                    else_expr,
                })
            }
            TokenKind::Lp => {
                self.advance();
                if matches!(
                    self.peek().kind,
                    TokenKind::Select | TokenKind::Values | TokenKind::With
                ) {
                    let subq = self.parse_select_stmt()?;
                    self.expect(TokenKind::Rp)?;
                    return Ok(Expr::Subquery(Box::new(subq)));
                }
                let first = self.parse_expr()?;
                if self.eat(TokenKind::Comma) {
                    let mut elems = vec![first];
                    loop {
                        elems.push(self.parse_expr()?);
                        if !self.eat(TokenKind::Comma) {
                            break;
                        }
                    }
                    self.expect(TokenKind::Rp)?;
                    return Ok(Expr::RowValue(elems));
                }
                self.expect(TokenKind::Rp)?;
                Ok(first)
            }
            k if Self::can_be_ident(k) || Self::is_join_kw(k) || k == TokenKind::StringLiteral => {
                let first_dbl_quoted = tok.text.starts_with('"');
                let first = self.parse_nm()?;
                // Function call: `name(...)`
                if self.eat(TokenKind::Lp) {
                    let mut distinct = false;
                    let args = if self.eat(TokenKind::Rp) {
                        FunctionArgs::Exprs(Vec::new())
                    } else if self.eat(TokenKind::Star) {
                        self.expect(TokenKind::Rp)?;
                        // parse.y `idj LP STAR RP`: sqlite3ExprFunction(pParse, 0, ..) — a call
                        // without arguments (the core keeps count(*) apart)
                        if first.eq_ignore_ascii_case("count") {
                            FunctionArgs::Star
                        } else {
                            FunctionArgs::Exprs(Vec::new())
                        }
                    } else {
                        if self.eat(TokenKind::Distinct) {
                            distinct = true;
                            if self.eat(TokenKind::Rp) {
                                return Err(SqliteError::new(
                                    ErrorCode::Error,
                                    "DISTINCT aggregates must have exactly one argument",
                                ));
                            }
                        } else {
                            let _ = self.eat(TokenKind::All);
                        }
                        let mut exprs = Vec::new();
                        if !self.at(TokenKind::Order) {
                            loop {
                                exprs.push(self.parse_expr()?);
                                if !self.eat(TokenKind::Comma) {
                                    break;
                                }
                            }
                        }
                        let order_by = self.parse_optional_order_by()?;
                        self.expect(TokenKind::Rp)?;
                        self.check_function_arguments(tok, exprs.len())?;
                        if order_by.is_empty() {
                            FunctionArgs::Exprs(exprs)
                        } else {
                            FunctionArgs::Ordered { exprs, order_by }
                        }
                    };
                    #[cfg(feature = "ordered-set-aggregates")]
                    let (args, distinct) = {
                        let mut args = args;
                        let mut distinct = distinct;
                        if matches!(args, FunctionArgs::Exprs(_))
                            && self.peek().kind == TokenKind::Id
                            && self.peek().text.eq_ignore_ascii_case("WITHIN")
                            && self.peek_n(1).kind == TokenKind::Group
                        {
                            self.advance();
                            self.expect(TokenKind::Group)?;
                            self.expect(TokenKind::Lp)?;
                            self.expect(TokenKind::Order)?;
                            self.expect(TokenKind::By)?;
                            let order_expr = self.parse_expr()?;
                            self.expect(TokenKind::Rp)?;
                            if let FunctionArgs::Exprs(mut exprs) = args {
                                exprs.insert(0, order_expr);
                                args = FunctionArgs::Exprs(exprs);
                            }
                            distinct = false;
                        }
                        (args, distinct)
                    };
                    let filter = if self.eat(TokenKind::Filter) {
                        self.expect(TokenKind::Lp)?;
                        self.expect(TokenKind::Where)?;
                        let f = self.parse_expr()?;
                        self.expect(TokenKind::Rp)?;
                        Some(Box::new(f))
                    } else {
                        None
                    };
                    let over = if self.eat(TokenKind::Over) {
                        if self.eat(TokenKind::Lp) {
                            let spec = self.parse_window_spec()?;
                            self.expect(TokenKind::Rp)?;
                            Some(WindowRef::Spec(Box::new(spec)))
                        } else {
                            Some(WindowRef::Name(self.parse_nm()?))
                        }
                    } else {
                        None
                    };
                    if distinct && over.is_some() {
                        return Err(SqliteError::new(
                            ErrorCode::Error,
                            "DISTINCT is not supported for window functions",
                        ));
                    }
                    return Ok(Expr::FunctionCall {
                        name: first,
                        distinct,
                        args,
                        filter,
                        over,
                    });
                }

                // Qualified column `table.col` or `schema.table.col`
                if self.eat(TokenKind::Dot) {
                    let second = self.parse_nm()?;
                    if self.eat(TokenKind::Dot) {
                        let third = self.parse_nm()?;
                        return Ok(Expr::Column(ColumnRef::schema_table_qualified(
                            first, second, third,
                        )));
                    }
                    return Ok(Expr::Column(ColumnRef::table_qualified(first, second)));
                }

                if first_dbl_quoted {
                    Ok(Expr::Column(ColumnRef::unqualified_double_quoted(first)))
                } else {
                    Ok(Expr::Column(ColumnRef::unqualified(first)))
                }
            }
            _ => Err(self.syntax_err_at(tok, format!("near \"{}\": syntax error", tok.text))),
        }
    }

    fn resolve_bind_param(&mut self, tok: Token<'a>) -> Result<BindParam> {
        let txt = tok.text;
        if txt == "?" {
            self.max_param_idx += 1;
            return Ok(BindParam::Anonymous(self.max_param_idx));
        }
        if let Some(digits) = txt.strip_prefix('?') {
            let idx = digits
                .parse::<usize>()
                .map_err(|_| self.syntax_err_at(tok, "variable number out of range"))?;
            if idx == 0 {
                return Err(self.syntax_err_at(tok, "?0 is not a valid SQLite parameter"));
            }
            if idx > self.max_param_idx {
                self.max_param_idx = idx;
            }
            return Ok(BindParam::Numbered(idx));
        }
        if let Some(&existing_idx) = self.named_params.get(txt) {
            return Ok(BindParam::Named(txt.to_owned(), existing_idx));
        }
        self.max_param_idx += 1;
        let idx = self.max_param_idx;
        self.named_params.insert(txt.to_owned(), idx);
        Ok(BindParam::Named(txt.to_owned(), idx))
    }
}

/// Splits raw module arguments inside `CREATE VIRTUAL TABLE ... USING module(...)`
/// at top-level commas while preserving balanced parentheses, brackets, braces,
/// quoted strings/identifiers, and comments.
pub fn split_vtab_raw_args(inner_sql: &str) -> Vec<String> {
    if inner_sql.trim().is_empty() {
        return Vec::new();
    }
    let bytes = inner_sql.as_bytes();
    let mut args = Vec::new();
    let mut seg_start = 0usize;
    let mut i = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\'' | b'"' | b'`' => {
                let quote = b;
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == quote {
                        if i + 1 < bytes.len() && bytes[i + 1] == quote {
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            b'-' if i + 1 < bytes.len() && bytes[i + 1] == b'-' => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                if i + 1 < bytes.len() {
                    i += 2;
                }
            }
            b'(' => {
                paren_depth += 1;
                i += 1;
            }
            b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
            }
            b'[' => {
                bracket_depth += 1;
                i += 1;
            }
            b']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                i += 1;
            }
            b'{' => {
                brace_depth += 1;
                i += 1;
            }
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                i += 1;
            }
            b',' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                args.push(inner_sql[seg_start..i].trim().to_owned());
                i += 1;
                seg_start = i;
            }
            _ => {
                i += 1;
            }
        }
    }

    args.push(inner_sql[seg_start..].trim().to_owned());
    args
}

/// `ExprHasProperty(p, EP_HasFunc)`: the expression has a function call in it, LIKE / GLOB /
/// REGEXP / MATCH, CURRENT_* and `->` / `->>` being functions in C's tree. The property
/// propagates from operands (EP_Propagate) but not out of a subquery.
/// sqlite3ExprIsConstant() at parse time (exprNodeIsConstant without a function lookup): a
/// literal, a parameter, TRUE/FALSE, the CURRENT_* keywords (SQLITE_FUNC_SLOCHNG) and any
/// operator, CAST, COLLATE, CASE or list over such terms. A sub-query, a column and any other
/// function call are not (a deterministic function would be, with its arguments: only the
/// code generator, which sees the function registry, knows).
fn parse_time_constant(e: &Expr) -> bool {
    match e {
        Expr::Null
        | Expr::Bool(_)
        | Expr::Integer(_)
        | Expr::OversizedHex(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::Bind(_)
        | Expr::CurrentTimeKw(_) => true,
        Expr::Unary { expr, .. } | Expr::Collate { expr, .. } | Expr::Cast { expr, .. } | Expr::IsNull { expr, .. } => {
            parse_time_constant(expr)
        }
        Expr::Binary { left, right, .. } => parse_time_constant(left) && parse_time_constant(right),
        Expr::Between { expr, low, high, .. } => {
            parse_time_constant(expr) && parse_time_constant(low) && parse_time_constant(high)
        }
        Expr::InList { expr, list, .. } => parse_time_constant(expr) && list.iter().all(parse_time_constant),
        Expr::Case { operand, branches, else_expr } => {
            operand.as_deref().is_none_or(parse_time_constant)
                && branches.iter().all(|(w, t)| parse_time_constant(w) && parse_time_constant(t))
                && else_expr.as_deref().is_none_or(parse_time_constant)
        }
        Expr::RowValue(items) => items.iter().all(parse_time_constant),
        _ => false,
    }
}

fn expr_has_func(e: &Expr) -> bool {
    match e {
        Expr::FunctionCall { .. } | Expr::Like { .. } | Expr::CurrentTimeKw(_) => true,
        Expr::Binary { op: BinaryOp::JsonExtract | BinaryOp::JsonExtractText, .. } => true,
        Expr::Null | Expr::Bool(_) | Expr::Integer(_) | Expr::OversizedHex(_) | Expr::Float(_)
        | Expr::String(_) | Expr::Blob(_) | Expr::Bind(_) | Expr::Column(_)
        | Expr::Subquery(_) | Expr::Exists { .. } => false,
        Expr::Unary { expr, .. } | Expr::Collate { expr, .. } | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. } | Expr::InSubquery { expr, .. } | Expr::InTable { expr, .. } => {
            expr_has_func(expr)
        }
        Expr::Binary { left, right, .. } => expr_has_func(left) || expr_has_func(right),
        Expr::Between { expr, low, high, .. } => {
            expr_has_func(expr) || expr_has_func(low) || expr_has_func(high)
        }
        Expr::InList { expr, list, .. } => expr_has_func(expr) || list.iter().any(expr_has_func),
        Expr::Case { operand, branches, else_expr } => {
            operand.as_deref().is_some_and(expr_has_func)
                || branches.iter().any(|(w, t)| expr_has_func(w) || expr_has_func(t))
                || else_expr.as_deref().is_some_and(expr_has_func)
        }
        Expr::Raise { message, .. } => message.as_deref().is_some_and(expr_has_func),
        Expr::RowValue(v) => v.iter().any(expr_has_func),
    }
}

/// `triggerSpanDup(db, zStart, zEnd)` (trigger.c): `sqlite3DbSpanDup()` of the text (leading
/// and trailing white space removed) with every white-space character turned into a space.
fn trigger_span_dup(text: &str) -> String {
    let is_space = |c: char| matches!(c, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r');
    text.trim_matches(is_space).chars().map(|c| if is_space(c) { ' ' } else { c }).collect()
}
