//! `sqliters-syntax`: SQLite 3.56.0 lexical scanner (`tokenize.c`), `sqlite3_complete` DFA
//! (`complete.c`), and lightweight SQL identifier/catalog value types.
//!
//! All SQL statement parsing is performed by the single Lemon `parse.y` parser in
//! `sqliters-codegen`.
#![forbid(unsafe_code)]

pub mod complete;
pub mod token;

pub use complete::{first_statement_end_offset, is_complete};
pub use token::{
    Token, TokenKind, dequote, is_empty_or_comment, keyword_kind, scan_sql_parameters,
    split_first_statement, tokenize,
};

/// Structural `[schema.]object` SQL name (`nm dbnm` / `fullname` in `sqlite/src/parse.y`).
///
/// `schema` and `name` are stored already dequoted and are **never** flattened with `.` so a
/// quoted identifier containing a literal dot (e.g. `"a.b"`) remains unambiguous from `a.b`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct QualifiedName {
    pub schema: Option<String>,
    pub name: String,
}

impl QualifiedName {
    /// Creates an unqualified object name (`schema: None`).
    #[inline]
    pub fn unqualified(name: impl Into<String>) -> Self {
        Self {
            schema: None,
            name: name.into(),
        }
    }

    /// Creates a schema-qualified object name (`schema: Some(schema)`).
    #[inline]
    pub fn qualified(schema: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            schema: Some(schema.into()),
            name: name.into(),
        }
    }

    /// Formats the name for SQLite diagnostic messages (`"schema.name"` or `"name"`).
    pub fn display_name(&self) -> String {
        match &self.schema {
            Some(s) => format!("{s}.{}", self.name),
            None => self.name.clone(),
        }
    }

    /// Formats the name as valid SQL, double-quoting components when needed.
    pub fn display_sql(&self) -> String {
        match &self.schema {
            Some(s) => format!("{}.{}", quote_sql_ident(s), quote_sql_ident(&self.name)),
            None => quote_sql_ident(&self.name),
        }
    }
}

/// Structural 1-, 2-, or 3-part column reference (`[schema.][table.]column`).
#[derive(Debug, Clone)]
pub struct ColumnRef {
    pub schema: Option<String>,
    pub table: Option<String>,
    pub column: String,
    pub double_quoted: bool,
}

impl PartialEq for ColumnRef {
    fn eq(&self, other: &Self) -> bool {
        self.schema == other.schema && self.table == other.table && self.column == other.column
    }
}

impl Eq for ColumnRef {}

impl std::hash::Hash for ColumnRef {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.schema.hash(state);
        self.table.hash(state);
        self.column.hash(state);
    }
}

impl ColumnRef {
    /// Creates a 1-part unqualified column reference (`column`).
    #[inline]
    pub fn unqualified(column: impl Into<String>) -> Self {
        Self {
            schema: None,
            table: None,
            column: column.into(),
            double_quoted: false,
        }
    }

    /// Creates a 1-part double-quoted identifier (`"column"`).
    #[inline]
    pub fn unqualified_double_quoted(column: impl Into<String>) -> Self {
        Self {
            schema: None,
            table: None,
            column: column.into(),
            double_quoted: true,
        }
    }

    /// Creates a 2-part table-qualified column reference (`table.column`).
    #[inline]
    pub fn table_qualified(table: impl Into<String>, column: impl Into<String>) -> Self {
        Self {
            schema: None,
            table: Some(table.into()),
            column: column.into(),
            double_quoted: false,
        }
    }

    /// Creates a 3-part schema-and-table-qualified column reference (`schema.table.column`).
    #[inline]
    pub fn schema_table_qualified(
        schema: impl Into<String>,
        table: impl Into<String>,
        column: impl Into<String>,
    ) -> Self {
        Self {
            schema: Some(schema.into()),
            table: Some(table.into()),
            column: column.into(),
            double_quoted: false,
        }
    }

    /// Formats the column reference for SQLite diagnostic messages (`"s.t.c"`, `"t.c"`, or `"c"`).
    pub fn display_name(&self) -> String {
        match (&self.schema, &self.table) {
            (Some(s), Some(t)) => format!("{s}.{t}.{}", self.column),
            (None, Some(t)) => format!("{t}.{}", self.column),
            (_, None) => self.column.clone(),
        }
    }
}

fn quote_sql_ident(ident: &str) -> String {
    let is_simple = !ident.is_empty()
        && ident
            .bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()));
    if is_simple {
        ident.to_owned()
    } else {
        format!("\"{}\"", ident.replace('"', "\"\""))
    }
}

/// `ON CONFLICT` resolution policy (`OE_*` in `sqlite/src/sqliteInt.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConflictAction {
    #[default]
    Abort,
    Rollback,
    Fail,
    Ignore,
    Replace,
}

/// Foreign key `ON DELETE` / `ON UPDATE` action (`OE_*` in `sqlite/src/sqliteInt.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FkAction {
    #[default]
    NoAction,
    Restrict,
    SetNull,
    SetDefault,
    Cascade,
}

impl FkAction {
    pub const fn as_sql_str(self) -> &'static str {
        match self {
            Self::NoAction => "NO ACTION",
            Self::Restrict => "RESTRICT",
            Self::SetNull => "SET NULL",
            Self::SetDefault => "SET DEFAULT",
            Self::Cascade => "CASCADE",
        }
    }
}

/// Trigger execution timing (`BEFORE`, `AFTER`, `INSTEAD OF`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TriggerTiming {
    #[default]
    Before,
    After,
    InsteadOf,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_complete_matches_sqlite_complete_c() {
        assert!(!is_complete(""));
        assert!(!is_complete("   -- comment without newline"));
        assert!(!is_complete("SELECT 1"));
        assert!(is_complete("SELECT 1;"));
        assert!(!is_complete("SELECT 'unterminated;"));
        assert!(is_complete("SELECT 'a;b';"));
        assert!(!is_complete(
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO log VALUES(1);"
        ));
        assert!(is_complete(
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO log VALUES(1); END;"
        ));
        assert!(!is_complete(
            "CREATE TEMP TRIGGER tr AFTER INSERT ON t WHEN CASE WHEN 1 THEN 1 END BEGIN SELECT CASE WHEN 1 THEN 2 END;"
        ));
        assert!(is_complete(
            "CREATE TEMP TRIGGER tr AFTER INSERT ON t WHEN CASE WHEN 1 THEN 1 END BEGIN SELECT CASE WHEN 1 THEN 2 END; END;"
        ));
    }

    #[test]
    fn test_tokenize_split_and_parameter_scan() {
        let sql = "SELECT 1_000_000, 0xdead_beef, X'4142', ?, ?3, :user_id, :user_id; SELECT 2;";
        let (first, tail) = split_first_statement(sql);
        assert_eq!(tail.trim(), "SELECT 2;");
        assert!(!is_empty_or_comment(first));
        assert!(is_empty_or_comment("  -- comment only\n ; "));
        let (max_idx, named) = scan_sql_parameters(first).unwrap();
        assert_eq!(max_idx, 4);
        assert_eq!(named.get(":user_id"), Some(&4));
    }
}
