//! Schema catalog (`sqlite_schema` / `sqlite_master` on Page 1), ported from `sqlite/src/build.c`
//! and `sqlite/src/prepare.c`.
#![forbid(unsafe_code)]

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use sqliters_btree::Btree;
use sqliters_syntax::FkAction;
use sqliters_syntax::{
    ColumnConstraint, ColumnRef, CommonTableExpr, ConflictAction, CreateIndexStmt, CreateTableStmt,
    Expr, FromClause, IndexedColumn, JoinClause, JoinConstraint, LimitClause,
    OrderByTerm, QualifiedName, ResultColumn, SelectBody, SelectCore, SelectStmt, Stmt,
    TableConstraint, TableOrSubquery, TokenKind, TriggerTiming, WindowFrame, WindowFrameBound,
    WindowRef, WindowSpec, parse_one, tokenize,
};
use sqliters_types::{
    Collation, CustomCollation, ErrorCode, ExecutionServices, KeySortOrder, Pgno, Result,
    SqliteError, TypeAffinity, Value, decode_record_with_encoding, encode_record_with_encoding,
};
use sqliters_vdbe::P4;

use crate::execution_context::CollationRegistry;

use crate::trigger::{
    TriggerSchema, fix_permanent_trigger, is_reserved_trigger_or_system_name,
    reject_raise_outside_trigger_expr, replace_bind_params_with_null_in_trigger,
    validate_trigger_body_dml_targets,
};
use crate::window::{is_window_bound_constant, reject_window_in_ddl_expr};

#[derive(Debug, Clone)]
pub struct CheckSchema {
    pub label: String,
    pub expr: Expr,
}

/// The declared type of a column as C SQLite keeps it (`sqlite3AddColumn` / `sqlite3StdType[]`
/// in build.c): a type that is exactly one of the standard type names (in any letter case) is
/// stored as a code, not as text, and reads back in its canonical upper-case spelling
/// (`PRAGMA table_info`, `sqlite3_column_decltype`, the column list of `CREATE TABLE ... AS`).
/// Custom types use sqlite3Dequote on the full type token.
pub(crate) fn canonical_std_type_name(decl: &str) -> String {
    const STD: [&str; 6] = ["ANY", "BLOB", "INT", "INTEGER", "REAL", "TEXT"];
    for t in STD {
        if decl.eq_ignore_ascii_case(t) {
            return t.to_owned();
        }
    }
    dequote_declared_type(decl).into_owned()
}

fn dequote_declared_type(decl: &str) -> Cow<'_, str> {
    let quote = match decl.as_bytes().first() {
        Some(b'[') => ']',
        Some(b'"') => '"',
        Some(b'\'') => '\'',
        Some(b'`') => '`',
        _ => return Cow::Borrowed(decl),
    };
    let mut chars = decl[1..].chars().peekable();
    let mut name = String::new();
    while let Some(ch) = chars.next() {
        if ch == quote && chars.next_if_eq(&quote).is_none() {
            break;
        }
        name.push(ch);
    }
    Cow::Owned(name)
}

#[derive(Debug, Clone)]
pub struct ColumnSchema {
    pub name: String,
    pub type_name: String,
    pub affinity: TypeAffinity,
    pub collation: Collation,
    pub custom_collation: Option<String>,
    /// The collation name as the COLLATE clause spells it (`sqlite3ColumnColl`).
    pub collation_spelling: Option<String>,
    pub not_null: Option<ConflictAction>,
    pub default_expr: Option<Expr>,
    /// Source text of `default_expr` as written in the schema (see `ColumnDef::default_src`).
    pub default_src: Option<String>,
    pub generated: Option<(Expr, bool)>,
    pub is_primary_key: bool,
    /// `true` when the column has an inline `UNIQUE` column constraint (`COLFLAG_UNIQUE` in `sqliteInt.h`).
    pub is_unique: bool,
    /// 1-based position within PRIMARY KEY (`0` if not part of PK), matching `PRAGMA table_info`.
    pub pk_order: usize,
}

/// `valueFromExpr` (`vdbemem.c:1795`): the constant a DEFAULT expression stands for when a
/// row is shorter than the table (rows written before `ALTER TABLE ... ADD COLUMN`), with
/// `affinity` applied; `None` when the expression is not one of the forms C can fold — a
/// literal (number, string, blob, NULL, TRUE/FALSE) under any nesting of unary `+` / `-` and
/// `CAST` — in which case such rows read NULL.
fn default_value_from_expr(expr: &Expr, affinity: TypeAffinity) -> Option<Value> {
    use sqliters_syntax::UnaryOp;
    match expr {
        Expr::Unary {
            op: UnaryOp::Plus,
            expr,
        } => default_value_from_expr(expr, affinity),
        Expr::Cast { expr, type_name } => {
            let cast_affinity = TypeAffinity::from_declared_type(type_name);
            let inner = default_value_from_expr(expr, cast_affinity)?;
            Some(affinity.apply(sqliters_vdbe::eval_cast(inner, type_name)))
        }
        Expr::Unary {
            op: UnaryOp::Negate,
            expr: inner,
        } => match inner.as_ref() {
            // A negative numeric literal is folded in one step.
            Expr::Integer(i) => Some(affinity.apply(Value::Integer(i.wrapping_neg()))),
            Expr::Float(f) => Some(affinity.apply(Value::real(-*f))),
            // `-(-5)`, `-'12'`, `-x'31'`: evaluate, `sqlite3VdbeMemNumerify`, negate.
            _ => {
                let v = default_value_from_expr(inner, affinity)?;
                let negated = match sqliters_vdbe::eval_cast(v, "NUMERIC") {
                    Value::Null => Value::Null,
                    Value::Real(r) => Value::real(-r),
                    Value::Integer(i64::MIN) => Value::real(-(i64::MIN as f64)),
                    Value::Integer(i) => Value::Integer(-i),
                    other => other,
                };
                Some(affinity.apply(negated))
            }
        },
        Expr::Null => Some(Value::Null),
        Expr::Bool(b) => Some(affinity.apply(Value::Integer(i64::from(*b)))),
        Expr::Integer(i) => Some(affinity.apply(Value::Integer(*i))),
        Expr::Float(f) => Some(affinity.apply(Value::real(*f))),
        Expr::String(s) => Some(affinity.apply(Value::Text(s.clone()))),
        Expr::Blob(b) => Some(Value::Blob(b.clone())),
        _ => None,
    }
}

/// `valueFromExpr` for a float literal default (optionally with one minus sign) of a
/// TEXT-affinity column: C builds the value from the token text (`"%s%s", zNeg, zToken`) and
/// TEXT affinity leaves that text alone, so a short row reads `'5.'` or `'1e3'` rather than the
/// canonical rendering of the number.
fn default_float_token_text(
    expr: &Expr,
    src: Option<&str>,
    affinity: TypeAffinity,
) -> Option<Value> {
    use sqliters_syntax::UnaryOp;
    if affinity != TypeAffinity::Text {
        return None;
    }
    let mut e = expr;
    while let Expr::Unary {
        op: UnaryOp::Plus,
        expr: inner,
    } = e
    {
        e = inner;
    }
    let neg = match e {
        Expr::Float(value) => value.is_sign_negative(),
        Expr::Unary {
            op: UnaryOp::Negate,
            expr: inner,
        } => match inner.as_ref() {
            Expr::Float(value) => !value.is_sign_negative(),
            _ => return None,
        },
        _ => return None,
    };
    // The stored span includes comments. The TEXT fallback uses the numeric token's spelling.
    let tokens = tokenize(src?).ok()?;
    if tokens.iter().filter(|token| token.kind == TokenKind::Minus).count() > 1 {
        return None;
    }
    let mut literals = tokens.iter().filter(|token| {
        !matches!(
            token.kind,
            TokenKind::Plus | TokenKind::Minus | TokenKind::Lp | TokenKind::Rp | TokenKind::Eof
        )
    });
    let token = literals.next()?;
    if token.kind != TokenKind::Float || literals.next().is_some() {
        return None;
    }
    let tok: String = token.text.chars().filter(|&c| c != '_').collect();
    Some(Value::Text(if neg { format!("-{tok}") } else { tok }))
}

impl ColumnSchema {
    pub fn collation_name(&self) -> &str {
        if let Some(ref cname) = self.custom_collation {
            cname.as_str()
        } else {
            match self.collation {
                Collation::Binary => "BINARY",
                Collation::NoCase => "NOCASE",
                Collation::RTrim => "RTRIM",
            }
        }
    }

    pub fn key_sort_order(&self, desc: bool, nulls_last: bool) -> KeySortOrder {
        KeySortOrder {
            desc,
            nulls_last,
            collation: self.collation,
            custom_collation: self
                .custom_collation
                .as_deref()
                .map(CustomCollation::unbound),
        }
    }
    /// Extracts a constant `P4` fallback (with column affinity + `STRICT` `REAL` coercion) for
    /// `OP_Column` when reading rows written prior to `ALTER TABLE ... ADD COLUMN`.
    pub fn default_p4_for_table(&self, table_strict: bool) -> P4 {
        // `sqlite3ColumnDefault` → `sqlite3ValueFromExpr(db, pDflt, enc, pCol->affinity, &v)`.
        let Some(v) = self.default_expr.as_ref().and_then(|e| {
            default_float_token_text(e, self.default_src.as_deref(), self.affinity)
                .or_else(|| default_value_from_expr(e, self.affinity))
        }) else {
            return P4::None;
        };
        let mut coerced = v;
        if table_strict
            && self.type_name.trim().eq_ignore_ascii_case("REAL")
            && let Value::Integer(iv) = coerced
        {
            coerced = Value::real(iv as f64);
        }
        match coerced {
            Value::Null => P4::None,
            Value::Integer(i) => P4::Int64(i),
            Value::Real(r) => P4::Real(r),
            Value::Text(s) => P4::Str(s),
            Value::Blob(b) => P4::Blob(b),
        }
    }

    pub fn default_p4(&self) -> P4 {
        self.default_p4_for_table(false)
    }

    /// Estimates column width (`pCol->szEst` in `sqlite/src/build.c:1559-1775`), where 1 unit = 4 bytes.
    pub fn estimated_width(&self) -> u32 {
        let trimmed = self.type_name.trim();
        if trimmed.is_empty() {
            return 1;
        }
        if matches!(self.affinity, TypeAffinity::Text | TypeAffinity::Blob) {
            let upper = trimmed.to_ascii_uppercase();
            if let Some(pos) = upper.find("CHAR").or_else(|| upper.find("BLOB")) {
                let tail = &upper[pos + 4..];
                if let Some(dpos) = tail.find(|c: char| c.is_ascii_digit()) {
                    let digits: String = tail[dpos..]
                        .chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect();
                    if let Ok(v) = digits.parse::<u32>() {
                        return (v / 4 + 1).clamp(1, 255);
                    }
                }
            }
            return 5;
        }
        1
    }
}

#[derive(Debug, Clone)]
pub struct ForeignKeySchema {
    pub id: usize,
    pub from_cols: Vec<usize>,
    pub from_col_names: Vec<String>,
    pub ref_table: String,
    pub ref_cols: Option<Vec<String>>,
    pub on_delete: FkAction,
    pub on_update: FkAction,
    pub deferred: bool,
}

/// Physical primary key identifying a single row in either a normal rowid Table B+Tree
/// or an index-organized `WITHOUT ROWID` Index B-Tree.
#[derive(Debug, Clone, PartialEq)]
pub enum TableRowKey {
    Rowid(i64),
    WithoutRowidPk(Vec<Value>),
}

impl TableRowKey {
    #[inline]
    pub fn rowid_or_zero(&self) -> i64 {
        match self {
            Self::Rowid(r) => *r,
            Self::WithoutRowidPk(_) => 0,
        }
    }
}

/// Table-level `sqlite_stat1` statistics (`pTable->nRowLogEst`, `pTable->szTabRow`, `TF_HasStat1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableStat1 {
    pub n_rows: u64,
    pub n_row_log_est: i16,
    pub sz_tab_row: Option<i16>,
    pub has_stat1: bool,
}

impl Default for TableStat1 {
    fn default() -> Self {
        Self {
            n_rows: 1_048_576,
            n_row_log_est: 200,
            sz_tab_row: None,
            has_stat1: false,
        }
    }
}

/// Index-level `sqlite_stat1` statistics (`pIndex->aiRowLogEst`, `bUnordered`, `noSkipScan`, `szIdxRow`, `hasStat1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexStat1 {
    pub int_values: Vec<u64>,
    pub row_log_est: Vec<i16>,
    pub unordered: bool,
    pub no_skip_scan: bool,
    pub sz_idx_row: Option<i16>,
    pub has_stat1: bool,
}

/// Computes `10 * log2(x)` matching `sqlite3LogEst` (`sqlite/src/util.c:2082-2099`).
/// `sqlite3Config.bExtraSchemaChecks` (`SQLITE_TESTCTRL_EXTRA_SCHEMA_CHECKS`): on by default;
/// one setting for the process, like the rest of `sqlite3Config`.
static EXTRA_SCHEMA_CHECKS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Sets `sqlite3Config.bExtraSchemaChecks` (the "invalid rootpage" checks of
/// sqlite3InitCallback).
pub fn set_extra_schema_checks(on: bool) {
    EXTRA_SCHEMA_CHECKS.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn extra_schema_checks() -> bool {
    EXTRA_SCHEMA_CHECKS.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn sqlite_log_est(mut x: u64) -> i16 {
    const A: [i16; 8] = [0, 2, 3, 5, 6, 7, 8, 9];
    let mut y: i16 = 40;
    if x < 8 {
        if x < 2 {
            return 0;
        }
        while x < 8 {
            y -= 10;
            x <<= 1;
        }
    } else {
        let i = 60i16 - (x.leading_zeros() as i16);
        y += i * 10;
        x >>= i as u32;
    }
    A[(x & 7) as usize] + y - 10
}

/// Log-space addition `10 * log2(2^(a/10) + 2^(b/10))` matching `sqlite3LogEstAdd` (`sqlite/src/util.c:2055-2076`).
pub fn sqlite_log_est_add(a: i16, b: i16) -> i16 {
    const X: [u8; 32] = [
        10, 10, 9, 9, 8, 8, 7, 7, 7, 6, 6, 6, 5, 5, 5, 4, 4, 4, 4, 3, 3, 3, 3, 3, 3, 2, 2, 2, 2, 2,
        2, 2,
    ];
    if a >= b {
        if a > b + 49 {
            return a;
        }
        if a > b + 31 {
            return a + 1;
        }
        a + i16::from(X[(a - b) as usize])
    } else {
        if b > a + 49 {
            return b;
        }
        if b > a + 31 {
            return b + 1;
        }
        b + i16::from(X[(b - a) as usize])
    }
}

/// Converts a `LogEst` back to an integer estimate (`sqlite3LogEstToInt` in `sqlite/src/util.c:2102-2115`).
pub fn sqlite_log_est_to_int(mut x: i16) -> u64 {
    let mut n = i64::from(x % 10);
    x /= 10;
    if n >= 5 {
        n -= 2;
    } else if n >= 1 {
        n -= 1;
    }
    if x > 60 {
        return i64::MAX as u64;
    }
    if x >= 3 {
        ((n + 8) as u64) << ((x - 3) as u32)
    } else {
        ((n + 8) as u64) >> ((3 - x) as u32)
    }
}

/// Builds default `aiRowLogEst` for an index without `sqlite_stat1` (`sqlite3DefaultRowEst` in `sqlite/src/build.c:4632-4670`).
pub fn default_index_row_log_est(
    table_row_log_est: i16,
    n_key_col: usize,
    unique: bool,
    is_partial: bool,
) -> Vec<i16> {
    const A_VAL: [i16; 5] = [33, 32, 30, 28, 26];
    let mut a = vec![0i16; n_key_col + 1];
    let mut x = table_row_log_est;
    if x < 99 {
        x = 99;
    }
    if is_partial {
        x -= 10;
    }
    a[0] = x;
    for i in 1..=n_key_col {
        if i <= 5 {
            a[i] = A_VAL[i - 1];
        } else {
            a[i] = 23;
        }
    }
    if unique && n_key_col > 0 {
        a[n_key_col] = 0;
    }
    a
}

/// Decodes a `sqlite_stat1.stat` string matching `decodeIntArray` (`sqlite/src/analyze.c:1520-1580`).
pub fn decode_stat1_string(stat_str: &str, n_out: usize) -> IndexStat1 {
    let bytes = stat_str.as_bytes();
    let mut pos = 0usize;
    let mut int_values = vec![0u64; n_out];
    let mut row_log_est = vec![0i16; n_out];
    let mut i = 0usize;

    while pos < bytes.len() {
        let mut v: u64 = 0;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            v = v
                .wrapping_mul(10)
                .wrapping_add(u64::from(bytes[pos] - b'0'));
            pos += 1;
        }
        if i < n_out {
            int_values[i] = v;
            row_log_est[i] = sqlite_log_est(v);
            i += 1;
        }
        if pos < bytes.len() && bytes[pos] == b' ' {
            pos += 1;
        } else {
            break;
        }
    }

    while i < n_out {
        if i > 0 {
            int_values[i] = int_values[i - 1];
            row_log_est[i] = row_log_est[i - 1];
        } else {
            int_values[i] = 0;
            row_log_est[i] = 0;
        }
        i += 1;
    }

    let mut unordered = false;
    let mut no_skip_scan = false;
    let mut sz_idx_row = None;

    while pos < bytes.len() {
        let rest = &stat_str[pos..];
        if rest.starts_with("unordered") {
            unordered = true;
        } else if let Some(after_sz) = rest.strip_prefix("sz=") {
            let after_bytes = after_sz.as_bytes();
            if !after_bytes.is_empty() && after_bytes[0].is_ascii_digit() {
                let mut sz: i64 = 0;
                let mut k = 0usize;
                while k < after_bytes.len() && after_bytes[k].is_ascii_digit() {
                    sz = sz
                        .saturating_mul(10)
                        .saturating_add(i64::from(after_bytes[k] - b'0'));
                    k += 1;
                }
                if sz < 2 {
                    sz = 2;
                }
                sz_idx_row = Some(sqlite_log_est(sz as u64));
            }
        } else if rest.starts_with("noskipscan") {
            no_skip_scan = true;
        }
        while pos < bytes.len() && bytes[pos] != b' ' {
            pos += 1;
        }
        while pos < bytes.len() && bytes[pos] == b' ' {
            pos += 1;
        }
    }

    IndexStat1 {
        int_values,
        row_log_est,
        unordered,
        no_skip_scan,
        sz_idx_row,
        has_stat1: true,
    }
}

#[derive(Debug, Clone)]
pub struct TableSchema {
    pub schema_rowid: i64,
    pub name: String,
    pub root_pgno: Pgno,
    pub columns: Vec<ColumnSchema>,
    /// Index of the `INTEGER PRIMARY KEY` column that aliases the B+Tree `rowid`, if any (`iPKey` in `sqliteInt.h`).
    pub rowid_alias_col: Option<usize>,
    pub rowid_pk_conflict: ConflictAction,
    pub autoincrement: bool,
    pub without_rowid: bool,
    /// Deduplicated `PRIMARY KEY` columns in PK key order for `WITHOUT ROWID` tables (`pPk->aiColumn[0..nKeyCol]`).
    pub without_rowid_pk_cols: Vec<IndexedColSchema>,
    /// Non-VIRTUAL non-PK column indices in table declaration order stored after `without_rowid_pk_cols` in `root_pgno`.
    pub without_rowid_extra_cols: Vec<usize>,
    pub without_rowid_pk_conflict: ConflictAction,
    pub without_rowid_pk_autoindex_name: String,
    pub strict: bool,
    pub checks: Vec<CheckSchema>,
    pub foreign_keys: Vec<ForeignKeySchema>,
    pub raw_sql: String,
    pub stat1: TableStat1,
    pub without_rowid_pk_stat1: Option<IndexStat1>,
    /// Built by a CREATE TABLE in SQLITE_TESTCTRL_IMPOSTER mode: the `db->init.imposterTable`
    /// it was built with (2 and above: read-only), 0 for other tables. An object over an
    /// existing b-tree with no sqlite_schema row.
    pub imposter: u8,
}

impl TableSchema {
    /// A valid STRICT table stores these WITHOUT ROWID key fields as integers.
    pub(crate) fn has_strict_integer_without_rowid_key(&self) -> bool {
        self.strict && self.without_rowid && !self.without_rowid_pk_cols.is_empty()
            && self.without_rowid_pk_cols.iter().all(|part| {
                part.col_idx.and_then(|index| self.columns.get(index)).is_some_and(|column| {
                    let declared = column.type_name.trim();
                    declared.eq_ignore_ascii_case("INT") || declared.eq_ignore_ascii_case("INTEGER")
                })
            })
    }

    /// Whether any column has REAL affinity (C stores integral values of such columns as
    /// integers in some statements and converts them back when the column is read).
    #[inline]
    pub fn has_real_col(&self) -> bool {
        self.columns
            .iter()
            .any(|c| c.affinity == TypeAffinity::Real)
    }

    /// Built-in descriptor for `sqlite_schema` / `sqlite_master` stored on root page 1.
    pub fn sqlite_schema_table() -> Self {
        let mk_col = |name: &str, ty: &str, aff: TypeAffinity| ColumnSchema {
            name: name.to_owned(),
            type_name: ty.to_owned(),
            affinity: aff,
            collation: Collation::Binary,
            custom_collation: None,
            collation_spelling: None,
            not_null: None,
            default_expr: None,
            default_src: None,
            generated: None,
            is_primary_key: false,
            is_unique: false,
            pk_order: 0,
        };
        Self {
            schema_rowid: 0,
            name: "sqlite_schema".to_owned(),
            root_pgno: 1,
            columns: vec![
                mk_col("type", "TEXT", TypeAffinity::Text),
                mk_col("name", "TEXT", TypeAffinity::Text),
                mk_col("tbl_name", "TEXT", TypeAffinity::Text),
                mk_col("rootpage", "INT", TypeAffinity::Integer),
                mk_col("sql", "TEXT", TypeAffinity::Text),
            ],
            rowid_alias_col: None,
            rowid_pk_conflict: ConflictAction::Abort,
            autoincrement: false,
            without_rowid: false,
            without_rowid_pk_cols: Vec::new(),
            without_rowid_extra_cols: Vec::new(),
            without_rowid_pk_conflict: ConflictAction::Abort,
            without_rowid_pk_autoindex_name: String::new(),
            strict: false,
            checks: Vec::new(),
            foreign_keys: Vec::new(),
            raw_sql: "CREATE TABLE sqlite_schema(type text,name text,tbl_name text,rootpage int,sql text)".to_owned(),
            stat1: TableStat1::default(),
            without_rowid_pk_stat1: None,
            imposter: 0,
        }
    }

    pub fn default_sz_tab_row(&self) -> i16 {
        let mut w_table: u64 = self
            .columns
            .iter()
            .map(|c| u64::from(c.estimated_width()))
            .sum();
        if self.rowid_alias_col.is_none() && !self.without_rowid {
            w_table += 1;
        }
        sqlite_log_est(w_table.max(1) * 4)
    }

    pub fn effective_sz_tab_row(&self) -> i16 {
        self.stat1
            .sz_tab_row
            .unwrap_or_else(|| self.default_sz_tab_row())
    }

    pub fn find_column(&self, name: &str) -> Option<(usize, &ColumnSchema)> {
        self.columns
            .iter()
            .enumerate()
            .find(|(_, c)| c.name.eq_ignore_ascii_case(name))
    }

    /// Returns `true` if `name` refers to the implicit B+Tree rowid (`rowid`, `_rowid_`, or `oid`)
    /// and is NOT shadowed by an explicit user column of the same name.
    pub fn is_implicit_rowid_name(&self, name: &str) -> bool {
        if self.without_rowid || self.find_column(name).is_some() {
            return false;
        }
        name.eq_ignore_ascii_case("rowid")
            || name.eq_ignore_ascii_case("_rowid_")
            || name.eq_ignore_ascii_case("oid")
    }

    /// Key sort orders of the primary Index B-Tree (`nKeyField == without_rowid_pk_cols.len()`) for `WITHOUT ROWID`.
    pub fn without_rowid_pk_orders(&self) -> Vec<KeySortOrder> {
        self.without_rowid_pk_cols
            .iter()
            .map(|ic| ic.sort_order.clone())
            .collect()
    }

    /// Extracts the `nPk` primary key values from a full logical table row (`columns.len()`).
    pub fn extract_without_rowid_pk(&self, logical_vals: &[Value]) -> Vec<Value> {
        self.without_rowid_pk_cols
            .iter()
            .map(|ic| logical_vals[ic.col_idx.expect("PK col has col_idx")].clone())
            .collect()
    }

    /// Maps a 0-based logical table column index (`col_idx`) to its physical record slot in
    /// `root_pgno` (`[without_rowid_pk_cols..., without_rowid_extra_cols...]` on `WITHOUT ROWID`
    /// tables without virtual columns; `col_idx` on rowid tables without virtual columns).
    pub fn physical_record_slot(&self, col_idx: usize) -> usize {
        if !self.without_rowid {
            return col_idx;
        }
        if let Some(pk_pos) = self
            .without_rowid_pk_cols
            .iter()
            .position(|ic| ic.col_idx == Some(col_idx))
        {
            return pk_pos;
        }
        if let Some(extra_pos) = self
            .without_rowid_extra_cols
            .iter()
            .position(|&ci| ci == col_idx)
        {
            return self.without_rowid_pk_cols.len() + extra_pos;
        }
        col_idx
    }

    /// Synthesizes an [`IndexSchema`] descriptor representing the `WITHOUT ROWID` primary B-Tree
    /// (`root_pgno`) for query planning (`IndexSeek`) and `PRAGMA index_list`.
    pub fn without_rowid_pk_as_index(&self) -> Option<IndexSchema> {
        if !self.without_rowid {
            return None;
        }
        Some(IndexSchema {
            schema_rowid: 0,
            name: self.without_rowid_pk_autoindex_name.clone(),
            table_name: self.name.clone(),
            root_pgno: self.root_pgno,
            unique: true,
            conflict: self.without_rowid_pk_conflict,
            columns: self.without_rowid_pk_cols.clone(),
            where_clause: None,
            is_autoindex: true,
            origin: "pk",
            raw_sql: None,
            table_without_rowid: true,
            trailing_pk_cols: Vec::new(),
            stat1: self.without_rowid_pk_stat1.clone(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct IndexedColSchema {
    pub col_idx: Option<usize>,
    pub expr: Option<Expr>,
    pub name: String,
    pub sort_order: KeySortOrder,
}

#[derive(Debug, Clone)]
pub struct IndexSchema {
    pub schema_rowid: i64,
    pub name: String,
    pub table_name: String,
    pub root_pgno: Pgno,
    pub unique: bool,
    pub conflict: ConflictAction,
    pub columns: Vec<IndexedColSchema>,
    pub where_clause: Option<Expr>,
    pub is_autoindex: bool,
    /// `"pk"` (PRIMARY KEY), `"u"` (UNIQUE), or `"c"` (CREATE INDEX), matching `PRAGMA index_list`.
    pub origin: &'static str,
    pub raw_sql: Option<String>,
    pub table_without_rowid: bool,
    /// Non-redundant PK columns appended after `columns` on secondary indexes of `WITHOUT ROWID` tables.
    pub trailing_pk_cols: Vec<IndexedColSchema>,
    pub stat1: Option<IndexStat1>,
}

impl IndexSchema {
    pub fn effective_row_log_est(&self, tbl: &TableSchema) -> Vec<i16> {
        if let Some(ref s) = self.stat1
            && s.has_stat1
            && s.row_log_est.len() > self.columns.len()
        {
            return s.row_log_est.clone();
        }
        default_index_row_log_est(
            tbl.stat1.n_row_log_est,
            self.columns.len(),
            self.unique,
            self.where_clause.is_some(),
        )
    }

    pub fn is_unordered(&self) -> bool {
        self.stat1.as_ref().is_some_and(|s| s.unordered)
    }

    pub fn is_no_skip_scan(&self) -> bool {
        self.stat1.as_ref().is_some_and(|s| s.no_skip_scan)
    }

    pub fn default_sz_idx_row(&self, tbl: &TableSchema) -> i16 {
        if self.origin == "pk" && self.table_without_rowid && self.root_pgno == tbl.root_pgno {
            return tbl.default_sz_tab_row();
        }
        let mut w_index: u64 = 0;
        for ic in self.columns.iter().chain(self.trailing_pk_cols.iter()) {
            w_index += match ic.col_idx {
                Some(ci) => tbl
                    .columns
                    .get(ci)
                    .map_or(1, |c| u64::from(c.estimated_width())),
                None => 1,
            };
        }
        if !self.table_without_rowid {
            // build.c `estimateIndexWidth` sums over all `nColumn` entries of `aiColumn`: for a
            // rowid table the last one is the rowid (`x < 0` counts 1).
            w_index += 1;
        }
        sqlite_log_est(w_index.max(1) * 4)
    }

    pub fn effective_sz_idx_row(&self, tbl: &TableSchema) -> i16 {
        self.stat1
            .as_ref()
            .and_then(|s| s.sz_idx_row)
            .unwrap_or_else(|| self.default_sz_idx_row(tbl))
    }
    /// Returns the full `KeySortOrder` slice for the on-disk Index B-Tree record:
    /// - Rowid table index: `[indexed_col_0, ..., indexed_col_{k-1}, trailing_rowid]`
    /// - `WITHOUT ROWID` index: `[indexed_col_0, ..., indexed_col_{k-1}, trailing_pk_cols...]`
    pub fn key_sort_orders(&self) -> Vec<KeySortOrder> {
        let mut orders: Vec<KeySortOrder> =
            self.columns.iter().map(|c| c.sort_order.clone()).collect();
        if self.table_without_rowid {
            orders.extend(self.trailing_pk_cols.iter().map(|c| c.sort_order.clone()));
        } else {
            // Trailing table rowid tie-breaker is always ASC BINARY
            orders.push(KeySortOrder::default());
        }
        orders
    }

    /// Reconstructs the `nPk` primary key tuple of `tbl` from a decoded index record `hit`
    /// (`[columns..., trailing_pk_cols...]`, or `[pk_cols..., extra_cols...]` when `self.root_pgno == tbl.root_pgno`).
    pub fn extract_without_rowid_pk_from_hit(
        &self,
        tbl: &TableSchema,
        hit: &[Value],
    ) -> Vec<Value> {
        if self.origin == "pk" && self.root_pgno == tbl.root_pgno {
            let n = tbl.without_rowid_pk_cols.len().min(hit.len());
            return hit[..n].to_vec();
        }
        let mut pk = Vec::with_capacity(tbl.without_rowid_pk_cols.len());
        for pk_col in &tbl.without_rowid_pk_cols {
            if let Some(slot) = self.without_rowid_pk_slot_in_index(pk_col) {
                pk.push(hit.get(slot).cloned().unwrap_or(Value::Null));
            } else {
                pk.push(Value::Null);
            }
        }
        pk
    }

    /// Locates the physical record slot (`[columns..., trailing_pk_cols...]`) in this secondary
    /// index that stores `pk_col` of its `WITHOUT ROWID` table.
    pub fn without_rowid_pk_slot_in_index(&self, pk_col: &IndexedColSchema) -> Option<usize> {
        if let Some(pos) = self.columns.iter().position(|ic| {
            ic.col_idx == pk_col.col_idx
                && ic
                    .sort_order
                    .collation_name()
                    .eq_ignore_ascii_case(pk_col.sort_order.collation_name())
        }) {
            return Some(pos);
        }
        self.trailing_pk_cols
            .iter()
            .position(|tc| {
                tc.col_idx == pk_col.col_idx
                    && tc
                        .sort_order
                        .collation_name()
                        .eq_ignore_ascii_case(pk_col.sort_order.collation_name())
            })
            .map(|tpos| self.columns.len() + tpos)
    }
}

/// Pending inline autoindex (`sqlite_autoindex_<table>_<n>`) derived from `CREATE TABLE` constraints.
#[derive(Debug, Clone)]
pub struct PendingAutoIndex {
    pub name: String,
    pub unique: bool,
    pub conflict: ConflictAction,
    pub origin: &'static str,
    pub columns: Vec<IndexedColSchema>,
    pub trailing_pk_cols: Vec<IndexedColSchema>,
}

/// Parsed view entry from `sqlite_schema` / `sqlite_temp_schema` (`type = 'view'`, `rootpage = 0`).
#[derive(Debug, Clone)]
pub struct ViewSchema {
    pub schema_rowid: i64,
    pub name: String,
    pub columns: Option<Vec<String>>,
    pub select: SelectStmt,
    pub raw_sql: String,
}

/// Virtual table catalog definition loaded lazily from `sqlite_schema` (`type = 'table'`, `rootpage = 0`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualTableDef {
    pub schema_rowid: i64,
    pub name: String,
    pub module_name: String,
    pub args: Vec<String>,
    pub sql: String,
}

/// Complete in-memory catalog of tables, indexes, views, and triggers loaded from `sqlite_schema` (Page 1).
#[derive(Debug, Clone, Default)]
pub struct SchemaData {
    pub tables: Vec<TableSchema>,
    pub virtual_tables: Vec<VirtualTableDef>,
    pub indexes: Vec<IndexSchema>,
    pub views: Vec<ViewSchema>,
    pub triggers: Vec<TriggerSchema>,
    pub schema_cookie: u32,
    pub loaded: bool,
    pub had_pages: bool,
    /// The rows of `sqlite_stat1` (tbl, idx, stat) in the order `sqlite3AnalysisLoad()` reads
    /// them, as last read by [`Schema::reload_stat1`]: C's code generator (the port) loads
    /// its statistics from them with C's `analysisLoader()`.
    pub stat1_rows: Vec<(String, Option<String>, String)>,
    /// Column COLLATE names visited by sqlite3InitCallback, in catalog/token order.
    pub(crate) c_collation_entries: Vec<String>,
}

/// Copy-on-write (`Arc`-backed) schema handle so `Schema::clone` and `snapshot_open_schemas`
/// are O(1) atomic refcount increments on DML/query hot paths, cloning [`SchemaData`] only on DDL.
#[derive(Debug, Clone, Default)]
pub struct Schema(Arc<SchemaData>);

impl Deref for Schema {
    type Target = SchemaData;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Schema {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        Arc::make_mut(&mut self.0)
    }
}

impl SchemaData {
    /// `tblHash.count + idxHash.count + trigHash.count` of C's schema, which holds the schema
    /// table itself as well (see SQLITE_LIMIT_SCHEMA).
    pub fn c_object_count(&self) -> usize {
        1 + self.tables.len()
            + self.views.len()
            + self.virtual_tables.len()
            + self.indexes.len()
            + self.triggers.len()
    }
}

/// `sqlite3InitCallback()`: "too many schema objects" once a schema holds more than
/// SQLITE_LIMIT_SCHEMA tables, indexes and triggers. The schema table alone is too many when
/// the limit is 0 (SQLITE_ERROR); otherwise the row that passes it stops the `sqlite3_exec()`
/// of the schema query (SQLITE_ABORT).
pub(crate) fn c_schema_limit_error(n_objects: usize, limit: i32) -> Option<SqliteError> {
    if n_objects as i64 <= i64::from(limit) {
        return None;
    }
    let code = if limit < 1 { ErrorCode::Error } else { ErrorCode::Abort };
    Some(SqliteError::new(code, "too many schema objects"))
}

impl Schema {
    #[inline]
    pub fn from_data(data: SchemaData) -> Self {
        Self(Arc::new(data))
    }
    pub fn is_schema_table_name(name: &str) -> bool {
        name.eq_ignore_ascii_case("sqlite_schema")
            || name.eq_ignore_ascii_case("sqlite_master")
            || name.eq_ignore_ascii_case("sqlite_temp_schema")
            || name.eq_ignore_ascii_case("sqlite_temp_master")
    }

    pub fn is_temp_schema_table_name(name: &str) -> bool {
        name.eq_ignore_ascii_case("sqlite_temp_schema")
            || name.eq_ignore_ascii_case("sqlite_temp_master")
    }

    pub fn find_table(&self, name: &str) -> Option<TableSchema> {
        if Self::is_temp_schema_table_name(name) {
            let mut tbl = TableSchema::sqlite_schema_table();
            tbl.name = "sqlite_temp_schema".to_owned();
            tbl.root_pgno = 0;
            return Some(tbl);
        }
        if Self::is_schema_table_name(name) {
            return Some(TableSchema::sqlite_schema_table());
        }
        self.tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
            .cloned()
    }

    pub fn find_user_table(&self, name: &str) -> Option<&TableSchema> {
        self.tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
    }

    pub fn find_user_table_mut(&mut self, name: &str) -> Option<&mut TableSchema> {
        self.tables
            .iter_mut()
            .find(|t| t.name.eq_ignore_ascii_case(name))
    }

    pub fn find_virtual_table(&self, name: &str) -> Option<&VirtualTableDef> {
        self.virtual_tables
            .iter()
            .find(|vt| vt.name.eq_ignore_ascii_case(name))
    }

    pub fn find_virtual_table_mut(&mut self, name: &str) -> Option<&mut VirtualTableDef> {
        self.virtual_tables
            .iter_mut()
            .find(|vt| vt.name.eq_ignore_ascii_case(name))
    }

    pub fn find_view(&self, name: &str) -> Option<&ViewSchema> {
        self.views
            .iter()
            .find(|v| v.name.eq_ignore_ascii_case(name))
    }

    pub fn find_view_mut(&mut self, name: &str) -> Option<&mut ViewSchema> {
        self.views
            .iter_mut()
            .find(|v| v.name.eq_ignore_ascii_case(name))
    }

    pub fn find_index(&self, name: &str) -> Option<&IndexSchema> {
        self.indexes
            .iter()
            .find(|idx| idx.name.eq_ignore_ascii_case(name))
    }

    pub fn find_index_including_without_rowid_pk(&self, name: &str) -> Option<IndexSchema> {
        if let Some(idx) = self.find_index(name) {
            return Some(idx.clone());
        }
        self.tables
            .iter()
            .filter_map(TableSchema::without_rowid_pk_as_index)
            .find(|idx| idx.name.eq_ignore_ascii_case(name))
    }

    /// Resolves INDEXED BY against the named table's persistent indexes.
    pub(crate) fn find_index_for_table(&self, table: &TableSchema, name: &str) -> Option<IndexSchema> {
        self.find_index_including_without_rowid_pk(name)
            .filter(|index| index.table_name.eq_ignore_ascii_case(&table.name))
    }

    pub fn indexes_for_table(&self, table_name: &str) -> Vec<IndexSchema> {
        self.indexes
            .iter()
            .filter(|idx| idx.table_name.eq_ignore_ascii_case(table_name))
            .cloned()
            .collect()
    }

    pub fn find_trigger(&self, name: &str) -> Option<&TriggerSchema> {
        self.triggers
            .iter()
            .find(|tr| tr.is_active() && tr.name.eq_ignore_ascii_case(name))
    }

    pub fn find_trigger_mut(&mut self, name: &str) -> Option<&mut TriggerSchema> {
        self.triggers
            .iter_mut()
            .find(|tr| tr.is_active() && tr.name.eq_ignore_ascii_case(name))
    }

    pub fn triggers_for_table(&self, table_name: &str) -> Vec<TriggerSchema> {
        self.triggers
            .iter()
            .filter(|tr| {
                tr.is_active()
                    && !tr.detached_to_temp
                    && tr.tbl_name.eq_ignore_ascii_case(table_name)
            })
            .cloned()
            .collect()
    }

    /// Returns all active B-Tree root page numbers (`[1, tables..., indexes...]`) for `PRAGMA integrity_check`.
    pub fn all_btree_roots(&self) -> Vec<Pgno> {
        let mut roots = vec![1];
        for t in &self.tables {
            if t.root_pgno > 1 {
                roots.push(t.root_pgno);
            }
        }
        for idx in &self.indexes {
            if idx.root_pgno > 1 {
                roots.push(idx.root_pgno);
            }
        }
        roots
    }

    /// Re-binds all custom collation comparators on tables and indexes in this schema against `collations`.
    pub fn rebind_collations(&mut self, collations: &CollationRegistry) {
        let has_custom = collations.get_custom("BINARY").is_some() || self.tables.iter().any(|t| {
            t.without_rowid_pk_cols
                .iter()
                .any(|ic| ic.sort_order.custom_collation.is_some())
        }) || self.indexes.iter().any(|idx| {
            idx.columns
                .iter()
                .any(|ic| ic.sort_order.custom_collation.is_some())
                || idx
                    .trailing_pk_cols
                    .iter()
                    .any(|ic| ic.sort_order.custom_collation.is_some())
        });
        if !has_custom {
            return;
        }
        let data = Arc::make_mut(&mut self.0);
        for tbl in &mut data.tables {
            rebind_table_collations(tbl, collations);
        }
        for idx in &mut data.indexes {
            rebind_index_collations(idx, collations);
        }
    }

    /// Ensures `self` matches the on-disk `schema_cookie` and page presence inside an active read/write transaction.
    pub fn ensure_fresh_in_tx(&mut self, btree: &mut Btree) -> Result<()> {
        let has_pages = btree.pager().page_count() > 0;
        let cur_cookie = btree.pager().header().schema_cookie;
        if !self.loaded || self.had_pages != has_pages || self.schema_cookie != cur_cookie {
            *self = Self::load(btree)?;
        }
        Ok(())
    }

    /// Ensures `self` matches the on-disk `schema_cookie` and page presence inside an active
    /// read/write transaction, validating permanent-view `SchemaFixer` constraints against `db_schema_name`.
    pub fn ensure_fresh_in_tx_for_schema(
        &mut self,
        btree: &mut Btree,
        db_schema_name: &str,
    ) -> Result<()> {
        let has_pages = btree.pager().page_count() > 0;
        let cur_cookie = btree.pager().header().schema_cookie;
        if !self.loaded || self.had_pages != has_pages || self.schema_cookie != cur_cookie {
            *self = Self::load_for_schema(btree, Some(db_schema_name))?;
        }
        Ok(())
    }

    /// Loads the schema catalog from Page 1 (`sqlite_schema`).
    pub fn load(btree: &mut Btree) -> Result<Self> {
        Self::load_for_schema(btree, None)
    }

    /// CREATE INDEX's OP_ParseSchema selects the catalog rows by name and type
    /// using the active BINARY collation and visits them in rowid order.
    pub(crate) fn reparse_created_index(
        &mut self,
        btree: &mut Btree,
        created_rowid: i64,
        created_name: &str,
        binary: &CustomCollation,
    ) -> Result<()> {
        let encoding = btree.encoding();
        let mut created = None;
        let mut parse_error = None;
        for (rowid, record) in scan_table_incremental(btree, 1)? {
            let columns = decode_record_with_encoding(&record, encoding)?;
            let Some(name) = columns.get(1).and_then(Value::as_str) else { continue };
            if !(binary.comparator)(name, created_name)?.is_eq() {
                continue;
            }
            let Some(kind) = columns.first().and_then(Value::as_str) else { continue };
            if !(binary.comparator)(kind, "index")?.is_eq() {
                continue;
            }
            let root = columns.get(3).and_then(Value::as_i64)
                .and_then(|value| Pgno::try_from(value).ok());
            let sql = columns.get(4).and_then(Value::as_str).filter(|text| !text.is_empty());
            if rowid == created_rowid
                && let (Some(root), Some(sql)) = (root, sql)
                && let Some(table) = columns.get(2).and_then(Value::as_str)
                    .and_then(|name| self.tables.iter().find(|table| table.name.eq_ignore_ascii_case(name)))
                && let Ok((Some(Stmt::CreateIndex(index)), tail)) = parse_one(sql)
                && tail.trim().is_empty()
            {
                let mut index = build_index_schema_from_ast(&index, table, root)?;
                index.schema_rowid = rowid;
                index.name = name.to_owned();
                index.raw_sql = Some(sql.to_owned());
                created = Some(index);
                continue;
            }
            if kind == "index" && sql.is_none()
                && self.find_index(name).is_some_and(|index| Some(index.root_pgno) == root)
            {
                // Initialization only reattaches the root of a selected autoindex.
                continue;
            }
            let message = if rowid == created_rowid {
                format!("malformed database schema ({name})")
            } else {
                format!("malformed database schema ({name}) - {kind} {name} already exists")
            };
            parse_error.get_or_insert_with(|| SqliteError::corrupt(message));
        }
        if let Some(error) = parse_error {
            return Err(error);
        }
        let index = created.ok_or_else(|| SqliteError::corrupt("database disk image is malformed"))?;
        self.indexes.push(index);
        self.schema_cookie = btree.pager().header().schema_cookie;
        let _ = self.reload_stat1(btree);
        Ok(())
    }

    /// Loads the schema catalog from Page 1 (`sqlite_schema`), validating views against
    /// `db_schema_name` (`sqlite3InitOne` / `sqlite3FixInit` parity).
    pub fn load_for_schema(btree: &mut Btree, db_schema_name: Option<&str>) -> Result<Self> {
        let need_read_tx = btree.transaction_state() == sqliters_pager::TransactionState::Open;
        if need_read_tx {
            btree.begin_read()?;
        }
        // `sqlite3InitOne`: the cache size of the database is settled when its schema is
        // first read (the header's default cache size, or the build default).
        btree.init_schema_cache_size();
        // (Ticket #2804: reading the main schema in file format 4 or later clears
        // SQLITE_LegacyFileFmt, so that VACUUM does not downgrade the database)
        if db_schema_name.is_some_and(|n| n.eq_ignore_ascii_case("main"))
            && btree.pager().header().schema_format >= 4
        {
            btree.pager_mut().set_legacy_file_format(false);
        }

        let honor_desc = index_honors_desc(btree);
        let res = with_index_desc_rule(honor_desc, || if btree.pager().page_count() == 0 {
            Ok(Self::from_data(SchemaData {
                tables: Vec::new(),
                virtual_tables: Vec::new(),
                indexes: Vec::new(),
                views: Vec::new(),
                triggers: Vec::new(),
                schema_cookie: btree.pager().header().schema_cookie,
                loaded: true,
                had_pages: false,
                stat1_rows: Vec::new(),
                c_collation_entries: Vec::new(),
            }))
        } else {
            Self::load_inner(btree, db_schema_name)
        });

        if need_read_tx {
            let _ = btree.end_read_if_unused();
        }
        res
    }

    /// OP_ParseSchema of a CREATE TABLE (`tbl_name='%q' AND type!='trigger'`): the table
    /// and its automatic indexes are read from their rows into this schema, which otherwise
    /// stays as it is (an imposter table, the loaded statistics). `Ok(false)` when the rows
    /// are not just a CREATE TABLE and its automatic indexes: the caller then reads the
    /// whole schema.
    pub fn parse_created_table(&mut self, btree: &mut Btree, tbl_name: &str) -> Result<bool> {
        let enc = btree.encoding();
        let mut table_row: Option<(i64, String, Pgno, String)> = None;
        let mut auto_rows: Vec<(i64, String, Pgno)> = Vec::new();
        for (rowid, payload) in scan_table_incremental(btree, 1)? {
            let cols = decode_record_with_encoding(&payload, enc)?;
            let text = |i: usize| match cols.get(i) {
                Some(Value::Text(t)) => Some(t.as_str()),
                _ => None,
            };
            if text(2) != Some(tbl_name) || text(0) == Some("trigger") {
                continue;
            }
            let (Some(name), Some(Value::Integer(root))) = (text(1), cols.get(3)) else {
                return Ok(false);
            };
            let Ok(root) = Pgno::try_from(*root) else { return Ok(false) };
            match (text(0), cols.get(4)) {
                (Some("table"), Some(Value::Text(sql))) if table_row.is_none() => {
                    table_row = Some((rowid, name.to_owned(), root, sql.clone()));
                }
                (Some("index"), None | Some(Value::Null)) => auto_rows.push((rowid, name.to_owned(), root)),
                _ => return Ok(false),
            }
        }
        let Some((rowid, name, rootpage, sql_text)) = table_row else { return Ok(false) };
        if name != tbl_name || self.find_user_table(&name).is_some() {
            return Ok(false);
        }
        let Ok((Some(Stmt::CreateTable(ct)), tail_len)) = schema_parse_one(&sql_text) else {
            return Ok(false);
        };
        if !sql_text[sql_text.len() - tail_len..].trim().is_empty() || ct.name.schema.is_some() || ct.name.name != name {
            return Ok(false);
        }
        let honor_desc = index_honors_desc(btree);
        let Ok((mut tbl, autos)) = with_index_desc_rule(honor_desc, || build_table_schema_from_ast(&ct, rootpage)) else {
            return Ok(false);
        };
        let mut new_indexes = Vec::with_capacity(auto_rows.len());
        for (idx_rowid, idx_name, idx_root) in auto_rows {
            let Some(auto) = autos.iter().find(|a| a.name.eq_ignore_ascii_case(&idx_name)) else {
                return Ok(false);
            };
            new_indexes.push(IndexSchema {
                schema_rowid: idx_rowid,
                name: idx_name,
                table_name: name.clone(),
                root_pgno: idx_root,
                unique: auto.unique,
                conflict: auto.conflict,
                columns: auto.columns.clone(),
                where_clause: None,
                is_autoindex: true,
                origin: auto.origin,
                raw_sql: None,
                table_without_rowid: tbl.without_rowid,
                trailing_pk_cols: auto.trailing_pk_cols.clone(),
                stat1: None,
            });
        }
        for col in &ct.columns {
            for constraint in &col.constraints {
                if let ColumnConstraint::Collate(c) = constraint {
                    self.c_collation_entries.push(c.clone());
                }
            }
        }
        tbl.schema_rowid = rowid;
        tbl.name = name;
        tbl.raw_sql = sql_text;
        self.tables.push(tbl);
        self.indexes.extend(new_indexes);
        // (what a full load of the schema records: the cookie, and that the file has pages -
        // a first table may have been created in an empty database)
        self.schema_cookie = btree.pager().header().schema_cookie;
        self.had_pages = btree.pager().page_count() > 0;
        self.loaded = true;
        Ok(true)
    }

    fn load_inner(btree: &mut Btree, db_schema_name: Option<&str>) -> Result<Self> {
        // sqlite3InitOne() first builds the schema table from its CREATE statement, which
        // sqlite3RunParser() rejects above SQLITE_LIMIT_SQL_LENGTH
        if SCHEMA_TABLE_SQL.len() as i64 > i64::from(schema_sql_length_limit()) {
            let tab = if db_schema_name.is_some_and(|n| n.eq_ignore_ascii_case("temp")) {
                "sqlite_temp_master"
            } else {
                "sqlite_master"
            };
            return Err(SqliteError::corrupt(format!(
                "malformed database schema ({tab}) - string or blob too big"
            )));
        }
        let format = btree.pager().header().schema_format as u8;
        if i32::from(format) > sqliters_codegen::consts::SQLITE_MAX_FILE_FORMAT {
            return Err(SqliteError::new(ErrorCode::Error, "unsupported file format"));
        }
        let enc = btree.encoding();
        let writable_schema = btree.writable_schema();
        let raw_rows = scan_table_incremental(btree, 1)?;
        let mut tables = Vec::new();
        let mut c_collation_entries = Vec::new();
        let mut virtual_tables = Vec::new();
        let mut views = Vec::new();
        let mut pending_auto_by_table: Vec<(String, Vec<PendingAutoIndex>)> = Vec::new();
        let mut raw_index_rows: Vec<(i64, String, String, Pgno, Option<String>, Option<ParsedRow>)> =
            Vec::new();
        let mut raw_trigger_rows: Vec<(i64, String, String, Option<String>, Option<ParsedRow>)> =
            Vec::new();

        let corrupt_schema_ddl_err =
            |obj_name: &str, sql_text: &str, parse_err: Option<&str>| -> SqliteError {
                let disp = if obj_name.is_empty() { "?" } else { obj_name };
                let trimmed = sql_text.trim_start();
                if trimmed.len() >= 2
                    && trimmed.as_bytes()[..2].eq_ignore_ascii_case(b"cr")
                    && let Some(extra) = parse_err.filter(|s| !s.is_empty())
                {
                    SqliteError::corrupt(format!("malformed database schema ({disp}) - {extra}"))
                } else {
                    SqliteError::corrupt(format!("malformed database schema ({disp})"))
                }
            };

        // (table, index, tnum) of the indexes linked to their tables so far, for
        // sqlite3IndexHasDuplicateRootPage(): an automatic index has tnum 0 until its row
        // is read, except the PRIMARY KEY of a WITHOUT ROWID table (the table's root).
        let mut linked_index_roots = LinkedIndexRoots::default();
        // (ASCII-case-folded names of the automatic indexes the tables so far imply, and the
        // first explicit index row of each name: lookups that stay linear in the schema size)
        let mut auto_index_names: HashSet<String> = HashSet::new();
        let mut explicit_index_pos: HashMap<String, usize> = HashMap::new();

        for (rowid, payload) in raw_rows {
            let cols = decode_record_with_encoding(&payload, enc)?;
            // sqlite3InitCallback (prepare.c:114): the SQL query supplies
            // NULL for a missing rootpage, and a NULL rootpage is a corrupt
            // schema row even when every record column is absent.
            if cols.get(3).is_none_or(|v| matches!(v, Value::Null)) {
                if writable_schema { continue; }
                let name = cols.get(1).and_then(Value::as_str).unwrap_or("?");
                return Err(SqliteError::corrupt(format!("malformed database schema ({name})")));
            }
            // (the callback reads argv[] as text: a BLOB is its bytes)
            let col_text = |v: &Value| match v {
                Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
                other => other.as_str().unwrap_or("").to_owned(),
            };
            let obj_type_text = col_text(&cols[0]);
            let obj_type = obj_type_text.as_str();
            let name = col_text(&cols[1]);
            let tbl_name = col_text(&cols[2]);
            // sqlite3InitCallback reads the root page from the text of the column
            // (`sqlite3GetUInt32(argv[3], ..)`), so a root page stored as TEXT still counts.
            let rootpage = match &cols[3] {
                Value::Text(t) => t.trim().parse::<u32>().unwrap_or(0),
                other => other.as_i64().unwrap_or(0) as Pgno,
            };
            // (the callback reads the column as text: a BLOB is its bytes)
            let sql_opt = match cols.get(4) {
                Some(Value::Text(t)) => Some(t.clone()),
                Some(Value::Blob(b)) => Some(String::from_utf8_lossy(b).into_owned()),
                _ => None,
            };
            // sqlite3GetUInt32(argv[3]): decimal digits only
            let root_valid = match &cols[3] {
                Value::Integer(i) => u32::try_from(*i).is_ok(),
                Value::Text(t) => t.bytes().all(|b| b.is_ascii_digit()) && t.parse::<u64>().map_or(t.is_empty(), |v| v <= u64::from(u32::MAX)),
                _ => false,
            };
            let max_page = btree.pager().page_count();
            let disp = if name.is_empty() { "?".to_owned() } else { name.clone() };
            let corrupt = |extra: Option<&str>| match extra {
                Some(x) if !x.is_empty() => {
                    SqliteError::corrupt(format!("malformed database schema ({disp}) - {x}"))
                }
                _ => SqliteError::corrupt(format!("malformed database schema ({disp})")),
            };

            // sqlite3InitCallback (prepare.c): a row whose sql begins with "CR" is parsed and
            // builds the object its statement names; sqlite3CheckObjectName then requires the
            // row's type, name and tbl_name to be the object's (unless writable_schema). Any
            // other row must have a name and an empty sql: it gives the root page of an
            // automatic index that a table before it has created ("orphan index" if none).
            let is_create = sql_opt
                .as_deref()
                .is_some_and(|s| s.len() >= 2 && s.as_bytes()[..2].eq_ignore_ascii_case(b"cr"));
            let mut pre_parsed: Option<ParsedRow> = None;
            let mut kind = obj_type.to_ascii_lowercase();
            if is_create {
                if (!root_valid || (rootpage > max_page && max_page > 0)) && extra_schema_checks() {
                    if !writable_schema {
                        return Err(corrupt(Some("invalid rootpage")));
                    }
                }
                let sql_text = sql_opt.as_deref().unwrap_or("");
                // sqlite3RunParser(): the statement is longer than SQLITE_LIMIT_SQL_LENGTH
                if sql_text.len() as i64 > i64::from(schema_sql_length_limit()) {
                    return Err(corrupt(Some("string or blob too big")));
                }
                // (a statement ended by ';' must be the last thing in the column: zEnd[0])
                let parsed = schema_parse_one(sql_text).map(|(st, tail_len)| {
                    let tail = &sql_text[sql_text.len() - tail_len..];
                    let consumed = &sql_text[..sql_text.len() - tail.len()];
                    let tail_ok = if consumed.trim_end().ends_with(';') {
                        tail.is_empty()
                    } else {
                        tail.trim().is_empty()
                    };
                    (st, tail_ok)
                });
                let identity = match &parsed {
                    Ok((Some(st), _)) => created_object_identity(st),
                    _ => None,
                };
                let Some((obj_kind, obj_name, obj_tbl, qualified)) = identity else {
                    // a statement that does not parse, or that is no CREATE of a table, index,
                    // view or trigger
                    if writable_schema {
                        continue;
                    }
                    let extra = match &parsed {
                        Err(e) => Some(e.message.clone()),
                        _ => None,
                    };
                    return Err(corrupt_schema_ddl_err(&name, sql_text, extra.as_deref()));
                };
                if !writable_schema {
                    // sqlite3TwoPartName: no schema prefix while the schema is read
                    if qualified {
                        return Err(corrupt(Some("corrupt database")));
                    }
                    // sqlite3CreateIndex / sqlite3BeginTrigger look the table up first
                    if !is_temp_schema_name(db_schema_name)
                        && matches!(obj_kind, "index" | "trigger")
                    {
                        let is_table = tables.iter().any(|t: &TableSchema| t.name.eq_ignore_ascii_case(obj_tbl));
                        let is_view = views.iter().any(|v: &ViewSchema| v.name.eq_ignore_ascii_case(obj_tbl));
                        let is_vtab = virtual_tables
                            .iter()
                            .any(|v: &VirtualTableDef| v.name.eq_ignore_ascii_case(obj_tbl));
                        let sname = db_schema_name.unwrap_or("main");
                        let missing = format!("no such table: {sname}.{obj_tbl}");
                        let problem = match obj_kind {
                            "index" if is_view => Some("views may not be indexed".to_owned()),
                            "index" if is_vtab => {
                                Some("virtual tables may not be indexed".to_owned())
                            }
                            "trigger" if is_vtab => {
                                Some("cannot create triggers on virtual tables".to_owned())
                            }
                            _ if !is_table && !is_view && !is_vtab => Some(missing),
                            _ => None,
                        };
                        if let Some(problem) = problem {
                            return Err(corrupt(Some(&problem)));
                        }
                    }
                    if !obj_kind.eq_ignore_ascii_case(obj_type)
                        || !obj_name.eq_ignore_ascii_case(&name)
                        || !obj_tbl.eq_ignore_ascii_case(&tbl_name)
                    {
                        return Err(corrupt(None));
                    }
                    if matches!(&parsed, Ok((_, false))) {
                        return Err(corrupt(None));
                    }
                }
                kind = obj_kind.to_owned();
                // (with writable_schema the statement is used whatever follows it)
                pre_parsed = Some(parsed.map(|(st, _)| (st, true)));
            } else {
                let name_missing = matches!(cols.get(1), None | Some(Value::Null));
                let sql_given = match cols.get(4) {
                    None | Some(Value::Null) => false,
                    Some(Value::Text(t)) => !t.is_empty(),
                    Some(Value::Blob(b)) => !b.is_empty(),
                    Some(_) => true,
                };
                if name_missing || sql_given {
                    if writable_schema {
                        continue;
                    }
                    return Err(corrupt(None));
                }
                let auto_known = auto_index_names.contains(&name.to_ascii_lowercase());
                let explicit = explicit_index_pos
                    .get(&name.to_ascii_lowercase())
                    .copied()
                    .and_then(|pos| raw_index_rows.get_mut(pos));
                if !auto_known && explicit.is_none() {
                    if writable_schema {
                        continue;
                    }
                    return Err(corrupt(Some("orphan index")));
                }
                // The row gives the index its root page (pIndex->tnum), checked after.
                if let Some(entry) = explicit
                    && root_valid
                {
                    entry.3 = rootpage;
                }
                let duplicate = linked_index_roots.has_duplicate_root(&tbl_name, &name, rootpage);
                if (!root_valid || rootpage < 2 || rootpage > max_page || duplicate)
                    && !writable_schema
                    && extra_schema_checks()
                {
                    return Err(corrupt(Some("invalid rootpage")));
                }
                linked_index_roots.set_root(&tbl_name, &name, rootpage);
            }

            match kind.as_str() {
                "table" => {
                    if let Some(sql_text) = sql_opt {
                        match take_parsed(&mut pre_parsed, &sql_text) {
                            Ok((Some(Stmt::CreateTable(ct)), true)) => {
                                for col in &ct.columns {
                                    for constraint in &col.constraints {
                                        if let ColumnConstraint::Collate(name) = constraint {
                                            c_collation_entries.push(name.clone());
                                        }
                                    }
                                }
                                // sqlite3InitCallback: an error of the statement is
                                // corruptSchema(..., sqlite3_errmsg(db)); with writable_schema
                                // (SQLITE_NoSchemaError) the object is left out and the schema
                                // still loads
                                let (mut tbl, autos) = match build_table_schema_from_ast(&ct, rootpage) {
                                    Ok(built) => built,
                                    Err(_) if writable_schema => continue,
                                    Err(e) if e.code == ErrorCode::Error => {
                                        return Err(corrupt_schema_ddl_err(
                                            &name,
                                            &sql_text,
                                            Some(&e.message),
                                        ));
                                    }
                                    Err(e) => return Err(e),
                                };
                                tbl.schema_rowid = rowid;
                                tbl.name = name.clone();
                                tbl.raw_sql = sql_text;
                                for auto in &autos {
                                    let tnum = if tbl.without_rowid && auto.origin == "pk" { rootpage } else { 0 };
                                    linked_index_roots.push(&name, &auto.name, tnum);
                                    auto_index_names.insert(auto.name.to_ascii_lowercase());
                                }
                                pending_auto_by_table.push((name, autos));
                                tables.push(tbl);
                            }
                            Ok((
                                Some(Stmt::CreateVirtualTable {
                                    module_name, args, ..
                                }),
                                true,
                            )) => {
                                virtual_tables.push(VirtualTableDef {
                                    schema_rowid: rowid,
                                    name,
                                    module_name,
                                    args,
                                    sql: sql_text,
                                });
                            }
                            Ok((Some(_), _)) => {
                                return Err(SqliteError::corrupt(
                                    "database disk image is malformed",
                                ));
                            }
                            Ok((None, _)) => {
                                return Err(corrupt_schema_ddl_err(&name, &sql_text, None));
                            }
                            Err(e) => {
                                return Err(corrupt_schema_ddl_err(
                                    &name,
                                    &sql_text,
                                    Some(&e.message),
                                ));
                            }
                        }
                    }
                }
                "index" => {
                    // sqlite3CreateIndex() while db->init.busy: pIndex->tnum = newTnum, and a
                    // root page another index of the table has is "invalid rootpage"
                    if sql_opt.is_some() {
                        if linked_index_roots.has_duplicate_root(&tbl_name, &name, rootpage) {
                            if writable_schema {
                                continue;
                            }
                            return Err(corrupt(Some("invalid rootpage")));
                        }
                        linked_index_roots.push(&tbl_name, &name, rootpage);
                        explicit_index_pos.entry(name.to_ascii_lowercase()).or_insert(raw_index_rows.len());
                    }
                    raw_index_rows.push((rowid, name, tbl_name, rootpage, sql_opt, pre_parsed));
                }
                "view" => {
                    if let Some(sql_text) = sql_opt {
                        let parsed = take_parsed(&mut pre_parsed, &sql_text);
                        let cv = match parsed {
                            Ok((Some(Stmt::CreateView(cv)), true)) => cv,
                            Err(e) => {
                                if writable_schema {
                                    continue;
                                }
                                return Err(corrupt_schema_ddl_err(
                                    &name,
                                    &sql_text,
                                    Some(&e.message),
                                ));
                            }
                            _ => {
                                if writable_schema {
                                    continue;
                                }
                                return Err(corrupt_schema_ddl_err(&name, &sql_text, None));
                            }
                        };
                        if let Err(e) = validate_view_no_parameters(&cv.query) {
                            if writable_schema {
                                continue;
                            }
                            return Err(SqliteError::corrupt(format!(
                                "malformed database schema ({name}) - {}",
                                e.message
                            )));
                        }
                        let mut fixed_select = *cv.query;
                        if let Some(sname) = db_schema_name
                            && !sname.eq_ignore_ascii_case("temp")
                        {
                            match fix_permanent_view_select(&name, sname, &fixed_select) {
                                Ok(sel) => fixed_select = sel,
                                Err(e) => {
                                    if writable_schema {
                                        continue;
                                    }
                                    return Err(SqliteError::corrupt(format!(
                                        "malformed database schema ({name}) - {}",
                                        e.message
                                    )));
                                }
                            }
                        }
                        views.push(ViewSchema {
                            schema_rowid: rowid,
                            name,
                            columns: cv.columns,
                            select: fixed_select,
                            raw_sql: sql_text,
                        });
                    }
                }
                "trigger" => {
                    raw_trigger_rows.push((rowid, name, tbl_name, sql_opt, pre_parsed));
                }
                // (a CREATE statement of another kind, or one that does not parse, in a row
                // of an unknown type)
                _ if is_create && !writable_schema => {
                    let sql_text = sql_opt.as_deref().unwrap_or("");
                    let extra = match &pre_parsed {
                        Some(Err(e)) => Some(e.message.clone()),
                        _ => None,
                    };
                    return Err(corrupt_schema_ddl_err(&name, sql_text, extra.as_deref()));
                }
                _ => {}
            }
        }

        let is_temp_schema = db_schema_name.is_some_and(|s| s.eq_ignore_ascii_case("temp"));
        let mut triggers: Vec<TriggerSchema> = Vec::new();
        for (rowid, trig_name, tbl_name_col, sql_opt, mut pre_parsed) in raw_trigger_rows {
            let Some(sql_text) = sql_opt else {
                continue;
            };
            let mut ct = match take_parsed(&mut pre_parsed, &sql_text) {
                Ok((Some(Stmt::CreateTrigger(ct)), true)) => ct,
                Err(e) => {
                    if writable_schema {
                        continue;
                    }
                    return Err(corrupt_schema_ddl_err(
                        &trig_name,
                        &sql_text,
                        Some(&e.message),
                    ));
                }
                _ => {
                    if writable_schema {
                        continue;
                    }
                    return Err(corrupt_schema_ddl_err(&trig_name, &sql_text, None));
                }
            };

            // `fixExprCb` (`attach.c:484-485`): bound variables in stored catalog triggers become `NULL`.
            replace_bind_params_with_null_in_trigger(&mut ct.when_clause, &mut ct.body);

            if let Err(e) = validate_trigger_body_dml_targets(&ct.body, is_temp_schema) {
                if writable_schema {
                    continue;
                }
                return Err(SqliteError::corrupt(format!(
                    "malformed database schema ({trig_name}) - {}",
                    e.message
                )));
            }

            if !writable_schema && is_reserved_trigger_or_system_name(&trig_name) {
                return Err(SqliteError::corrupt(format!(
                    "malformed database schema ({trig_name}) - object name reserved for internal use: {trig_name}"
                )));
            }

            if triggers
                .iter()
                .any(|t| t.is_active() && t.name.eq_ignore_ascii_case(&trig_name))
            {
                if writable_schema {
                    continue;
                }
                return Err(SqliteError::corrupt(format!(
                    "malformed database schema ({trig_name}) - trigger {} already exists",
                    ct.name_token_text
                )));
            }

            if !is_temp_schema {
                // `trigger.c:155-160`: ignore any schema prefix on `ON <schema>.<table>` when loading a permanent trigger.
                ct.on_table.schema = None;
                let sname_disp = db_schema_name.unwrap_or("main");
                let target_is_table = tables
                    .iter()
                    .any(|t| t.name.eq_ignore_ascii_case(&ct.on_table.name));
                let target_is_view = !target_is_table
                    && views
                        .iter()
                        .any(|v| v.name.eq_ignore_ascii_case(&ct.on_table.name));
                if !target_is_table && !target_is_view {
                    if writable_schema {
                        continue;
                    }
                    return Err(SqliteError::corrupt(format!(
                        "malformed database schema ({trig_name}) - no such table: {sname_disp}.{}",
                        ct.on_table.name
                    )));
                }
                if is_reserved_trigger_or_system_name(&ct.on_table.name) {
                    if writable_schema {
                        continue;
                    }
                    return Err(SqliteError::corrupt(format!(
                        "malformed database schema ({trig_name}) - cannot create trigger on system table"
                    )));
                }
                if target_is_view && ct.timing != TriggerTiming::InsteadOf {
                    if writable_schema {
                        continue;
                    }
                    let tm_str = if ct.timing == TriggerTiming::Before {
                        "BEFORE"
                    } else {
                        "AFTER"
                    };
                    return Err(SqliteError::corrupt(format!(
                        "malformed database schema ({trig_name}) - cannot create {tm_str} trigger on view: {}",
                        ct.on_table.name
                    )));
                }
                if target_is_table && ct.timing == TriggerTiming::InsteadOf {
                    if writable_schema {
                        continue;
                    }
                    return Err(SqliteError::corrupt(format!(
                        "malformed database schema ({trig_name}) - cannot create INSTEAD OF trigger on table: {}",
                        ct.on_table.name
                    )));
                }

                let (fixed_when, fixed_body) = if let Some(sname) = db_schema_name {
                    match fix_permanent_trigger(
                        &trig_name,
                        sname,
                        ct.when_clause.as_ref(),
                        &ct.body,
                    ) {
                        Ok(pair) => pair,
                        Err(e) => {
                            if writable_schema {
                                continue;
                            }
                            return Err(SqliteError::corrupt(format!(
                                "malformed database schema ({trig_name}) - {}",
                                e.message
                            )));
                        }
                    }
                } else {
                    (ct.when_clause, ct.body)
                };

                let effective_tbl = if tbl_name_col.is_empty() {
                    ct.on_table.name
                } else {
                    tbl_name_col
                };
                triggers.push(TriggerSchema {
                    schema_rowid: rowid,
                    name: trig_name,
                    tbl_name: effective_tbl,
                    on_table_schema: None,
                    target_schema_instance_id: None,
                    detached_to_temp: false,
                    is_orphan: false,
                    timing: ct.timing,
                    event: ct.event,
                    when_clause: fixed_when,
                    body: fixed_body,
                    step_spans: ct.step_spans,
                    raw_sql: sql_text,
                });
            } else {
                // `TEMP` trigger: target table/view may reside in `temp`, `main`, or an `attached` DB
                // (or may have been dropped by another connection -> `orphanTrigger`).
                let effective_tbl = if tbl_name_col.is_empty() {
                    ct.on_table.name
                } else {
                    tbl_name_col
                };
                triggers.push(TriggerSchema {
                    schema_rowid: rowid,
                    name: trig_name,
                    tbl_name: effective_tbl,
                    on_table_schema: ct.on_table.schema,
                    target_schema_instance_id: None,
                    detached_to_temp: false,
                    is_orphan: false,
                    timing: ct.timing,
                    event: ct.event,
                    when_clause: ct.when_clause,
                    body: ct.body,
                    step_spans: ct.step_spans,
                    raw_sql: sql_text,
                });
            }
        }

        let mut indexes = Vec::new();
        // (the first table and the first automatic-index list of each ASCII-case-folded name,
        // and the names of the indexes built so far)
        let mut table_pos: HashMap<String, usize> = HashMap::new();
        for (i, t) in tables.iter().enumerate() {
            table_pos.entry(t.name.to_ascii_lowercase()).or_insert(i);
        }
        let mut pending_pos: HashMap<String, usize> = HashMap::new();
        for (i, (tn, _)) in pending_auto_by_table.iter().enumerate() {
            pending_pos.entry(tn.to_ascii_lowercase()).or_insert(i);
        }
        let mut index_names: HashSet<String> = HashSet::new();
        for (rowid, idx_name, tbl_name, rootpage, sql_opt, mut pre_parsed) in raw_index_rows {
            // (sqlite3CreateIndex builds the index on the table its statement names)
            let target = match &pre_parsed {
                Some(Ok((Some(Stmt::CreateIndex(ci)), _))) => ci.table_name.clone(),
                _ => tbl_name.clone(),
            };
            let Some(tbl) = table_pos.get(&target.to_ascii_lowercase()).map(|&i| &tables[i]) else {
                continue;
            };

            if let Some(sql_text) = sql_opt {
                let ci = match take_parsed(&mut pre_parsed, &sql_text) {
                    Ok((Some(Stmt::CreateIndex(ci)), true)) => ci,
                    Err(e) => {
                        return Err(corrupt_schema_ddl_err(
                            &idx_name,
                            &sql_text,
                            Some(&e.message),
                        ));
                    }
                    _ => {
                        return Err(corrupt_schema_ddl_err(&idx_name, &sql_text, None));
                    }
                };
                // sqlite3CreateIndex(): sqlite3FindIndex() runs while the schema is read too
                if index_names.contains(&idx_name.to_ascii_lowercase()) {
                    return Err(SqliteError::corrupt(format!(
                        "malformed database schema ({idx_name}) - index {idx_name} already exists"
                    )));
                }
                let mut idx = build_index_schema_from_ast(&ci, tbl, rootpage)?;
                idx.schema_rowid = rowid;
                index_names.insert(idx_name.to_ascii_lowercase());
                idx.name = idx_name;
                idx.raw_sql = Some(sql_text);
                indexes.push(idx);
            } else {
                // SQLite internal autoindex (`sql IS NULL`): match against inline constraints of `tbl_name`
                if let Some((_, autos)) = pending_pos
                    .get(&tbl_name.to_ascii_lowercase())
                    .map(|&i| &pending_auto_by_table[i])
                    && let Some(auto) = autos
                        .iter()
                        .find(|a| a.name.eq_ignore_ascii_case(&idx_name))
                {
                    index_names.insert(idx_name.to_ascii_lowercase());
                    indexes.push(IndexSchema {
                        schema_rowid: rowid,
                        name: idx_name,
                        table_name: tbl.name.clone(),
                        root_pgno: rootpage,
                        unique: auto.unique,
                        conflict: auto.conflict,
                        columns: auto.columns.clone(),
                        where_clause: None,
                        is_autoindex: true,
                        origin: auto.origin,
                        raw_sql: None,
                        table_without_rowid: tbl.without_rowid,
                        trailing_pk_cols: auto.trailing_pk_cols.clone(),
                        stat1: None,
                    });
                }
            }
        }

        let mut schema = Self::from_data(SchemaData {
            tables,
            virtual_tables,
            indexes,
            views,
            triggers,
            schema_cookie: btree.pager().header().schema_cookie,
            loaded: true,
            had_pages: true,
            stat1_rows: Vec::new(),
            c_collation_entries,
        });
        let _ = schema.reload_stat1(btree);
        Ok(schema)
    }

    /// Reloads `sqlite_stat1` statistics from disk into `self.tables` and `self.indexes`
    /// (`sqlite3AnalysisLoad` / `analysisLoader` in `sqlite/src/analyze.c:1593-1701`).
    pub fn reload_stat1(&mut self, btree: &mut Btree) -> Result<()> {
        let stat_tbl_opt = self
            .tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case("sqlite_stat1"))
            .cloned();
        let any_had_stat1 = self
            .tables
            .iter()
            .any(|t| t.stat1.has_stat1 || t.without_rowid_pk_stat1.is_some())
            || self.indexes.iter().any(|i| i.stat1.is_some());
        if stat_tbl_opt.is_none() && !any_had_stat1 {
            return Ok(());
        }

        let data = Arc::make_mut(&mut self.0);
        data.stat1_rows.clear();
        for tbl in &mut data.tables {
            tbl.stat1 = TableStat1::default();
            tbl.without_rowid_pk_stat1 = None;
        }
        for idx in &mut data.indexes {
            idx.stat1 = None;
        }

        let Some(stat_tbl) = stat_tbl_opt else {
            return Ok(());
        };
        if stat_tbl.root_pgno <= 1 {
            return Ok(());
        }
        let (Some((tbl_ci, _)), Some((idx_ci, _)), Some((stat_ci, _))) = (
            stat_tbl.find_column("tbl"),
            stat_tbl.find_column("idx"),
            stat_tbl.find_column("stat"),
        ) else {
            return Ok(());
        };
        let tbl_slot = stat_tbl.physical_record_slot(tbl_ci);
        let idx_slot = stat_tbl.physical_record_slot(idx_ci);
        let stat_slot = stat_tbl.physical_record_slot(stat_ci);

        let enc = btree.encoding();
        let payloads: Vec<Vec<u8>> = if stat_tbl.without_rowid {
            match btree.scan_index(stat_tbl.root_pgno) {
                Ok(keys) => keys,
                Err(_) => return Ok(()),
            }
        } else {
            match scan_table_incremental(btree, stat_tbl.root_pgno) {
                Ok(rows) => rows.into_iter().map(|(_, p)| p).collect(),
                Err(_) => return Ok(()),
            }
        };

        let mut rows = Vec::with_capacity(payloads.len());
        for payload in payloads {
            let Ok(cols) = decode_record_with_encoding(&payload, enc) else {
                continue;
            };
            let col = |slot: usize| cols.get(slot).cloned().unwrap_or(Value::Null);
            rows.push([col(tbl_slot), col(idx_slot), col(stat_slot)]);
        }
        self.apply_stat1_rows(rows);
        Ok(())
    }

    /// `sqlite3AnalysisLoad` reading "SELECT tbl,idx,stat FROM %Q.sqlite_stat1" itself (a
    /// statement C's generator prepares and the machine runs): `rows` are its rows.
    /// `Ok(false)`: there is no sqlite_stat1 table to read ("if( (pStat1 =
    /// sqlite3FindTable(db, "sqlite_stat1", sInfo.zDatabase)) && IsOrdinaryTable(pStat1) )"),
    /// only the earlier statistics are cleared.
    pub(crate) fn clear_stat1_for_load(&mut self) -> bool {
        let has_stat_tbl = self
            .tables
            .iter()
            .any(|t| t.name.eq_ignore_ascii_case("sqlite_stat1") && t.root_pgno > 1);
        let any_had_stat1 = self
            .tables
            .iter()
            .any(|t| t.stat1.has_stat1 || t.without_rowid_pk_stat1.is_some())
            || self.indexes.iter().any(|i| i.stat1.is_some());
        if !has_stat_tbl && !any_had_stat1 {
            return false;
        }
        let data = Arc::make_mut(&mut self.0);
        data.stat1_rows.clear();
        for tbl in &mut data.tables {
            tbl.stat1 = TableStat1::default();
            tbl.without_rowid_pk_stat1 = None;
        }
        for idx in &mut data.indexes {
            idx.stat1 = None;
        }
        has_stat_tbl
    }

    /// `analysisLoader()` for each row (tbl, idx, stat) of sqlite_stat1.
    pub(crate) fn apply_stat1_rows(&mut self, rows: Vec<[Value; 3]>) {
        let val_to_stat_text = |v: &Value| -> Option<String> {
            match v {
                Value::Null => None,
                Value::Text(s) => Some(s.clone()),
                Value::Integer(i) => Some(i.to_string()),
                Value::Real(f) => Some(Value::Real(*f).to_text_lossy()),
                Value::Blob(b) => Some(String::from_utf8_lossy(b).into_owned()),
            }
        };
        for [tbl_val, idx_val, stat_val] in rows {
            let (tbl_val, idx_val, stat_val) = (&tbl_val, &idx_val, &stat_val);

            let (Some(tbl_str), Some(stat_str)) =
                (val_to_stat_text(tbl_val), val_to_stat_text(stat_val))
            else {
                continue;
            };
            Arc::make_mut(&mut self.0).stat1_rows.push((
                tbl_str.clone(),
                val_to_stat_text(idx_val),
                stat_str.clone(),
            ));
            let Some(tbl_pos) = self
                .tables
                .iter()
                .position(|t| t.name.eq_ignore_ascii_case(&tbl_str))
            else {
                continue;
            };

            let idx_opt = val_to_stat_text(idx_val);
            // `analysisLoader`: `pIndex==0` — the idx column is NULL, or it names no index
            // (`sqlite3FindIndex` fails), or it equals the table name and the table has no
            // PRIMARY KEY index: the row then describes the table itself.
            let idx_opt = idx_opt.filter(|idx_str| {
                if tbl_str.eq_ignore_ascii_case(idx_str) {
                    self.tables[tbl_pos].without_rowid
                        || self
                            .indexes
                            .iter()
                            .any(|ix| ix.table_name.eq_ignore_ascii_case(&tbl_str) && ix.origin == "pk")
                } else {
                    self.indexes.iter().any(|ix| ix.name.eq_ignore_ascii_case(idx_str))
                }
            });
            match idx_opt {
                None => {
                    let decoded = decode_stat1_string(&stat_str, 1);
                    self.tables[tbl_pos].stat1.n_rows = decoded.int_values[0];
                    self.tables[tbl_pos].stat1.n_row_log_est = decoded.row_log_est[0];
                    if let Some(sz) = decoded.sz_idx_row {
                        self.tables[tbl_pos].stat1.sz_tab_row = Some(sz);
                    }
                    self.tables[tbl_pos].stat1.has_stat1 = true;
                }
                Some(idx_str) => {
                    if tbl_str.eq_ignore_ascii_case(&idx_str) {
                        if self.tables[tbl_pos].without_rowid {
                            let n_out = self.tables[tbl_pos].without_rowid_pk_cols.len() + 1;
                            let decoded = decode_stat1_string(&stat_str, n_out);
                            self.tables[tbl_pos].stat1.n_rows = decoded.int_values[0];
                            self.tables[tbl_pos].stat1.n_row_log_est = decoded.row_log_est[0];
                            self.tables[tbl_pos].stat1.has_stat1 = true;
                            self.tables[tbl_pos].without_rowid_pk_stat1 = Some(decoded);
                        } else if let Some(pk_ix_pos) = self.indexes.iter().position(|ix| {
                            ix.table_name.eq_ignore_ascii_case(&tbl_str) && ix.origin == "pk"
                        }) {
                            let n_out = self.indexes[pk_ix_pos].columns.len() + 1;
                            let decoded = decode_stat1_string(&stat_str, n_out);
                            if self.indexes[pk_ix_pos].where_clause.is_none() {
                                self.tables[tbl_pos].stat1.n_rows = decoded.int_values[0];
                                self.tables[tbl_pos].stat1.n_row_log_est = decoded.row_log_est[0];
                                self.tables[tbl_pos].stat1.has_stat1 = true;
                            }
                            self.indexes[pk_ix_pos].stat1 = Some(decoded);
                        }
                    } else if let Some(ix_pos) = self
                        .indexes
                        .iter()
                        .position(|ix| ix.name.eq_ignore_ascii_case(&idx_str))
                    {
                        let n_out = self.indexes[ix_pos].columns.len() + 1;
                        let decoded = decode_stat1_string(&stat_str, n_out);
                        if self.indexes[ix_pos].where_clause.is_none() {
                            self.tables[tbl_pos].stat1.n_rows = decoded.int_values[0];
                            self.tables[tbl_pos].stat1.n_row_log_est = decoded.row_log_est[0];
                            self.tables[tbl_pos].stat1.has_stat1 = true;
                        }
                        self.indexes[ix_pos].stat1 = Some(decoded);
                    }
                }
            }
        }
    }
}

/// Builds a [`TableSchema`] and any inline [`PendingAutoIndex`] definitions from a parsed [`CreateTableStmt`],
/// `sqlite3EndTable()` while SQLITE_TESTCTRL_IMPOSTER sets `db->init.busy`: the table, rooted
/// at `db->init.newTnum`, joins the schema of `db->init.iDb` ("sqlite3HashInsert(
/// &pSchema->tblHash, p->zName, p)"); no b-tree is created and no sqlite_schema row is
/// written. It lasts until the schema is read again.
pub(crate) fn link_imposter_table(schema: &mut Schema, ct: &CreateTableStmt, tnum: u32, imposter: u8) -> Result<()> {
    let (mut tbl, _automatic_indexes) = build_table_schema_from_ast(ct, tnum)?;
    tbl.name = ct.name.name.clone();
    tbl.imposter = imposter;
    // convertToWithoutRowidTable: "Mark every PRIMARY KEY column as NOT NULL (except for
    // imposter tables)"
    if tbl.without_rowid {
        for (col, def) in tbl.columns.iter_mut().zip(&ct.columns) {
            let declared = def
                .constraints
                .iter()
                .any(|c| matches!(c, sqliters_syntax::ColumnConstraint::NotNull { .. }));
            if col.is_primary_key && !declared {
                col.not_null = None;
            }
        }
    }
    schema.tables.push(tbl);
    Ok(())
}

/// matching C SQLite's exact `iPKey` rowid-alias and `sqlite_autoindex_<table>_<N>` rules (`sqlite/src/build.c`).
pub fn build_table_schema_from_ast(
    ct: &CreateTableStmt,
    root_pgno: Pgno,
) -> Result<(TableSchema, Vec<PendingAutoIndex>)> {
    let tbl_name = ct.name.name.as_str();
    let mut columns = Vec::with_capacity(ct.columns.len());
    let mut checks = Vec::new();
    let mut foreign_keys = Vec::new();
    let mut rowid_alias_col: Option<usize> = None;
    let mut rowid_pk_conflict = ConflictAction::Abort;
    let mut autoincrement = false;
    let mut has_pk = false;
    let mut inline_autos: Vec<PendingAutoIndex> = Vec::new();
    let mut deferred_wr_ipk: Option<(ConflictAction, Vec<IndexedColSchema>)> = None;

    for (col_idx, cdef) in ct.columns.iter().enumerate() {
        // Check duplicate column name
        if columns
            .iter()
            .any(|existing: &ColumnSchema| existing.name.eq_ignore_ascii_case(&cdef.name))
        {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("duplicate column name: {}", cdef.name),
            ));
        }

        let affinity = resolve_column_affinity(tbl_name, &cdef.name, &cdef.type_name, ct.strict)?;
        let mut collation = Collation::Binary;
        let mut custom_collation: Option<String> = None;
        let mut collation_spelling: Option<String> = None;
        let mut not_null = None;
        let mut default_expr = None;
        let mut generated = None;
        let mut is_pk = false;
        let mut pk_desc = false;
        let mut pk_conflict = ConflictAction::Abort;
        let mut pk_autoinc = false;
        let mut unique_constraints = Vec::new();

        for cons in &cdef.constraints {
            match cons {
                ColumnConstraint::PrimaryKey {
                    desc,
                    conflict,
                    autoincrement: autoinc,
                } => {
                    if has_pk {
                        return Err(SqliteError::new(
                            ErrorCode::Error,
                            format!("table \"{tbl_name}\" has more than one primary key"),
                        ));
                    }
                    has_pk = true;
                    is_pk = true;
                    pk_desc = *desc;
                    pk_conflict = *conflict;
                    pk_autoinc = *autoinc;
                }
                ColumnConstraint::NotNull { conflict } => {
                    not_null = Some(*conflict);
                }
                ColumnConstraint::Null => {}
                ColumnConstraint::Unique { conflict } => {
                    // (C creates the automatic indexes in the order of the constraints:
                    // a UNIQUE written before the PRIMARY KEY of the column comes first)
                    unique_constraints.push((*conflict, !is_pk));
                }
                ColumnConstraint::Default(expr) => {
                    reject_window_in_ddl_expr(expr)?;
                    default_expr = Some(expr.clone());
                }
                ColumnConstraint::Check {
                    name: cname,
                    expr_sql,
                    expr,
                } => {
                    reject_window_in_ddl_expr(expr)?;
                    checks.push(CheckSchema {
                        label: cname.clone().unwrap_or_else(|| expr_sql.clone()),
                        expr: strip_schema_from_expr(expr),
                    });
                }
                ColumnConstraint::Generated { expr: e, stored: s } => {
                    // (C's schema load does not code the expression: a RAISE() is refused when
                    // a statement codes it - CREATE TABLE's OP_SqlExec - not when the table is
                    // read)
                    reject_window_in_ddl_expr(e)?;
                    generated = Some((e.clone(), *s));
                }
                ColumnConstraint::Collate(cname) => {
                    collation_spelling = Some(cname.clone());
                    if let Some(c) = Collation::from_name(cname) {
                        collation = c;
                        custom_collation = None;
                    } else {
                        collation = Collation::Binary;
                        custom_collation = Some(cname.clone());
                    }
                }
                ColumnConstraint::ForeignKey {
                    ref_table,
                    ref_columns,
                    on_delete,
                    on_update,
                    deferred,
                } => {
                    // sqlite3CreateForeignKey() with no child column list
                    if ref_columns.len() > 1 {
                        return Err(SqliteError::new(
                            ErrorCode::Error,
                            format!(
                                "foreign key on {} should reference only one column of table {ref_table}",
                                cdef.name
                            ),
                        ));
                    }
                    let fk_id = foreign_keys.len();
                    foreign_keys.push(ForeignKeySchema {
                        id: fk_id,
                        from_cols: vec![col_idx],
                        from_col_names: vec![cdef.name.clone()],
                        ref_table: ref_table.clone(),
                        ref_cols: if ref_columns.is_empty() {
                            None
                        } else {
                            Some(ref_columns.clone())
                        },
                        on_delete: *on_delete,
                        on_update: *on_update,
                        deferred: *deferred,
                    });
                }
            }
        }

        let pk_order = usize::from(is_pk);
        columns.push(ColumnSchema {
            name: cdef.name.clone(),
            type_name: canonical_std_type_name(&cdef.type_name),
            affinity,
            collation,
            custom_collation: custom_collation.clone(),
            collation_spelling,
            not_null,
            default_src: if default_expr.is_some() {
                cdef.default_src.clone()
            } else {
                None
            },
            default_expr,
            generated,
            is_primary_key: is_pk,
            is_unique: !unique_constraints.is_empty(),
            pk_order,
        });

        let unique_index = |u_conflict: ConflictAction| {
            (
                u_conflict,
                vec![IndexedColSchema {
                    col_idx: Some(col_idx),
                    expr: None,
                    name: cdef.name.clone(),
                    sort_order: KeySortOrder {
                        desc: false,
                        nulls_last: false,
                        collation,
                        custom_collation: custom_collation.as_deref().map(CustomCollation::unbound),
                    },
                }],
            )
        };
        for &(u_conflict, before_pk) in &unique_constraints {
            if is_pk && before_pk {
                let (c, cols) = unique_index(u_conflict);
                push_inline_autoindex(tbl_name, &mut inline_autos, c, "u", cols)?;
            }
        }
        if is_pk {
            // In SQLite, `col INTEGER PRIMARY KEY` (exact declared type `INTEGER` and not `WITHOUT ROWID` and not `DESC`)
            // aliases the B+Tree rowid (`pTab->iPKey = col_idx`) and does NOT create an autoindex!
            // `sqlite3AddPrimaryKey`: one column whose type is exactly INTEGER, not DESC, is
            // the rowid alias for the parser, which does not know yet whether WITHOUT ROWID
            // follows. For a WITHOUT ROWID table `convertToWithoutRowidTable` creates the
            // PRIMARY KEY index at the end of the statement, after every UNIQUE index.
            let ipk_shape = !pk_desc && cdef.type_name.eq_ignore_ascii_case("INTEGER");
            if !ct.without_rowid && ipk_shape {
                rowid_alias_col = Some(col_idx);
                rowid_pk_conflict = pk_conflict;
                autoincrement = pk_autoinc;
            } else {
                if pk_autoinc {
                    let msg = if ct.without_rowid {
                        "AUTOINCREMENT not allowed on WITHOUT ROWID tables"
                    } else {
                        "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY"
                    };
                    return Err(SqliteError::new(ErrorCode::Error, msg));
                }
                let pk_cols_vec = vec![IndexedColSchema {
                    col_idx: Some(col_idx),
                    expr: None,
                    name: cdef.name.clone(),
                    sort_order: KeySortOrder {
                        desc: pk_desc,
                        nulls_last: pk_desc,
                        collation,
                        custom_collation: custom_collation
                            .as_deref()
                            .map(CustomCollation::unbound),
                    },
                }];
                if ct.without_rowid && ipk_shape {
                    deferred_wr_ipk = Some((pk_conflict, pk_cols_vec));
                } else {
                    push_inline_autoindex(
                        tbl_name,
                        &mut inline_autos,
                        pk_conflict,
                        "pk",
                        pk_cols_vec,
                    )?;
                }
            }
        }

        for &(u_conflict, before_pk) in &unique_constraints {
            if !(is_pk && before_pk) {
                let (c, cols) = unique_index(u_conflict);
                push_inline_autoindex(tbl_name, &mut inline_autos, c, "u", cols)?;
            }
        }
    }

    // Process table-level constraints (`PRIMARY KEY(...)`, `UNIQUE(...)`, `CHECK(...)`)
    for tcons in &ct.constraints {
        match tcons {
            TableConstraint::PrimaryKey {
                columns: pk_cols,
                conflict,
                autoincrement: tcons_autoinc,
            } => {
                if has_pk {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        format!("table \"{tbl_name}\" has more than one primary key"),
                    ));
                }
                has_pk = true;
                let resolved = resolve_indexed_columns(&columns, pk_cols, false)?;
                for (ord, ic) in resolved.iter().enumerate() {
                    if let Some(ci) = ic.col_idx && !columns[ci].is_primary_key {
                        columns[ci].is_primary_key = true;
                        columns[ci].pk_order = ord + 1;
                    }
                }

                // Single-column `PRIMARY KEY(col)` on a column declared `INTEGER` is also a
                // rowid alias, with or without DESC (`sqlite3AddPrimaryKey` is called with
                // sortOrder==0 for the table constraint; the DESC of the list is only kept in
                // `pParse->iPkSortOrder` for a WITHOUT ROWID table, whose PRIMARY KEY index
                // `convertToWithoutRowidTable` creates at the end of the statement, with the
                // collation of the column).
                let ipk_ci = if resolved.len() == 1 {
                    resolved[0].col_idx.filter(|&ci| {
                        ct.columns[ci].type_name.eq_ignore_ascii_case("INTEGER")
                    })
                } else {
                    None
                };
                if ipk_ci.is_none() && *tcons_autoinc {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY",
                    ));
                }
                if ipk_ci.is_some() && ct.without_rowid && *tcons_autoinc {
                    // (sqlite3EndTable, for the TF_Autoincrement sqlite3AddPrimaryKey set)
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        "AUTOINCREMENT not allowed on WITHOUT ROWID tables",
                    ));
                }
                if let Some(pk_ci) = ipk_ci
                    && !ct.without_rowid
                {
                    rowid_alias_col = Some(pk_ci);
                    rowid_pk_conflict = *conflict;
                    autoincrement = *tcons_autoinc;
                } else if let Some(pk_ci) = ipk_ci {
                    let desc = resolved[0].sort_order.desc;
                    deferred_wr_ipk = Some((
                        *conflict,
                        vec![IndexedColSchema {
                            col_idx: Some(pk_ci),
                            expr: None,
                            name: columns[pk_ci].name.clone(),
                            sort_order: KeySortOrder {
                                desc,
                                nulls_last: desc,
                                collation: columns[pk_ci].collation,
                                custom_collation: columns[pk_ci]
                                    .custom_collation
                                    .as_deref()
                                    .map(CustomCollation::unbound),
                            },
                        }],
                    ));
                } else {
                    push_inline_autoindex(tbl_name, &mut inline_autos, *conflict, "pk", resolved)?;
                }
            }
            TableConstraint::Unique {
                columns: u_cols,
                conflict,
            } => {
                let resolved = resolve_indexed_columns(&columns, u_cols, false)?;
                push_inline_autoindex(tbl_name, &mut inline_autos, *conflict, "u", resolved)?;
            }
            TableConstraint::Check {
                name: cname,
                expr_sql,
                expr,
            } => {
                reject_window_in_ddl_expr(expr)?;
                checks.push(CheckSchema {
                    label: cname.clone().unwrap_or_else(|| expr_sql.clone()),
                    expr: strip_schema_from_expr(expr),
                });
            }
            TableConstraint::ForeignKey {
                columns: fk_cols,
                ref_table,
                ref_columns,
                on_delete,
                on_update,
                deferred,
            } => {
                // sqlite3CreateForeignKey(): the column counts first, then the child columns
                if !ref_columns.is_empty() && ref_columns.len() != fk_cols.len() {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        "number of columns in foreign key does not match the number of columns in the referenced table",
                    ));
                }
                let mut from_cols = Vec::with_capacity(fk_cols.len());
                let mut from_col_names = Vec::with_capacity(fk_cols.len());
                for cname in fk_cols {
                    let Some((ci, cs)) = columns
                        .iter()
                        .enumerate()
                        .find(|(_, c)| c.name.eq_ignore_ascii_case(cname))
                    else {
                        return Err(SqliteError::new(
                            ErrorCode::Error,
                            format!("unknown column \"{cname}\" in foreign key definition"),
                        ));
                    };
                    from_cols.push(ci);
                    from_col_names.push(cs.name.clone());
                }
                let fk_id = foreign_keys.len();
                foreign_keys.push(ForeignKeySchema {
                    id: fk_id,
                    from_cols,
                    from_col_names,
                    ref_table: ref_table.clone(),
                    ref_cols: if ref_columns.is_empty() {
                        None
                    } else {
                        Some(ref_columns.clone())
                    },
                    on_delete: *on_delete,
                    on_update: *on_update,
                    deferred: *deferred,
                });
            }
        }
    }

    if columns.iter().all(|c| c.generated.is_some()) {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "must have at least one non-generated column",
        ));
    }

    if ct.strict || ct.without_rowid {
        for (ci, col) in columns.iter_mut().enumerate() {
            if col.is_primary_key && rowid_alias_col != Some(ci) && col.not_null.is_none() {
                col.not_null = Some(ConflictAction::Abort);
            }
        }
    }

    let mut without_rowid_pk_cols = Vec::new();
    let mut without_rowid_extra_cols = Vec::new();
    let mut without_rowid_pk_conflict = ConflictAction::Abort;
    let mut without_rowid_pk_autoindex_name = String::new();

    if ct.without_rowid {
        if !has_pk {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("PRIMARY KEY missing on table {tbl_name}"),
            ));
        }
        // `convertToWithoutRowidTable` in `sqlite/src/build.c`:
        // 0. A PRIMARY KEY that the parser took for the rowid alias gets its index now: it
        //    is the last automatic index of the table (or an identical UNIQUE index becomes
        //    the PRIMARY KEY).
        if let Some((pk_conflict, pk_cols_vec)) = deferred_wr_ipk.take() {
            push_inline_autoindex(tbl_name, &mut inline_autos, pk_conflict, "pk", pk_cols_vec)?;
        }
        // 1. Locate the `"pk"` autoindex and deduplicate repeated `(col_idx, collation)` columns.
        let Some(pk_pos) = inline_autos.iter().position(|a| a.origin == "pk") else {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("PRIMARY KEY missing on table {tbl_name}"),
            ));
        };
        let pk_auto = inline_autos.remove(pk_pos);
        without_rowid_pk_conflict = pk_auto.conflict;
        without_rowid_pk_autoindex_name = pk_auto.name;

        for ic in pk_auto.columns {
            if let Some(ci) = ic.col_idx
                && columns[ci]
                    .generated
                    .as_ref()
                    .is_some_and(|(_, stored)| !*stored)
            {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "cannot use VIRTUAL columns in PRIMARY KEY",
                ));
            }
            let is_dup = without_rowid_pk_cols.iter().any(|prev: &IndexedColSchema| {
                prev.col_idx == ic.col_idx
                    && prev
                        .sort_order
                        .collation_name()
                        .eq_ignore_ascii_case(ic.sort_order.collation_name())
            });
            if !is_dup {
                without_rowid_pk_cols.push(ic);
            }
        }
        for (ci, col) in columns.iter_mut().enumerate().filter(|(_, col)| col.is_primary_key) {
            col.pk_order = without_rowid_pk_cols.iter()
                .position(|key| key.col_idx == Some(ci))
                .map_or(0, |position| position + 1);
        }

        // 2. Append non-redundant PK columns (`desc = false` per `build.c:2558`) to all inline `UNIQUE` autoindexes.
        for u_auto in &mut inline_autos {
            for pk_ic in &without_rowid_pk_cols {
                let is_dup = u_auto.columns.iter().any(|ic| {
                    ic.col_idx == pk_ic.col_idx
                        && ic
                            .sort_order
                            .collation_name()
                            .eq_ignore_ascii_case(pk_ic.sort_order.collation_name())
                });
                if !is_dup {
                    let mut trailing = pk_ic.clone();
                    trailing.sort_order.desc = false;
                    trailing.sort_order.nulls_last = false;
                    u_auto.trailing_pk_cols.push(trailing);
                }
            }
        }

        // 3. Collect remaining non-VIRTUAL columns in table declaration order (`build.c:2572-2587`).
        for (ci, col) in columns.iter().enumerate() {
            let is_virt = col.generated.as_ref().is_some_and(|(_, stored)| !*stored);
            if is_virt {
                continue;
            }
            let in_pk = without_rowid_pk_cols
                .iter()
                .any(|pk_ic| pk_ic.col_idx == Some(ci));
            if !in_pk {
                without_rowid_extra_cols.push(ci);
            }
        }
    }

    let tbl = TableSchema {
        schema_rowid: 0,
        name: ct.name.name.clone(),
        root_pgno,
        columns,
        rowid_alias_col,
        rowid_pk_conflict,
        autoincrement,
        without_rowid: ct.without_rowid,
        without_rowid_pk_cols,
        without_rowid_extra_cols,
        without_rowid_pk_conflict,
        without_rowid_pk_autoindex_name,
        strict: ct.strict,
        checks,
        foreign_keys,
        raw_sql: ct.catalog_sql.clone(),
        stat1: TableStat1::default(),
        without_rowid_pk_stat1: None,
        imposter: 0,
    };

    Ok((tbl, inline_autos))
}

fn push_inline_autoindex(
    tbl_name: &str,
    inline_autos: &mut Vec<PendingAutoIndex>,
    conflict: ConflictAction,
    origin: &'static str,
    columns: Vec<IndexedColSchema>,
) -> Result<()> {
    // Per `sqlite/src/build.c:4425-4458`: suppress duplicate inline UNIQUE/PK constraints
    // that have identical column indices and collating sequences.
    for existing in inline_autos.iter_mut() {
        if existing.columns.len() == columns.len()
            && existing.columns.iter().zip(columns.iter()).all(|(a, b)| {
                a.col_idx == b.col_idx
                    && a.sort_order
                        .collation_name()
                        .eq_ignore_ascii_case(b.sort_order.collation_name())
            })
        {
            // "Two UNIQUE or PRIMARY KEY constraints are considered equivalent (and thus
            // suppressing the second one) even if they have different sort orders": the
            // index that exists keeps its columns and sort orders; a PRIMARY KEY only makes it
            // the PRIMARY KEY index ("if( idxType==SQLITE_IDXTYPE_PRIMARYKEY ) pIdx->idxType =
            // idxType").
            if origin == "pk" {
                existing.origin = "pk";
            }
            if existing.conflict != conflict {
                if existing.conflict == ConflictAction::Abort {
                    existing.conflict = conflict;
                } else if conflict != ConflictAction::Abort {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        "conflicting ON CONFLICT clauses specified",
                    ));
                }
            }
            return Ok(());
        }
    }
    let idx_num = inline_autos.len() + 1;
    inline_autos.push(PendingAutoIndex {
        name: format!("sqlite_autoindex_{tbl_name}_{idx_num}"),
        unique: true,
        conflict,
        origin,
        columns,
        trailing_pk_cols: Vec::new(),
    });
    Ok(())
}

pub fn build_index_schema_from_ast(
    ci: &CreateIndexStmt,
    tbl: &TableSchema,
    root_pgno: Pgno,
) -> Result<IndexSchema> {
    for ic in &ci.columns {
        if let Some(ref ie) = ic.expr {
            reject_raise_outside_trigger_expr(ie)?;
            reject_window_in_ddl_expr(ie)?;
        }
    }
    if let Some(ref wc) = ci.where_clause {
        reject_raise_outside_trigger_expr(wc)?;
        reject_window_in_ddl_expr(wc)?;
    }
    let resolved = resolve_indexed_columns(&tbl.columns, &ci.columns, true)?;
    let mut trailing_pk_cols = Vec::new();
    if tbl.without_rowid {
        // Per `sqlite3CreateIndex` (`sqlite/src/build.c:4359-4372`): append non-duplicate PK columns
        // preserving `pPk->aSortOrder[j]`!
        for pk_ic in &tbl.without_rowid_pk_cols {
            let is_dup = resolved.iter().any(|ic| {
                ic.col_idx == pk_ic.col_idx
                    && ic
                        .sort_order
                        .collation_name()
                        .eq_ignore_ascii_case(pk_ic.sort_order.collation_name())
            });
            if !is_dup {
                trailing_pk_cols.push(pk_ic.clone());
            }
        }
    }
    Ok(IndexSchema {
        schema_rowid: 0,
        name: ci.name.name.clone(),
        table_name: tbl.name.clone(),
        root_pgno,
        unique: ci.unique,
        conflict: ConflictAction::Abort,
        columns: resolved,
        where_clause: ci.where_clause.as_ref().map(strip_schema_from_expr),
        is_autoindex: false,
        origin: "c",
        raw_sql: Some(ci.catalog_sql.clone()),
        table_without_rowid: tbl.without_rowid,
        trailing_pk_cols,
        stat1: None,
    })
}

/// CHECK and partial-index predicates resolve column references against their own table.
pub(crate) fn strip_schema_from_expr(expr: &Expr) -> Expr {
    match expr {
        Expr::Null
        | Expr::Bool(_)
        | Expr::Integer(_)
        | Expr::OversizedHex(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::CurrentTimeKw(_)
        | Expr::Bind(_) => expr.clone(),
        Expr::Column(ColumnRef {
            table,
            column,
            double_quoted,
            ..
        }) => Expr::Column(ColumnRef {
            schema: None,
            table: table.clone(),
            column: column.clone(),
            double_quoted: *double_quoted,
        }),
        Expr::Unary { op, expr: inner } => Expr::Unary {
            op: *op,
            expr: Box::new(strip_schema_from_expr(inner)),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(strip_schema_from_expr(left)),
            op: *op,
            right: Box::new(strip_schema_from_expr(right)),
        },
        Expr::Between {
            expr: e,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(strip_schema_from_expr(e)),
            low: Box::new(strip_schema_from_expr(low)),
            high: Box::new(strip_schema_from_expr(high)),
            negated: *negated,
        },
        Expr::InList {
            expr: e,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(strip_schema_from_expr(e)),
            list: list.iter().map(strip_schema_from_expr).collect(),
            negated: *negated,
        },
        Expr::Like {
            expr: e,
            pattern,
            escape,
            op,
            negated,
        } => Expr::Like {
            expr: Box::new(strip_schema_from_expr(e)),
            pattern: Box::new(strip_schema_from_expr(pattern)),
            escape: escape
                .as_ref()
                .map(|esc| Box::new(strip_schema_from_expr(esc))),
            op: *op,
            negated: *negated,
        },
        Expr::IsNull {
            expr: inner,
            negated,
        } => Expr::IsNull {
            expr: Box::new(strip_schema_from_expr(inner)),
            negated: *negated,
        },
        Expr::Collate {
            expr: inner,
            collation,
        } => Expr::Collate {
            expr: Box::new(strip_schema_from_expr(inner)),
            collation: collation.clone(),
        },
        Expr::Cast {
            expr: inner,
            type_name,
        } => Expr::Cast {
            expr: Box::new(strip_schema_from_expr(inner)),
            type_name: type_name.clone(),
        },
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => Expr::Case {
            operand: operand
                .as_ref()
                .map(|op| Box::new(strip_schema_from_expr(op))),
            branches: branches
                .iter()
                .map(|(w, t)| (strip_schema_from_expr(w), strip_schema_from_expr(t)))
                .collect(),
            else_expr: else_expr
                .as_ref()
                .map(|el| Box::new(strip_schema_from_expr(el))),
        },
        Expr::FunctionCall {
            name,
            distinct,
            args,
            filter,
            over,
        } => Expr::FunctionCall {
            name: name.clone(),
            distinct: *distinct,
            args: args.map_exprs(strip_schema_from_expr),
            filter: filter.as_ref().map(|f| Box::new(strip_schema_from_expr(f))),
            over: over.clone(),
        },
        Expr::RowValue(es) => Expr::RowValue(es.iter().map(strip_schema_from_expr).collect()),
        _ => expr.clone(),
    }
}

pub fn resolve_column_affinity(
    tbl_name: &str,
    col_name: &str,
    type_name: &str,
    strict: bool,
) -> Result<TypeAffinity> {
    if !strict {
        let declaration = dequote_declared_type(type_name);
        // An explicitly quoted empty type reaches sqlite3AffinityType and has NUMERIC affinity.
        return Ok(if !type_name.is_empty() && declaration.trim().is_empty() {
            TypeAffinity::Numeric
        } else {
            TypeAffinity::from_declared_type(&declaration)
        });
    }
    if type_name.is_empty() {
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("missing datatype for {tbl_name}.{col_name}"),
        ));
    }
    match type_name.to_ascii_uppercase().as_str() {
        "INT" | "INTEGER" => Ok(TypeAffinity::Integer),
        "REAL" => Ok(TypeAffinity::Real),
        "TEXT" => Ok(TypeAffinity::Text),
        "BLOB" | "ANY" => Ok(TypeAffinity::Blob),
        _ => {
            let decl = dequote_declared_type(type_name);
            Err(SqliteError::new(
                ErrorCode::Error,
                format!("unknown datatype for {tbl_name}.{col_name}: \"{decl}\""),
            ))
        }
    }
}

thread_local! {
    static INDEX_HONORS_DESC: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// sqlite3CreateIndex's sortOrderMask: DESC on an index column is honored only when the
/// database's schema format is 4 or later (a new database counts as the format its first table
/// will record: 1 under SQLITE_LegacyFileFmt). Runs `f` with that rule in force for
/// [`resolve_indexed_columns`].
pub(crate) fn index_honors_desc(btree: &Btree) -> bool {
    let fmt = btree.pager().header().schema_format;
    if fmt == 0 { btree.pager().new_file_format() >= 4 } else { fmt >= 4 }
}

/// Runs `f` with the DESC rule `honor` (see [`index_honors_desc`]) in force.
pub(crate) fn with_index_desc_rule<R>(honor: bool, f: impl FnOnce() -> R) -> R {
    let prev = INDEX_HONORS_DESC.with(|c| c.replace(honor));
    let out = f();
    INDEX_HONORS_DESC.with(|c| c.set(prev));
    out
}

fn resolve_indexed_columns(
    table_cols: &[ColumnSchema],
    idx_cols: &[IndexedColumn],
    allow_expr: bool,
) -> Result<Vec<IndexedColSchema>> {
    let mut out = Vec::with_capacity(idx_cols.len());
    for ic in idx_cols {
        // A double-quoted term that names no column is the string (an expression index): the
        // CREATE statement checked areDoubleQuotedStringsEnabled, and a schema being read
        // always takes them (db->init.busy).
        let dqs_expr;
        let ic_expr = if ic.expr.is_none()
            && ic.name_double_quoted
            && !table_cols.iter().any(|c| c.name.eq_ignore_ascii_case(&ic.name))
        {
            if crate::engine::ddl_dqs_current() == Some(false) {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!(
                        "no such column: \"{}\" - should this be a string literal in single-quotes?",
                        ic.name
                    ),
                ));
            }
            dqs_expr = Some(Expr::String(ic.name.clone()));
            &dqs_expr
        } else {
            &ic.expr
        };
        if let Some(ref e) = *ic_expr {
            if !allow_expr {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "expressions prohibited in PRIMARY KEY and UNIQUE constraints",
                ));
            }
            let (collation, custom_collation) = match &ic.collation {
                Some(cname) => match Collation::from_name(cname) {
                    Some(c) => (c, None),
                    None => (
                        Collation::Binary,
                        Some(CustomCollation::unbound(cname.as_str())),
                    ),
                },
                None => (Collation::Binary, None),
            };
            let desc = ic.desc && INDEX_HONORS_DESC.with(std::cell::Cell::get);
            let nulls_last = ic.nulls_last.unwrap_or(desc);
            out.push(IndexedColSchema {
                col_idx: None,
                expr: Some(e.clone()),
                name: crate::compiler::expr_column_label(e),
                sort_order: KeySortOrder {
                    desc,
                    nulls_last,
                    collation,
                    custom_collation,
                },
            });
            continue;
        }
        let Some((col_idx, col_schema)) = table_cols
            .iter()
            .enumerate()
            .find(|(_, c)| c.name.eq_ignore_ascii_case(&ic.name))
        else {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("no such column: {}", ic.name),
            ));
        };
        let (collation, custom_collation) = match &ic.collation {
            Some(cname) => match Collation::from_name(cname) {
                Some(c) => (c, None),
                None => (
                    Collation::Binary,
                    Some(CustomCollation::unbound(cname.as_str())),
                ),
            },
            None => (
                col_schema.collation,
                col_schema
                    .custom_collation
                    .as_deref()
                    .map(CustomCollation::unbound),
            ),
        };
        let desc = ic.desc && INDEX_HONORS_DESC.with(std::cell::Cell::get);
        let nulls_last = ic.nulls_last.unwrap_or(desc);
        out.push(IndexedColSchema {
            col_idx: Some(col_idx),
            expr: None,
            name: col_schema.name.clone(),
            sort_order: KeySortOrder {
                desc,
                nulls_last,
                collation,
                custom_collation,
            },
        });
    }
    Ok(out)
}

fn rebind_indexed_col_collation(ic: &mut IndexedColSchema, collations: &CollationRegistry) {
    if let Some(ref cc) = ic.sort_order.custom_collation {
        let name = cc.name.to_string();
        ic.sort_order = collations.resolve_key_sort_order_or_unbound(
            &name,
            ic.sort_order.desc,
            ic.sort_order.nulls_last,
        );
    }
}

pub fn rebind_table_collations(tbl: &mut TableSchema, collations: &CollationRegistry) {
    for ic in &mut tbl.without_rowid_pk_cols {
        rebind_indexed_col_collation(ic, collations);
    }
}

pub fn rebind_pending_autoindex_collations(
    auto: &mut PendingAutoIndex,
    collations: &CollationRegistry,
) {
    for ic in &mut auto.columns {
        rebind_indexed_col_collation(ic, collations);
    }
    for ic in &mut auto.trailing_pk_cols {
        rebind_indexed_col_collation(ic, collations);
    }
}

pub fn rebind_index_collations(idx: &mut IndexSchema, collations: &CollationRegistry) {
    for ic in &mut idx.columns {
        rebind_indexed_col_collation(ic, collations);
    }
    for ic in &mut idx.trailing_pk_cols {
        rebind_indexed_col_collation(ic, collations);
    }
    // A stock BINARY term has no stored custom descriptor until an application
    // overrides it. Keep the rowid tie-breaker and other index forms unchanged.
    if !idx.table_without_rowid && !idx.unique && idx.where_clause.is_none()
        && let [key] = idx.columns.as_mut_slice()
        && key.col_idx.is_some() && key.expr.is_none()
        && key.sort_order.custom_collation.is_none()
        && key.sort_order.collation == Collation::Binary
    {
        key.sort_order.custom_collation = collations.get_custom("BINARY");
    }
}

pub fn validate_table_collations(
    tbl: &TableSchema,
    autos: &[PendingAutoIndex],
    collations: &CollationRegistry,
) -> Result<()> {
    for col in &tbl.columns {
        if let Some(ref cname) = col.custom_collation
            && !collations.has_collation(cname)
        {
            return Err(SqliteError::with_extended(
                sqliters_types::extended::SQLITE_ERROR_MISSING_COLLSEQ,
                format!("no such collation sequence: {cname}"),
            ));
        }
    }
    for ic in &tbl.without_rowid_pk_cols {
        if let Some(ref cc) = ic.sort_order.custom_collation
            && !collations.has_collation(&cc.name)
        {
            return Err(SqliteError::with_extended(
                sqliters_types::extended::SQLITE_ERROR_MISSING_COLLSEQ,
                format!("no such collation sequence: {}", cc.name),
            ));
        }
    }
    for auto in autos {
        for ic in auto.columns.iter().chain(auto.trailing_pk_cols.iter()) {
            if let Some(ref cc) = ic.sort_order.custom_collation
                && !collations.has_collation(&cc.name)
            {
                return Err(SqliteError::with_extended(
                    sqliters_types::extended::SQLITE_ERROR_MISSING_COLLSEQ,
                    format!("no such collation sequence: {}", cc.name),
                ));
            }
        }
    }
    Ok(())
}

pub fn validate_index_collations(idx: &IndexSchema, collations: &CollationRegistry) -> Result<()> {
    for ic in idx.columns.iter().chain(idx.trailing_pk_cols.iter()) {
        if let Some(ref cc) = ic.sort_order.custom_collation
            && !collations.has_collation(&cc.name)
        {
            return Err(SqliteError::with_extended(
                sqliters_types::extended::SQLITE_ERROR_MISSING_COLLSEQ,
                format!("no such collation sequence: {}", cc.name),
            ));
        }
    }
    Ok(())
}

// ============================================================================
// Mutating `sqlite_schema` on Page 1 & Bumping `schema_cookie`
// ============================================================================

pub fn insert_schema_entry(
    btree: &mut Btree,
    obj_type: &str,
    name: &str,
    tbl_name: &str,
    rootpage: Pgno,
    sql: Option<&str>,
) -> Result<i64> {
    let enc = btree.encoding();
    let rowid = btree.next_rowid(1)?;
    let rec = encode_record_with_encoding(
        &[
            Value::Text(obj_type.to_owned()),
            Value::Text(name.to_owned()),
            Value::Text(tbl_name.to_owned()),
            Value::Integer(i64::from(rootpage)),
            sql.map_or(Value::Null, |s| Value::Text(s.to_owned())),
        ],
        enc,
    );
    btree.insert_table(1, rowid, &rec)?;
    bump_schema_cookie(btree)?;
    Ok(rowid)
}

/// `strHash` of `hash.c`: case-insensitive Knuth multiplicative hash of a schema object name.
fn c_str_hash(key: &str) -> u32 {
    let mut h: u32 = 0;
    for &b in key.as_bytes() {
        h = h.wrapping_add(u32::from(b & 0xdf));
        h = h.wrapping_mul(0x9e37_79b1);
    }
    h
}

/// Order in which C iterates a `Hash` (`hash.c`: `sqliteHashFirst` / `sqliteHashNext`) after
/// `keys` were inserted in the given order with `sqlite3HashInsert`. Returns indices into `keys`.
///
/// Without a bucket array (fewer than 5 keys) every insert goes to the front of the element
/// list; with one, a key is linked in front of the current head of its bucket, and every
/// `rehash` (when the count reaches 5 and exceeds twice the bucket count; new size `count * 3`,
/// at most `SQLITE_MALLOC_SOFT_LIMIT / sizeof(struct _ht)` = 64) relinks the whole list.
pub(crate) fn c_hash_iteration_order(keys: &[&str]) -> Vec<usize> {
    const NONE: usize = usize::MAX;
    const MAX_BUCKETS: usize = 1024 / 16;
    struct Elem {
        h: u32,
        prev: usize,
        next: usize,
    }
    struct Bucket {
        count: u32,
        chain: usize,
    }
    fn insert_element(
        elems: &mut [Elem],
        first: &mut usize,
        bucket: Option<&mut Bucket>,
        new: usize,
    ) {
        let head = match bucket {
            Some(b) => {
                let head = if b.count != 0 { b.chain } else { NONE };
                b.count += 1;
                b.chain = new;
                head
            }
            None => NONE,
        };
        if head != NONE {
            let head_prev = elems[head].prev;
            elems[new].next = head;
            elems[new].prev = head_prev;
            if head_prev != NONE {
                elems[head_prev].next = new;
            } else {
                *first = new;
            }
            elems[head].prev = new;
        } else {
            elems[new].next = *first;
            if *first != NONE {
                elems[*first].prev = new;
            }
            elems[new].prev = NONE;
            *first = new;
        }
    }

    let mut elems: Vec<Elem> = Vec::with_capacity(keys.len());
    let mut first = NONE;
    let mut ht: Vec<Bucket> = Vec::new();
    for (i, key) in keys.iter().enumerate() {
        elems.push(Elem {
            h: c_str_hash(key),
            prev: NONE,
            next: NONE,
        });
        let count = i + 1;
        if count >= 5 && count > 2 * ht.len() {
            let new_size = (count * 3).min(MAX_BUCKETS);
            if new_size != ht.len() {
                ht = (0..new_size)
                    .map(|_| Bucket {
                        count: 0,
                        chain: NONE,
                    })
                    .collect();
                let mut elem = first;
                first = NONE;
                while elem != NONE {
                    let next = elems[elem].next;
                    let slot = elems[elem].h as usize % new_size;
                    insert_element(&mut elems, &mut first, Some(&mut ht[slot]), elem);
                    elem = next;
                }
            }
        }
        let bucket = if ht.is_empty() {
            None
        } else {
            let slot = elems[i].h as usize % ht.len();
            Some(&mut ht[slot])
        };
        insert_element(&mut elems, &mut first, bucket, i);
    }
    let mut out = Vec::with_capacity(keys.len());
    let mut elem = first;
    while elem != NONE {
        out.push(elem);
        elem = elems[elem].next;
    }
    out
}

/// The rowid tables of `schema` in the order C's `analyzeDatabase` visits them: the iteration
/// order of the schema's table hash, which `sqlite3InitOne` fills with the schema table itself
/// and then every table, view and virtual table in `sqlite_schema` rowid order.
/// `include_stat1 == false` leaves out an `sqlite_stat1` that the running `ANALYZE` created.
///
/// The hash of a C connection also remembers its history (tables created and dropped since the
/// schema was last loaded); this reproduces a freshly loaded schema, which is what a connection
/// has unless it dropped tables since.
pub(crate) fn c_table_hash_order(
    schema: &Schema,
    is_temp: bool,
    include_stat1: bool,
) -> Vec<TableSchema> {
    let mut objs: Vec<(i64, &str, Option<&TableSchema>)> = Vec::new();
    for t in &schema.tables {
        if !include_stat1 && t.name.eq_ignore_ascii_case("sqlite_stat1") {
            continue;
        }
        objs.push((t.schema_rowid, t.name.as_str(), Some(t)));
    }
    for v in &schema.views {
        objs.push((v.schema_rowid, v.name.as_str(), None));
    }
    for v in &schema.virtual_tables {
        objs.push((v.schema_rowid, v.name.as_str(), None));
    }
    objs.sort_by_key(|o| o.0);
    let mut keys: Vec<&str> = Vec::with_capacity(objs.len() + 1);
    keys.push(if is_temp {
        "sqlite_temp_master"
    } else {
        "sqlite_master"
    });
    keys.extend(objs.iter().map(|o| o.1));
    c_hash_iteration_order(&keys)
        .into_iter()
        .filter_map(|i| i.checked_sub(1).and_then(|j| objs[j].2).cloned())
        .collect()
}

/// The placeholder row `sqlite3StartTable` writes for a table being created (`OP_Blob 6
/// nullRow`: a record of five NULLs); [`update_schema_entry`] replaces it with the real row.
/// Does not touch the schema cookie.
pub fn insert_schema_placeholder(btree: &mut Btree) -> Result<i64> {
    let rowid = btree.next_rowid(1)?;
    btree.insert_table(1, rowid, &[6, 0, 0, 0, 0, 0])?;
    Ok(rowid)
}

/// [`insert_schema_entry`] the way C writes the row of a view or virtual table: the placeholder
/// of `sqlite3StartTable` first, then the real row over it (`sqlite3EndTable` /
/// `sqlite3VtabFinishParse`).
pub fn insert_schema_entry_over_placeholder(
    btree: &mut Btree,
    obj_type: &str,
    name: &str,
    tbl_name: &str,
    rootpage: Pgno,
    sql: Option<&str>,
) -> Result<i64> {
    let rowid = insert_schema_placeholder(btree)?;
    update_schema_entry(btree, rowid, obj_type, name, tbl_name, rootpage, sql)?;
    Ok(rowid)
}

pub fn update_schema_entry(
    btree: &mut Btree,
    schema_rowid: i64,
    obj_type: &str,
    name: &str,
    tbl_name: &str,
    rootpage: Pgno,
    sql: Option<&str>,
) -> Result<()> {
    let enc = btree.encoding();
    let rec = encode_record_with_encoding(
        &[
            Value::Text(obj_type.to_owned()),
            Value::Text(name.to_owned()),
            Value::Text(tbl_name.to_owned()),
            Value::Integer(i64::from(rootpage)),
            sql.map_or(Value::Null, |s| Value::Text(s.to_owned())),
        ],
        enc,
    );
    btree.insert_table(1, schema_rowid, &rec)?;
    bump_schema_cookie(btree)
}

/// Deletes a catalogue row without changing the schema cookie (the caller changes it where C
/// codes its `OP_SetCookie`).
pub fn delete_schema_row(btree: &mut Btree, schema_rowid: i64) -> Result<()> {
    btree.delete_table(1, schema_rowid)?;
    Ok(())
}

pub fn delete_schema_entry(btree: &mut Btree, schema_rowid: i64) -> Result<()> {
    btree.delete_table(1, schema_rowid)?;
    bump_schema_cookie(btree)
}

pub fn bump_schema_cookie(btree: &mut Btree) -> Result<()> {
    btree.change_schema_cookie()?;
    let format = btree.pager().new_file_format();
    let hdr = btree.pager_mut().header_mut()?;
    // The first schema row of a database is a table, view or virtual table: this is where C
    // records the schema format and the text encoding in the header (`sqlite3StartTable`).
    hdr.set_file_format_for_first_table(format);
    Ok(())
}

/// Scans all `(rowid, payload)` entries of a Table B+Tree using an incremental `BtreeCursor`,
/// checking the connection interrupt flag on every row and closing the cursor before returning.
pub(crate) fn scan_table_incremental(
    btree: &mut Btree,
    root_pgno: Pgno,
) -> Result<Vec<(i64, Vec<u8>)>> {
    if root_pgno == 0 {
        return Ok(Vec::new());
    }
    let cid = btree.open_table_cursor(root_pgno, false);
    btree.cursor_mark_c(cid);
    let res = (|| {
        let mut out = Vec::new();
        if !btree.cursor_first(cid)? {
            return Ok(out);
        }
        loop {
            let rowid = btree.cursor_rowid(cid)?;
            let payload = btree.cursor_payload(cid)?;
            out.push((rowid, payload));
            if !btree.cursor_next(cid)? {
                break;
            }
        }
        Ok(out)
    })();
    btree.close_cursor(cid);
    res
}

/// Scans all `(rowid, payload)` entries of a Table B+Tree while driving `services` interrupt and
/// progress ticks on every row.
pub(crate) fn scan_table_incremental_with_services(
    btree: &mut Btree,
    root_pgno: Pgno,
    reverse: bool,
    services: &mut dyn ExecutionServices,
) -> Result<Vec<(i64, Vec<u8>)>> {
    services.check_interrupted()?;
    services.tick_progress()?;
    if root_pgno == 0 {
        return Ok(Vec::new());
    }
    let cid = btree.open_table_cursor(root_pgno, false);
    btree.cursor_mark_c(cid);
    let res = (|| {
        let mut out = Vec::new();
        let mut valid = if reverse {
            btree.cursor_last(cid)?
        } else {
            btree.cursor_first(cid)?
        };
        while valid {
            services.check_interrupted()?;
            services.tick_progress()?;
            let rowid = btree.cursor_rowid(cid)?;
            let payload = btree.cursor_payload(cid)?;
            out.push((rowid, payload));
            valid = if reverse {
                btree.cursor_prev(cid)?
            } else {
                btree.cursor_next(cid)?
            };
        }
        Ok(out)
    })();
    btree.close_cursor(cid);
    res
}

/// Scans all key payloads of an Index B-Tree while driving `services` interrupt and progress
/// ticks on every entry.
pub(crate) fn scan_index_incremental_with_services(
    btree: &mut Btree,
    root_pgno: Pgno,
    orders: Vec<KeySortOrder>,
    reverse: bool,
    services: &mut dyn ExecutionServices,
) -> Result<Vec<Vec<u8>>> {
    services.check_interrupted()?;
    services.tick_progress()?;
    if root_pgno == 0 {
        return Ok(Vec::new());
    }
    let cid = btree.open_index_cursor(root_pgno, orders, false);
    btree.cursor_mark_c(cid);
    let res = (|| {
        let mut out = Vec::new();
        let mut valid = if reverse {
            btree.cursor_last(cid)?
        } else {
            btree.cursor_first(cid)?
        };
        while valid {
            services.check_interrupted()?;
            services.tick_progress()?;
            let payload = btree.cursor_payload(cid)?;
            out.push(payload);
            valid = if reverse {
                btree.cursor_prev(cid)?
            } else {
                btree.cursor_next(cid)?
            };
        }
        Ok(out)
    })();
    btree.close_cursor(cid);
    res
}

// ============================================================================
// SchemaFixer (`sqlite3FixInit` / `sqlite3FixSelect` in `sqlite/src/attach.c`)
// ============================================================================

/// Rejects any bind parameter (`?`, `?NNN`, `:name`, `@name`, `$name`) inside a `VIEW`'s `SELECT`
/// AST (`"parameters are not allowed in views"`, `sqlite/src/build.c:3089`).
pub fn validate_view_no_parameters(select: &SelectStmt) -> Result<()> {
    for cte in &select.ctes {
        validate_view_no_parameters(&cte.query)?;
    }
    validate_core_no_params(&select.body.head)?;
    for (_, core) in &select.body.compounds {
        validate_core_no_params(core)?;
    }
    for ob in &select.order_by {
        validate_expr_no_params(&ob.expr)?;
    }
    if let Some(ref lim) = select.limit {
        validate_expr_no_params(&lim.limit)?;
        if let Some(ref off) = lim.offset {
            validate_expr_no_params(off)?;
        }
    }
    Ok(())
}

fn validate_core_no_params(core: &SelectCore) -> Result<()> {
    match core {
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
                    validate_expr_no_params(expr)?;
                }
            }
            if let Some(f) = from {
                validate_tos_no_params(&f.head)?;
                for j in &f.joins {
                    validate_tos_no_params(&j.right)?;
                    if let Some(JoinConstraint::On(ref on_expr)) = j.constraint {
                        validate_expr_no_params(on_expr)?;
                    }
                }
            }
            if let Some(w) = selection {
                validate_expr_no_params(w)?;
            }
            for g in group_by {
                validate_expr_no_params(g)?;
            }
            if let Some(h) = having {
                validate_expr_no_params(h)?;
            }
            for (_, ws) in windows {
                validate_window_spec_no_params(ws)?;
            }
        }
        SelectCore::Values(rows) => {
            for r in rows {
                for e in r {
                    validate_expr_no_params(e)?;
                }
            }
        }
    }
    Ok(())
}

fn validate_tos_no_params(tos: &TableOrSubquery) -> Result<()> {
    match tos {
        TableOrSubquery::Table {
            table_args: Some(args),
            ..
        }
        | TableOrSubquery::TableFunction { args, .. } => {
            for arg in args {
                validate_expr_no_params(arg)?;
            }
        }
        TableOrSubquery::Table {
            table_args: None, ..
        } => {}
        TableOrSubquery::Subquery { query, .. } => {
            validate_view_no_parameters(query)?;
        }
    }
    Ok(())
}

fn validate_window_spec_no_params(ws: &WindowSpec) -> Result<()> {
    for pe in &ws.partition_by {
        validate_expr_no_params(pe)?;
    }
    for ob in &ws.order_by {
        validate_expr_no_params(&ob.expr)?;
    }
    if let Some(ref wf) = ws.frame {
        for b in [&wf.start, &wf.end] {
            if let WindowFrameBound::Preceding(e) | WindowFrameBound::Following(e) = b
                && is_window_bound_constant(e)
            {
                validate_expr_no_params(e)?;
            }
        }
    }
    Ok(())
}

fn validate_expr_no_params(expr: &Expr) -> Result<()> {
    match expr {
        Expr::Bind(_) => Err(SqliteError::new(
            ErrorCode::Error,
            "parameters are not allowed in views",
        )),
        Expr::Null
        | Expr::Bool(_)
        | Expr::Integer(_)
        | Expr::OversizedHex(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::CurrentTimeKw(_)
        | Expr::Column(_) => Ok(()),
        Expr::Unary { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::Collate { expr: inner, .. }
        | Expr::Cast { expr: inner, .. } => validate_expr_no_params(inner),
        Expr::Binary { left, right, .. } => {
            validate_expr_no_params(left)?;
            validate_expr_no_params(right)
        }
        Expr::Between {
            expr: e, low, high, ..
        } => {
            validate_expr_no_params(e)?;
            validate_expr_no_params(low)?;
            validate_expr_no_params(high)
        }
        Expr::InList { expr: e, list, .. } => {
            validate_expr_no_params(e)?;
            for item in list {
                validate_expr_no_params(item)?;
            }
            Ok(())
        }
        Expr::InSubquery {
            expr: e, subquery, ..
        } => {
            validate_expr_no_params(e)?;
            validate_view_no_parameters(subquery)
        }
        Expr::InTable { expr: e, .. } => validate_expr_no_params(e),
        Expr::Like {
            expr: e,
            pattern,
            escape,
            ..
        } => {
            validate_expr_no_params(e)?;
            validate_expr_no_params(pattern)?;
            if let Some(esc) = escape {
                validate_expr_no_params(esc)?;
            }
            Ok(())
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                validate_expr_no_params(op)?;
            }
            for (c, v) in branches {
                validate_expr_no_params(c)?;
                validate_expr_no_params(v)?;
            }
            if let Some(el) = else_expr {
                validate_expr_no_params(el)?;
            }
            Ok(())
        }
        Expr::FunctionCall {
            args, filter, over, ..
        } => {
            for e in args.all_exprs() {
                validate_expr_no_params(e)?;
            }
            if let Some(f) = filter {
                validate_expr_no_params(f)?;
            }
            if let Some(WindowRef::Spec(ws)) = over {
                validate_window_spec_no_params(ws)?;
            }
            Ok(())
        }
        Expr::Exists { subquery, .. } | Expr::Subquery(subquery) => {
            validate_view_no_parameters(subquery)
        }
        Expr::RowValue(es) => {
            for e in es {
                validate_expr_no_params(e)?;
            }
            Ok(())
        }
        Expr::Raise { message, .. } => {
            if let Some(m) = message {
                validate_expr_no_params(m)?;
            }
            Ok(())
        }
    }
}

/// Applies `SchemaFixer` (`sqlite3FixInit` / `sqlite3FixSelect`) to a permanent view's `SelectStmt`:
/// - Rejects any explicit schema qualification (`schema.table`, `schema.table.col`, `schema.table.*`,
///   `IN schema.table`) whose schema does not case-insensitively match `db_schema_name`
///   (`"view <view_name> cannot reference objects in database <other_schema>"`).
/// - Pins unqualified `FROM` / `JOIN` / `IN table` object references that do NOT match a locally
///   in-scope CTE name strictly to `db_schema_name`, preventing `TEMP` tables or views from ever
///   shadowing objects referenced inside a permanent view.
/// A catalogue row's statement as `parse_one` gives it, the bool telling that nothing but
/// white space follows it.
type ParsedRow = Result<(Option<Stmt>, bool)>;

/// The parse of a row done when the row was read, or a new one.
fn take_parsed(pre: &mut Option<ParsedRow>, sql: &str) -> ParsedRow {
    pre.take()
        .unwrap_or_else(|| {
            schema_parse_one(sql).map(|(st, tail_len)| (st, sql[sql.len() - tail_len..].trim().is_empty()))
        })
}

thread_local! {
    /// The statements of schema rows parsed on this thread, by their text: a schema that is
    /// read again after a change (each CREATE in a transaction) parses only its new rows,
    /// as C's OP_ParseSchema does.
    static SCHEMA_PARSE_CACHE: std::cell::RefCell<HashMap<String, (Option<Stmt>, usize)>> =
        std::cell::RefCell::new(HashMap::new());
}

/// `parse_one()` of a schema row's SQL (in schema-parse mode): the statement and the length
/// of the text after it.
fn schema_parse_one(sql: &str) -> Result<(Option<Stmt>, usize)> {
    if let Some(hit) = SCHEMA_PARSE_CACHE.with(|c| c.borrow().get(sql).cloned()) {
        return Ok(hit);
    }
    let (st, tail) = sqliters_syntax::with_schema_parse(|| parse_one(sql))?;
    let entry = (st, tail.len());
    SCHEMA_PARSE_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= 16384 {
            c.clear();
        }
        c.insert(sql.to_owned(), entry.clone());
    });
    Ok(entry)
}

/// `(type, name, tbl_name)` the object a CREATE statement builds is checked against
/// (sqlite3CheckObjectName: a table or view is its own tbl_name).
/// The bool tells that the object's name has a schema prefix.
fn created_object_identity(st: &Stmt) -> Option<(&'static str, &str, &str, bool)> {
    let q = |n: &QualifiedName| n.schema.is_some();
    match st {
        Stmt::CreateTable(ct) => Some(("table", &ct.name.name, &ct.name.name, q(&ct.name))),
        Stmt::CreateVirtualTable { name, .. } => Some(("table", &name.name, &name.name, q(name))),
        Stmt::CreateView(cv) => Some(("view", &cv.name.name, &cv.name.name, q(&cv.name))),
        Stmt::CreateIndex(ci) => Some(("index", &ci.name.name, &ci.table_name, q(&ci.name))),
        Stmt::CreateTrigger(ct) => {
            Some(("trigger", &ct.name.name, &ct.on_table.name, q(&ct.name)))
        }
        _ => None,
    }
}

fn is_temp_schema_name(db_schema_name: Option<&str>) -> bool {
    db_schema_name.is_some_and(|s| s.eq_ignore_ascii_case("temp"))
}

pub fn fix_permanent_view_select(
    view_name: &str,
    db_schema_name: &str,
    select: &SelectStmt,
) -> Result<SelectStmt> {
    fix_select_with_ctes(view_name, db_schema_name, select, &[])
}

fn check_allowed_schema(view_name: &str, db_schema_name: &str, explicit: &str) -> Result<()> {
    if !explicit.eq_ignore_ascii_case(db_schema_name) {
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("view {view_name} cannot reference objects in database {explicit}"),
        ));
    }
    Ok(())
}

fn fix_qualified_relation(
    view_name: &str,
    db_schema_name: &str,
    qn: &QualifiedName,
    in_scope_ctes: &[String],
) -> Result<QualifiedName> {
    if let Some(ref s) = qn.schema {
        check_allowed_schema(view_name, db_schema_name, s)?;
        Ok(QualifiedName::qualified(
            db_schema_name.to_owned(),
            qn.name.clone(),
        ))
    } else if in_scope_ctes
        .iter()
        .any(|cte_name| cte_name.eq_ignore_ascii_case(&qn.name))
    {
        Ok(qn.clone())
    } else {
        Ok(QualifiedName::qualified(
            db_schema_name.to_owned(),
            qn.name.clone(),
        ))
    }
}

fn fix_select_with_ctes(
    view_name: &str,
    db_schema_name: &str,
    select: &SelectStmt,
    outer_ctes: &[String],
) -> Result<SelectStmt> {
    let mut full_scope: Vec<String> = outer_ctes.to_vec();
    for cte in &select.ctes {
        full_scope.push(cte.name.clone());
    }

    let mut fixed_ctes = Vec::with_capacity(select.ctes.len());
    for cte in &select.ctes {
        let mut sc: Vec<String> = outer_ctes.to_vec();
        for sibling in &select.ctes {
            sc.push(sibling.name.clone());
        }
        fixed_ctes.push(CommonTableExpr {
            name: cte.name.clone(),
            columns: cte.columns.clone(),
            materialized: cte.materialized,
            query: fix_select_with_ctes(view_name, db_schema_name, &cte.query, &sc)?,
        });
    }

    let head = fix_core_with_ctes(view_name, db_schema_name, &select.body.head, &full_scope)?;
    let mut compounds = Vec::with_capacity(select.body.compounds.len());
    for (op, core) in &select.body.compounds {
        compounds.push((
            *op,
            fix_core_with_ctes(view_name, db_schema_name, core, &full_scope)?,
        ));
    }
    let mut order_by = Vec::with_capacity(select.order_by.len());
    for ob in &select.order_by {
        order_by.push(OrderByTerm {
            expr: fix_expr_with_ctes(view_name, db_schema_name, &ob.expr, &full_scope)?,
            desc: ob.desc,
            nulls_last: ob.nulls_last,
        });
    }
    let limit = match &select.limit {
        Some(lim) => Some(LimitClause {
            limit: fix_expr_with_ctes(view_name, db_schema_name, &lim.limit, &full_scope)?,
            offset: match &lim.offset {
                Some(off) => Some(fix_expr_with_ctes(
                    view_name,
                    db_schema_name,
                    off,
                    &full_scope,
                )?),
                None => None,
            },
        }),
        None => None,
    };

    Ok(SelectStmt {
        ctes: fixed_ctes,
        body: SelectBody { head, compounds },
        order_by,
        limit,
    })
}

fn fix_core_with_ctes(
    view_name: &str,
    db_schema_name: &str,
    core: &SelectCore,
    in_scope_ctes: &[String],
) -> Result<SelectCore> {
    match core {
        SelectCore::Select {
            distinct,
            projection,
            from,
            selection,
            group_by,
            having,
            windows,
        } => {
            let mut fixed_proj = Vec::with_capacity(projection.len());
            for rc in projection {
                match rc {
                    ResultColumn::Star => fixed_proj.push(ResultColumn::Star),
                    ResultColumn::TableStar { schema, table } => {
                        if let Some(s) = schema {
                            check_allowed_schema(view_name, db_schema_name, s)?;
                        }
                        fixed_proj.push(ResultColumn::TableStar {
                            schema: schema.clone(),
                            table: table.clone(),
                        });
                    }
                    ResultColumn::Expr {
                        expr,
                        alias,
                        span_text,
                    } => {
                        fixed_proj.push(ResultColumn::Expr {
                            expr: fix_expr_with_ctes(
                                view_name,
                                db_schema_name,
                                expr,
                                in_scope_ctes,
                            )?,
                            alias: alias.clone(),
                            span_text: span_text.clone(),
                        });
                    }
                }
            }
            let fixed_from = match from {
                Some(f) => {
                    let head =
                        fix_tos_with_ctes(view_name, db_schema_name, &f.head, in_scope_ctes)?;
                    let mut joins = Vec::with_capacity(f.joins.len());
                    for j in &f.joins {
                        let right =
                            fix_tos_with_ctes(view_name, db_schema_name, &j.right, in_scope_ctes)?;
                        let constraint = match &j.constraint {
                            Some(JoinConstraint::On(e)) => Some(JoinConstraint::On(
                                fix_expr_with_ctes(view_name, db_schema_name, e, in_scope_ctes)?,
                            )),
                            Some(JoinConstraint::Using(cols)) => {
                                Some(JoinConstraint::Using(cols.clone()))
                            }
                            None => None,
                        };
                        joins.push(JoinClause {
                            join_type: j.join_type,
                            natural: j.natural,
                            right,
                            constraint,
                        });
                    }
                    Some(FromClause { head, joins })
                }
                None => None,
            };
            let fixed_sel = match selection {
                Some(w) => Some(fix_expr_with_ctes(
                    view_name,
                    db_schema_name,
                    w,
                    in_scope_ctes,
                )?),
                None => None,
            };
            let mut fixed_gb = Vec::with_capacity(group_by.len());
            for g in group_by {
                fixed_gb.push(fix_expr_with_ctes(
                    view_name,
                    db_schema_name,
                    g,
                    in_scope_ctes,
                )?);
            }
            let fixed_hav = match having {
                Some(h) => Some(fix_expr_with_ctes(
                    view_name,
                    db_schema_name,
                    h,
                    in_scope_ctes,
                )?),
                None => None,
            };
            let mut fixed_windows = Vec::with_capacity(windows.len());
            for (wname, wspec) in windows {
                fixed_windows.push((
                    wname.clone(),
                    fix_window_spec_with_ctes(view_name, db_schema_name, wspec, in_scope_ctes)?,
                ));
            }
            Ok(SelectCore::Select {
                distinct: *distinct,
                projection: fixed_proj,
                from: fixed_from,
                selection: fixed_sel,
                group_by: fixed_gb,
                having: fixed_hav,
                windows: fixed_windows,
            })
        }
        SelectCore::Values(rows) => {
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                let mut row_out = Vec::with_capacity(r.len());
                for e in r {
                    row_out.push(fix_expr_with_ctes(
                        view_name,
                        db_schema_name,
                        e,
                        in_scope_ctes,
                    )?);
                }
                out.push(row_out);
            }
            Ok(SelectCore::Values(out))
        }
    }
}

fn fix_tos_with_ctes(
    view_name: &str,
    db_schema_name: &str,
    tos: &TableOrSubquery,
    in_scope_ctes: &[String],
) -> Result<TableOrSubquery> {
    match tos {
        TableOrSubquery::Table {
            name,
            table_args,
            alias,
            indexed_by,
        } => {
            let fixed_args = match table_args {
                Some(args) => {
                    let mut out = Vec::with_capacity(args.len());
                    for e in args {
                        out.push(fix_expr_with_ctes(
                            view_name,
                            db_schema_name,
                            e,
                            in_scope_ctes,
                        )?);
                    }
                    Some(out)
                }
                None => None,
            };
            Ok(TableOrSubquery::Table {
                name: fix_qualified_relation(view_name, db_schema_name, name, in_scope_ctes)?,
                table_args: fixed_args,
                alias: alias.clone(),
                indexed_by: indexed_by.clone(),
            })
        }
        TableOrSubquery::TableFunction {
            schema,
            name,
            args,
            alias,
        } => {
            if let Some(s) = schema {
                check_allowed_schema(view_name, db_schema_name, s)?;
            }
            let mut fixed_args = Vec::with_capacity(args.len());
            for e in args {
                fixed_args.push(fix_expr_with_ctes(
                    view_name,
                    db_schema_name,
                    e,
                    in_scope_ctes,
                )?);
            }
            Ok(TableOrSubquery::TableFunction {
                schema: Some(db_schema_name.to_owned()),
                name: name.clone(),
                args: fixed_args,
                alias: alias.clone(),
            })
        }
        TableOrSubquery::Subquery { query, alias } => Ok(TableOrSubquery::Subquery {
            query: Box::new(fix_select_with_ctes(
                view_name,
                db_schema_name,
                query,
                in_scope_ctes,
            )?),
            alias: alias.clone(),
        }),
    }
}

fn fix_expr_with_ctes(
    view_name: &str,
    db_schema_name: &str,
    expr: &Expr,
    in_scope_ctes: &[String],
) -> Result<Expr> {
    match expr {
        Expr::Null
        | Expr::Bool(_)
        | Expr::Integer(_)
        | Expr::OversizedHex(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::CurrentTimeKw(_)
        | Expr::Bind(_) => Ok(expr.clone()),
        Expr::Column(ColumnRef {
            schema,
            table,
            column,
            double_quoted,
        }) => {
            if let Some(s) = schema {
                check_allowed_schema(view_name, db_schema_name, s)?;
            }
            Ok(Expr::Column(ColumnRef {
                schema: schema.clone(),
                table: table.clone(),
                column: column.clone(),
                double_quoted: *double_quoted,
            }))
        }
        Expr::Unary { op, expr: inner } => Ok(Expr::Unary {
            op: *op,
            expr: Box::new(fix_expr_with_ctes(
                view_name,
                db_schema_name,
                inner,
                in_scope_ctes,
            )?),
        }),
        Expr::Binary { left, op, right } => Ok(Expr::Binary {
            left: Box::new(fix_expr_with_ctes(
                view_name,
                db_schema_name,
                left,
                in_scope_ctes,
            )?),
            op: *op,
            right: Box::new(fix_expr_with_ctes(
                view_name,
                db_schema_name,
                right,
                in_scope_ctes,
            )?),
        }),
        Expr::Between {
            expr: e,
            low,
            high,
            negated,
        } => Ok(Expr::Between {
            expr: Box::new(fix_expr_with_ctes(
                view_name,
                db_schema_name,
                e,
                in_scope_ctes,
            )?),
            low: Box::new(fix_expr_with_ctes(
                view_name,
                db_schema_name,
                low,
                in_scope_ctes,
            )?),
            high: Box::new(fix_expr_with_ctes(
                view_name,
                db_schema_name,
                high,
                in_scope_ctes,
            )?),
            negated: *negated,
        }),
        Expr::InList {
            expr: e,
            list,
            negated,
        } => {
            let mut fixed_list = Vec::with_capacity(list.len());
            for item in list {
                fixed_list.push(fix_expr_with_ctes(
                    view_name,
                    db_schema_name,
                    item,
                    in_scope_ctes,
                )?);
            }
            Ok(Expr::InList {
                expr: Box::new(fix_expr_with_ctes(
                    view_name,
                    db_schema_name,
                    e,
                    in_scope_ctes,
                )?),
                list: fixed_list,
                negated: *negated,
            })
        }
        Expr::InSubquery {
            expr: e,
            subquery,
            negated,
        } => Ok(Expr::InSubquery {
            expr: Box::new(fix_expr_with_ctes(
                view_name,
                db_schema_name,
                e,
                in_scope_ctes,
            )?),
            subquery: Box::new(fix_select_with_ctes(
                view_name,
                db_schema_name,
                subquery,
                in_scope_ctes,
            )?),
            negated: *negated,
        }),
        Expr::InTable {
            expr: e,
            table,
            negated,
        } => Ok(Expr::InTable {
            expr: Box::new(fix_expr_with_ctes(
                view_name,
                db_schema_name,
                e,
                in_scope_ctes,
            )?),
            table: fix_qualified_relation(view_name, db_schema_name, table, in_scope_ctes)?,
            negated: *negated,
        }),
        Expr::Like {
            expr: e,
            pattern,
            escape,
            op,
            negated,
        } => Ok(Expr::Like {
            expr: Box::new(fix_expr_with_ctes(
                view_name,
                db_schema_name,
                e,
                in_scope_ctes,
            )?),
            pattern: Box::new(fix_expr_with_ctes(
                view_name,
                db_schema_name,
                pattern,
                in_scope_ctes,
            )?),
            escape: match escape {
                Some(esc) => Some(Box::new(fix_expr_with_ctes(
                    view_name,
                    db_schema_name,
                    esc,
                    in_scope_ctes,
                )?)),
                None => None,
            },
            op: *op,
            negated: *negated,
        }),
        Expr::IsNull {
            expr: inner,
            negated,
        } => Ok(Expr::IsNull {
            expr: Box::new(fix_expr_with_ctes(
                view_name,
                db_schema_name,
                inner,
                in_scope_ctes,
            )?),
            negated: *negated,
        }),
        Expr::Collate {
            expr: inner,
            collation,
        } => Ok(Expr::Collate {
            expr: Box::new(fix_expr_with_ctes(
                view_name,
                db_schema_name,
                inner,
                in_scope_ctes,
            )?),
            collation: collation.clone(),
        }),
        Expr::Cast {
            expr: inner,
            type_name,
        } => Ok(Expr::Cast {
            expr: Box::new(fix_expr_with_ctes(
                view_name,
                db_schema_name,
                inner,
                in_scope_ctes,
            )?),
            type_name: type_name.clone(),
        }),
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            let fixed_op = match operand {
                Some(op) => Some(Box::new(fix_expr_with_ctes(
                    view_name,
                    db_schema_name,
                    op,
                    in_scope_ctes,
                )?)),
                None => None,
            };
            let mut fixed_branches = Vec::with_capacity(branches.len());
            for (c, v) in branches {
                fixed_branches.push((
                    fix_expr_with_ctes(view_name, db_schema_name, c, in_scope_ctes)?,
                    fix_expr_with_ctes(view_name, db_schema_name, v, in_scope_ctes)?,
                ));
            }
            let fixed_else = match else_expr {
                Some(el) => Some(Box::new(fix_expr_with_ctes(
                    view_name,
                    db_schema_name,
                    el,
                    in_scope_ctes,
                )?)),
                None => None,
            };
            Ok(Expr::Case {
                operand: fixed_op,
                branches: fixed_branches,
                else_expr: fixed_else,
            })
        }
        Expr::FunctionCall {
            name,
            distinct,
            args,
            filter,
            over,
        } => {
            let fixed_args = args.try_map_exprs(|e| {
                fix_expr_with_ctes(view_name, db_schema_name, e, in_scope_ctes)
            })?;
            let fixed_filter = match filter {
                Some(f) => Some(Box::new(fix_expr_with_ctes(
                    view_name,
                    db_schema_name,
                    f,
                    in_scope_ctes,
                )?)),
                None => None,
            };
            let fixed_over = match over {
                Some(WindowRef::Name(wn)) => Some(WindowRef::Name(wn.clone())),
                Some(WindowRef::Spec(ws)) => Some(WindowRef::Spec(Box::new(
                    fix_window_spec_with_ctes(view_name, db_schema_name, ws, in_scope_ctes)?,
                ))),
                None => None,
            };
            Ok(Expr::FunctionCall {
                name: name.clone(),
                distinct: *distinct,
                args: fixed_args,
                filter: fixed_filter,
                over: fixed_over,
            })
        }
        Expr::Exists { subquery, negated } => Ok(Expr::Exists {
            subquery: Box::new(fix_select_with_ctes(
                view_name,
                db_schema_name,
                subquery,
                in_scope_ctes,
            )?),
            negated: *negated,
        }),
        Expr::Subquery(subquery) => Ok(Expr::Subquery(Box::new(fix_select_with_ctes(
            view_name,
            db_schema_name,
            subquery,
            in_scope_ctes,
        )?))),
        Expr::RowValue(es) => {
            let mut out = Vec::with_capacity(es.len());
            for e in es {
                out.push(fix_expr_with_ctes(
                    view_name,
                    db_schema_name,
                    e,
                    in_scope_ctes,
                )?);
            }
            Ok(Expr::RowValue(out))
        }
        Expr::Raise { action, message } => Ok(Expr::Raise {
            action: *action,
            message: match message {
                Some(m) => Some(Box::new(fix_expr_with_ctes(
                    view_name,
                    db_schema_name,
                    m,
                    in_scope_ctes,
                )?)),
                None => None,
            },
        }),
    }
}

fn fix_window_bound_with_ctes(
    view_name: &str,
    db_schema_name: &str,
    bound: &WindowFrameBound,
    in_scope_ctes: &[String],
) -> Result<WindowFrameBound> {
    match bound {
        WindowFrameBound::UnboundedPreceding => Ok(WindowFrameBound::UnboundedPreceding),
        WindowFrameBound::CurrentRow => Ok(WindowFrameBound::CurrentRow),
        WindowFrameBound::UnboundedFollowing => Ok(WindowFrameBound::UnboundedFollowing),
        WindowFrameBound::Preceding(e) => Ok(WindowFrameBound::Preceding(Box::new(
            fix_expr_with_ctes(view_name, db_schema_name, e, in_scope_ctes)?,
        ))),
        WindowFrameBound::Following(e) => Ok(WindowFrameBound::Following(Box::new(
            fix_expr_with_ctes(view_name, db_schema_name, e, in_scope_ctes)?,
        ))),
    }
}

fn fix_window_spec_with_ctes(
    view_name: &str,
    db_schema_name: &str,
    ws: &WindowSpec,
    in_scope_ctes: &[String],
) -> Result<WindowSpec> {
    let mut part = Vec::with_capacity(ws.partition_by.len());
    for pe in &ws.partition_by {
        part.push(fix_expr_with_ctes(
            view_name,
            db_schema_name,
            pe,
            in_scope_ctes,
        )?);
    }
    let mut ob_out = Vec::with_capacity(ws.order_by.len());
    for ob in &ws.order_by {
        ob_out.push(OrderByTerm {
            expr: fix_expr_with_ctes(view_name, db_schema_name, &ob.expr, in_scope_ctes)?,
            desc: ob.desc,
            nulls_last: ob.nulls_last,
        });
    }
    let frame = match &ws.frame {
        Some(f) => Some(WindowFrame {
            units: f.units,
            start: fix_window_bound_with_ctes(view_name, db_schema_name, &f.start, in_scope_ctes)?,
            end: fix_window_bound_with_ctes(view_name, db_schema_name, &f.end, in_scope_ctes)?,
            exclude: f.exclude,
        }),
        None => None,
    };
    Ok(WindowSpec {
        base_window: ws.base_window.clone(),
        partition_by: part,
        order_by: ob_out,
        frame,
    })
}

/// The statement `sqlite3InitOne()` builds the schema table from.
const SCHEMA_TABLE_SQL: &str = "CREATE TABLE x(type text,name text,tbl_name text,rootpage int,sql text)";

thread_local! {
    static SCHEMA_SQL_LENGTH_LIMIT: std::cell::Cell<i32> = const { std::cell::Cell::new(1_000_000_000) };
}

/// SQLITE_LIMIT_SQL_LENGTH of the connection running on this thread (set when it is
/// entered): the schema statements are parsed under it.
pub(crate) fn set_schema_sql_length_limit(limit: i32) {
    SCHEMA_SQL_LENGTH_LIMIT.with(|c| c.set(limit));
}

fn schema_sql_length_limit() -> i32 {
    SCHEMA_SQL_LENGTH_LIMIT.with(std::cell::Cell::get)
}

/// The (table, index, tnum) of the indexes linked to their tables while the schema loads
/// (sqlite3IndexHasDuplicateRootPage()), with ASCII-case-folded lookups.
#[derive(Default)]
struct LinkedIndexRoots {
    entries: Vec<(String, String, Pgno)>,
    /// the first entry of each (table, index)
    first: HashMap<(String, String), usize>,
    /// the index names of each (table, tnum)
    by_root: HashMap<(String, Pgno), Vec<String>>,
}

impl LinkedIndexRoots {
    fn push(&mut self, table: &str, index: &str, tnum: Pgno) {
        let (t, i) = (table.to_ascii_lowercase(), index.to_ascii_lowercase());
        self.first.entry((t.clone(), i.clone())).or_insert(self.entries.len());
        self.by_root.entry((t, tnum)).or_default().push(i);
        self.entries.push((table.to_owned(), index.to_owned(), tnum));
    }

    /// Another index of `table` has root page `tnum`.
    fn has_duplicate_root(&self, table: &str, index: &str, tnum: Pgno) -> bool {
        let i = index.to_ascii_lowercase();
        self.by_root
            .get(&(table.to_ascii_lowercase(), tnum))
            .is_some_and(|names| names.iter().any(|n| *n != i))
    }

    /// The first entry of (`table`, `index`) gets root page `tnum`.
    fn set_root(&mut self, table: &str, index: &str, tnum: Pgno) {
        let (t, i) = (table.to_ascii_lowercase(), index.to_ascii_lowercase());
        let Some(&pos) = self.first.get(&(t.clone(), i.clone())) else { return };
        let old = self.entries[pos].2;
        if let Some(names) = self.by_root.get_mut(&(t.clone(), old))
            && let Some(k) = names.iter().position(|n| *n == i)
        {
            names.swap_remove(k);
        }
        self.by_root.entry((t, tnum)).or_default().push(i);
        self.entries[pos].2 = tnum;
    }
}
