//! Statement classification (`StmtCategory`, which statements load or need the schema), the
//! PRAGMA value helpers and the validity checks of CHECK constraints the Statement shell asks.
#![forbid(unsafe_code)]


use sqliters_pager::AutoVacuumMode;
use sqliters_syntax::{
    Expr, FunctionArgs, InsertStmt, PragmaValue, Stmt,
};
use sqliters_types::Value;

use crate::db_set::DatabaseSet;
use crate::execution_context::FunctionRegistry;

use crate::exec_ctx::*;

///Classify `stmt` into its execution lease category.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StmtCategory {
    /// `BEGIN`, `COMMIT`, `ROLLBACK`, `SAVEPOINT`, `RELEASE`
    Control,
    /// Pragmas / `ANALYZE` / `ATTACH` / `DETACH` that manage their own locks without a wrapper tx
    NoLockPragma,
    /// `SELECT`, `EXPLAIN`, and read-transaction `PRAGMA`s
    Read,
    /// `INSERT`, `UPDATE`, `DELETE`, DDL, `REINDEX`, and header-writing `PRAGMA`s
    Write,
    /// Streaming `PRAGMA [schema.]incremental_vacuum[(N)]`
    IncrementalVacuum,
    /// `VACUUM [schema] [INTO expr]`
    Vacuum,
}

/// Returns `true` when `stmt` must load `sqlite_schema` at `prepare` time (`PragFlg_NeedSchema` / `prepare.c`).
pub(crate) fn stmt_loads_schema_on_prepare(stmt: &Stmt) -> bool {
    if let Stmt::Explain { stmt: inner, .. } = stmt {
        return stmt_loads_schema_on_prepare(inner);
    }
    // attach.c:382 reads the schema before compiling ATTACH. On a fresh
    // connection this also loads the main database's text encoding.
    if matches!(stmt, Stmt::AttachDatabase { .. }) || stmt_requires_schema(stmt) {
        return true;
    }
    if matches!(stmt, Stmt::Pragma { name, value: None, .. } if name.eq_ignore_ascii_case("encoding")) {
        return true;
    }
    matches!(
        stmt,
        Stmt::Pragma { name, .. }
            if matches!(
                name.to_ascii_uppercase().as_str(),
                "AUTO_VACUUM" | "INCREMENTAL_VACUUM" | "DEFAULT_CACHE_SIZE" | "CACHE_SIZE" | "SYNCHRONOUS"
                    // (PragFlg_NeedSchema: pragma.c reads the schema before coding it)
                    | "TABLE_LIST"
            )
    )
}

/// Returns `true` when C's `sqlite3Pragma()` calls `sqlite3ReadSchema()` for `stmt` at prepare:
/// the pragmas whose `aPragmaName[]` entry has `PragFlg_NeedSchema` (`pragma.c` "Make sure the
/// database schema is loaded if the pragma requires that") and the query form of
/// `PRAGMA encoding` (`PragTyp_ENCODING`, `!zRight`). Used only for the state of C's connection
/// that the code generator port mirrors (`DB_SchemaLoaded`, `DBFLAG_EncodingFixed`).
pub(crate) fn c_pragma_reads_schema(stmt: &Stmt) -> bool {
    let Stmt::Pragma { name, value, .. } = stmt else {
        return false;
    };
    let n = name.to_ascii_lowercase();
    matches!(
        n.as_str(),
        "auto_vacuum"
            | "cache_size"
            | "default_cache_size"
            | "foreign_key_check"
            | "foreign_key_list"
            | "incremental_vacuum"
            | "index_info"
            | "index_list"
            | "index_xinfo"
            | "integrity_check"
            | "journal_mode"
            | "max_page_count"
            | "optimize"
            | "page_count"
            | "quick_check"
            | "stats"
            | "synchronous"
            | "table_info"
            | "table_list"
            | "table_xinfo"
            | "wal_checkpoint"
    ) || (n == "encoding" && value.is_none())
}

/// Returns `true` when `stmt` verifies `sqlite_schema` cookie on `step()` (`OP_Transaction` `P3 != 0`).
pub(crate) fn stmt_requires_schema(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Begin { .. }
        | Stmt::Commit
        | Stmt::Rollback { .. }
        | Stmt::Savepoint(_)
        | Stmt::Release(_)
        | Stmt::AttachDatabase { .. }
        | Stmt::DetachDatabase { .. } => false,
        Stmt::Pragma { name, value, .. } => match name.to_ascii_uppercase().as_str() {
            "TABLE_INFO" | "TABLE_XINFO" => value.is_some(),
            "INDEX_LIST" | "INDEX_INFO" | "FOREIGN_KEY_LIST" | "FOREIGN_KEY_CHECK"
            | "INTEGRITY_CHECK" | "QUICK_CHECK" | "WAL_CHECKPOINT" => true,
            _ => false,
        },
        _ => true,
    }
}

/// Parses `PRAGMA auto_vacuum = <val>` matching `getAutoVacuum` (`sqlite/src/pragma.c:125-132`).
pub(crate) fn parse_auto_vacuum_pragma(pv: &PragmaValue) -> AutoVacuumMode {
    match sqliters_codegen::pragma::get_auto_vacuum(&pragma_to_string(pv)) {
        1 => AutoVacuumMode::Full,
        2 => AutoVacuumMode::Incremental,
        _ => AutoVacuumMode::None,
    }
}

/// Parses `PRAGMA incremental_vacuum[(N) | = N]` matching `sqlite3GetInt32` in `pragma.c:856-859`:
/// omitted, non-integer, out-of-`i32`-range, or `<= 0` all map to `i32::MAX as u32` (`0x7fff_ffff`).
pub(crate) fn parse_incremental_vacuum_limit(value: Option<&PragmaValue>) -> u32 {
    let Some(pv) = value else {
        return i32::MAX as u32;
    };
    let parsed_i32: Option<i32> = match pv {
        PragmaValue::Integer(i) => i32::try_from(*i).ok(),
        PragmaValue::Ident(s) | PragmaValue::String(s) => s.trim().parse::<i32>().ok(),
    };
    match parsed_i32 {
        Some(n) if n > 0 => n as u32,
        _ => i32::MAX as u32,
    }
}

/// Classifies `stmt` into its execution lease category.
pub(crate) fn classify_stmt_category(stmt: &Stmt) -> StmtCategory {
    match stmt {
        Stmt::Begin { .. }
        | Stmt::Commit
        | Stmt::Rollback { .. }
        | Stmt::Savepoint(_)
        | Stmt::Release(_) => StmtCategory::Control,
        Stmt::AttachDatabase { .. } | Stmt::DetachDatabase { .. } => StmtCategory::NoLockPragma,
        Stmt::Vacuum { .. } => StmtCategory::Vacuum,
        Stmt::Select(_) | Stmt::Explain { .. } => StmtCategory::Read,
        Stmt::Pragma { name, value, .. } => match name.to_ascii_uppercase().as_str() {
            "TABLE_INFO" | "TABLE_XINFO" if value.is_none() => StmtCategory::NoLockPragma,
            "INTEGRITY_CHECK" | "QUICK_CHECK" | "PAGE_COUNT" | "MAX_PAGE_COUNT"
            | "FREELIST_COUNT" | "FOREIGN_KEY_LIST" | "FOREIGN_KEY_CHECK" | "TABLE_INFO"
            | "TABLE_XINFO" | "INDEX_LIST" | "INDEX_INFO" | "INDEX_XINFO" | "DATA_VERSION"
            | "TABLE_LIST" => StmtCategory::Read,
            "INCREMENTAL_VACUUM" => StmtCategory::IncrementalVacuum,
            "USER_VERSION" | "APPLICATION_ID" | "DEFAULT_CACHE_SIZE" | "SCHEMA_VERSION" => {
                if value.is_some() {
                    StmtCategory::Write
                } else {
                    StmtCategory::Read
                }
            }
            _ => StmtCategory::NoLockPragma,
        },
        Stmt::Insert(_)
        | Stmt::Update(_)
        | Stmt::Delete(_)
        | Stmt::CreateTable(_)
        | Stmt::CreateTableAs { .. }
        | Stmt::CreateVirtualTable { .. }
        | Stmt::CreateView(_)
        | Stmt::CreateTrigger(_)
        | Stmt::DropTable { .. }
        | Stmt::DropView { .. }
        | Stmt::DropTrigger { .. }
        | Stmt::CreateIndex(_)
        | Stmt::DropIndex { .. }
        | Stmt::AlterTable { .. }
        | Stmt::Reindex(_)
        | Stmt::Analyze(_) => StmtCategory::Write,
    }
}

pub(crate) fn is_check_pragma(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::Pragma { name, .. }
        if name.eq_ignore_ascii_case("integrity_check") || name.eq_ignore_ascii_case("quick_check"))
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

pub(crate) fn pragma_to_string(pv: &PragmaValue) -> String {
    match pv {
        PragmaValue::Integer(i) => i.to_string(),
        PragmaValue::Ident(s) | PragmaValue::String(s) => s.clone(),
    }
}

// ============================================================================
// Prepare-Time Static Semantic Validation & Column Metadata Inference (`prepare.c`)
// ============================================================================

/// `sqlite3ResolveSelfReference(.., NC_IsCheck, ..)` of `sqlite3EndTable`: resolveExprStep
/// visits a node before its operands and rejects host parameters and subqueries in a CHECK
/// constraint (`notValidImpl`: "%s prohibited in CHECK constraints").
pub(crate) fn check_constraint_not_valid(e: &Expr) -> Option<&'static str> {
    let any = |v: &[Expr]| v.iter().find_map(check_constraint_not_valid);
    match e {
        Expr::Bind(_) => Some("parameters"),
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } | Expr::InTable { .. } => {
            Some("subqueries")
        }
        Expr::Null | Expr::Bool(_) | Expr::Integer(_) | Expr::OversizedHex(_) | Expr::Float(_)
        | Expr::String(_) | Expr::Blob(_) | Expr::CurrentTimeKw(_) | Expr::Column(_) => None,
        Expr::Unary { expr, .. } | Expr::Collate { expr, .. } | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. } => check_constraint_not_valid(expr),
        Expr::Binary { left, right, .. } => {
            check_constraint_not_valid(left).or_else(|| check_constraint_not_valid(right))
        }
        Expr::Between { expr, low, high, .. } => check_constraint_not_valid(expr)
            .or_else(|| check_constraint_not_valid(low))
            .or_else(|| check_constraint_not_valid(high)),
        Expr::InList { expr, list, .. } => check_constraint_not_valid(expr).or_else(|| any(list)),
        Expr::Like { expr, pattern, escape, .. } => check_constraint_not_valid(expr)
            .or_else(|| check_constraint_not_valid(pattern))
            .or_else(|| escape.as_deref().and_then(check_constraint_not_valid)),
        Expr::Case { operand, branches, else_expr } => operand
            .as_deref()
            .and_then(check_constraint_not_valid)
            .or_else(|| {
                branches.iter().find_map(|(w, t)| {
                    check_constraint_not_valid(w).or_else(|| check_constraint_not_valid(t))
                })
            })
            .or_else(|| else_expr.as_deref().and_then(check_constraint_not_valid)),
        Expr::FunctionCall { args, filter, .. } => any(args.exprs())
            .or_else(|| match args {
                FunctionArgs::Ordered { order_by, .. } => {
                    order_by.iter().find_map(|t| check_constraint_not_valid(&t.expr))
                }
                _ => None,
            })
            .or_else(|| filter.as_deref().and_then(check_constraint_not_valid)),
        Expr::Raise { message, .. } => message.as_deref().and_then(check_constraint_not_valid),
        Expr::RowValue(v) => any(v),
    }
}


// ============================================================================
// Token-Aware SQL Rewriting for `ALTER TABLE` (`sqlite/src/alter.c`)
// ============================================================================

/// Decision trace only: C runs `xferOptimization` while it compiles an INSERT, so its decision
/// is on record even when the compilation fails afterwards (wrong number of columns, unknown
/// table). Called for an INSERT whose compilation failed for good.
#[allow(unused_variables)]
pub(crate) fn dtrace_xfer_decision_of_failed_compile(
    ins: &InsertStmt,
    db_set: &DatabaseSet,
    foreign_keys: bool,
    count_changes: bool,
) {
    #[allow(unexpected_cfgs)]
    {
        #[cfg(sqliters_dtrace)]
        {
            let Ok(Some((db_id, crate::db_set::ResolvedRelation::Table(tbl)))) =
                db_set.find_relation_in_set(&ins.table)
            else {
                return;
            };
            match xfer_optimization(
                ins,
                db_id,
                &tbl,
                false,
                db_set,
                foreign_keys,
                count_changes,
                ins.or_conflict,
            ) {
                Some(Ok(plan)) => {
                    sqliters_types::dtrace!(
                        "TR|xfd|go|dest={} src={} empty={}",
                        tbl.name,
                        plan.src_tbl.name,
                        u8::from(plan.needs_empty_dest)
                    );
                }
                Some(Err(why)) => {
                    sqliters_types::dtrace!("TR|xfd|no|why={}", why);
                }
                None => {}
            }
        }
    }
}

