//! SQL a virtual-table module (or an application function) runs on the host connection while a
//! statement is running: the nested statements of `sqlite3_prepare`/`sqlite3_step` a C module
//! issues on its `sqlite3 *`.
#![forbid(unsafe_code)]

use sqliters_syntax::{
    TokenKind, dequote, is_empty_or_comment, split_first_statement, tokenize,
};
use sqliters_types::{ErrorCode, Result, SqliteError, Value};

use crate::exec_ctx::*;

/// Executes internal sub-SQL on behalf of a [`crate::vtab::CoreVTabHostContext`] callback
/// within the outer statement's active transaction and statement subsavepoint. (The SQL an
/// application function runs while a statement runs is not here: it is an ordinary
/// prepare/step on the connection, `ScopedScalarSession`.)
pub fn execute_internal_vtab_sql(
    ctx: &mut ExecContext<'_>,
    sql: &str,
    params: &[Value],
) -> Result<usize> {
    execute_internal_vtab_sql_impl(ctx, sql, params, false, false)
}

/// [`execute_internal_vtab_sql`] for a statement the module steps the way a C module steps a
/// statement it prepared on the host connection: when it halts, its row count becomes
/// `changes()` and is added to `total_changes()` (`sqlite3VdbeHalt` -> `sqlite3VdbeSetChanges`),
/// and the rowid of an insert it made stays in `last_insert_rowid()`.
pub fn execute_internal_vtab_sql_counted(
    ctx: &mut ExecContext<'_>,
    sql: &str,
    params: &[Value],
) -> Result<usize> {
    execute_internal_vtab_sql_counted_mode(ctx, sql, params, false)
}

pub(crate) fn execute_internal_vtab_sql_counted_mode(
    ctx: &mut ExecContext<'_>,
    sql: &str,
    params: &[Value],
    ordinary_only: bool,
) -> Result<usize> {
    execute_internal_vtab_sql_impl(ctx, sql, params, true, ordinary_only)
}

/// A nested module statement that changed `n` rows has halted (`sqlite3VdbeSetChanges`):
/// `db->nChange = n; db->nTotalChange += n`. The total is kept apart from the rows of the
/// outer statement because C does not take it back when the outer statement fails.
#[inline]
pub(crate) fn note_nested_statement_changes(ctx: &mut ExecContext<'_>, n: u64) {
    ctx.inner.runtime.last_changes = n;
    ctx.inner.runtime.nested_changes += n;
}

/// Lightweight token-level classification of a single module SQL statement (no AST).
enum ModuleStmtKind {
    Supported,
    Pragma {
        schema: Option<String>,
        name: String,
        has_value: bool,
    },
    Unsupported(String),
}

fn classify_module_sql(sql: &str) -> Result<Option<ModuleStmtKind>> {
    let tokens = tokenize(sql)?;
    let toks: Vec<&sqliters_syntax::Token<'_>> = tokens
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Semi | TokenKind::Eof))
        .collect();
    let Some(first) = toks.first() else {
        return Ok(None);
    };
    let kind = match first.kind {
        TokenKind::Select
        | TokenKind::Values
        | TokenKind::With
        | TokenKind::Insert
        | TokenKind::Replace
        | TokenKind::Update
        | TokenKind::Delete
        | TokenKind::Explain
        | TokenKind::Alter
        | TokenKind::Savepoint
        | TokenKind::Release
        | TokenKind::Rollback => ModuleStmtKind::Supported,
        TokenKind::Create => {
            let mut i = 1;
            if toks.get(i).is_some_and(|t| t.kind == TokenKind::Temp) {
                i += 1;
            }
            if toks.get(i).is_some_and(|t| t.kind == TokenKind::Unique) {
                i += 1;
            }
            match toks.get(i).map(|t| t.kind) {
                Some(TokenKind::Table | TokenKind::Index) => ModuleStmtKind::Supported,
                _ => ModuleStmtKind::Unsupported("Create".to_owned()),
            }
        }
        TokenKind::Drop => match toks.get(1).map(|t| t.kind) {
            Some(TokenKind::Table) => ModuleStmtKind::Supported,
            _ => ModuleStmtKind::Unsupported("Drop".to_owned()),
        },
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
            let has_value = toks
                .get(i)
                .is_some_and(|t| matches!(t.kind, TokenKind::Eq | TokenKind::Lp));
            ModuleStmtKind::Pragma {
                schema,
                name,
                has_value,
            }
        }
        _ => ModuleStmtKind::Unsupported(first.text.to_owned()),
    };
    Ok(Some(kind))
}

fn is_module_kind_runnable(kind: &ModuleStmtKind) -> bool {
    match kind {
        ModuleStmtKind::Supported => true,
        ModuleStmtKind::Pragma {
            name, has_value, ..
        } => {
            [
                "data_version",
                "table_info",
                "table_xinfo",
                "index_list",
                "index_info",
                "index_xinfo",
                "foreign_key_list",
                "database_list",
                "page_count",
                "table_list",
            ]
            .iter()
            .any(|n| name.eq_ignore_ascii_case(n))
                || (!*has_value && !name.eq_ignore_ascii_case("shrink_memory"))
        }
        ModuleStmtKind::Unsupported(_) => false,
    }
}

fn module_kind_not_run(kind: &ModuleStmtKind) -> SqliteError {
    let label = match kind {
        ModuleStmtKind::Pragma { name, .. } => format!("Pragma {}", name.to_ascii_lowercase()),
        ModuleStmtKind::Unsupported(k) => k.clone(),
        ModuleStmtKind::Supported => "Statement".to_owned(),
    };
    SqliteError::new(ErrorCode::Error, format!("not ported: module sql: {label}"))
}

pub(crate) fn execute_internal_vtab_sql_impl(
    ctx: &mut ExecContext<'_>,
    sql: &str,
    params: &[Value],
    counted: bool,
    ordinary_only: bool,
) -> Result<usize> {
    ctx.inner.db_set.vtab_registry_mut().internal_sql_depth += 1;
    let prepared_functions = ctx.prepared_functions.take();
    // (sqlite3_prepare_v3(..., SQLITE_PREPARE_NO_VTAB): build.c:442, 465 refuse a virtual table
    // in C's generator; the statement runs with the flag too)
    let _no_vtab = ordinary_only.then(|| {
        crate::cgen::ModulePrepFlagsScope::enter(
            u32::from(crate::cgen::module_prep_flags())
                | sqliters_codegen::consts::SQLITE_PREPARE_NO_VTAB as u32,
        )
    });
    let prepare = |ctx: &mut ExecContext<'_>, stmt_sql: &str| {
        if ordinary_only {
            crate::vdbe_host::module_statement_prepare_check(ctx, stmt_sql).map_err(|e| {
                // RTree's persistent shadow statements return the result of sqlite3_reset
                // from xUpdate without supplying the nested preparation message.
                if e.code == ErrorCode::Error {
                    SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str())
                } else {
                    e
                }
            })
        } else {
            // (C connects a virtual table while it codes the statement: the nested prepare
            // of the statement that runs next)
            Ok(())
        }
    };
    let res = (|| {
        // Fast path: a kept single-statement module program matching the active connection key
        // (including `SQLITE_PREPARE_NO_VTAB` when `ordinary_only` is set) runs directly without
        // re-tokenizing or re-preparing.
        {
            let prev_last_changes = ctx.inner.runtime.last_changes;
            let prev_total_changes = ctx.inner.runtime.total_changes;
            let prev_last_rowid = ctx.inner.runtime.last_insert_rowid;
            let mut mode = crate::vdbe_host::ModuleExecMode::Discard;
            if let Some(kept) = crate::vdbe_host::run_kept_module_statement_mode(
                ctx,
                sql,
                params,
                &mut mode,
            ) {
                ctx.inner.runtime.total_changes = prev_total_changes;
                if counted {
                    return match kept {
                        Ok(n) => {
                            note_nested_statement_changes(ctx, n);
                            Ok(n as usize)
                        }
                        Err(e) => {
                            ctx.inner.runtime.last_changes = 0;
                            Err(e)
                        }
                    };
                }
                ctx.inner.runtime.last_changes = prev_last_changes;
                ctx.inner.runtime.last_insert_rowid = prev_last_rowid;
                return kept.map(|n| n as usize);
            }
        }
        let (first_sql, first_tail) = split_first_statement(sql);
        if is_empty_or_comment(first_sql) && is_empty_or_comment(first_tail) {
            return Ok(0);
        }
        if is_empty_or_comment(first_tail) {
            let Some(kind) = classify_module_sql(first_sql)? else {
                return Ok(0);
            };
            prepare(ctx, first_sql)?;
            let prev_last_changes = ctx.inner.runtime.last_changes;
            let prev_total_changes = ctx.inner.runtime.total_changes;
            let prev_last_rowid = ctx.inner.runtime.last_insert_rowid;
            ctx.inner.runtime.last_changes = 0;
            // (a query or a row change of the module: C's program on the machine)
            let mut mode = crate::vdbe_host::ModuleExecMode::Discard;
            let machine = if is_module_kind_runnable(&kind) {
                crate::vdbe_host::run_module_statement_mode(ctx, sql, params, &mut mode)
            } else {
                None
            };
            let run_res = match machine {
                Some(r) => r.map(|n| {
                    ctx.inner.runtime.last_changes = n;
                    QueryOutput::default()
                }),
                None => Err(module_kind_not_run(&kind)),
            };
            let sub_changes = ctx.inner.runtime.last_changes as usize;
            ctx.inner.runtime.total_changes = prev_total_changes;
            if counted {
                match run_res {
                    Ok(_) => note_nested_statement_changes(ctx, sub_changes as u64),
                    Err(e) => {
                        ctx.inner.runtime.last_changes = 0;
                        return Err(e);
                    }
                }
                return Ok(sub_changes);
            }
            ctx.inner.runtime.last_changes = prev_last_changes;
            ctx.inner.runtime.last_insert_rowid = prev_last_rowid;
            run_res?;
            Ok(sub_changes)
        } else {
            let mut total_changes = 0usize;
            let mut rest = sql;
            while !rest.trim().is_empty() {
                let (stmt_sql, tail) = split_first_statement(rest);
                rest = tail;
                if is_empty_or_comment(stmt_sql) {
                    continue;
                }
                let Some(kind) = classify_module_sql(stmt_sql)? else {
                    continue;
                };
                prepare(ctx, stmt_sql)?;
                let prev_last_changes = ctx.inner.runtime.last_changes;
                let prev_total_changes = ctx.inner.runtime.total_changes;
                let prev_last_rowid = ctx.inner.runtime.last_insert_rowid;
                ctx.inner.runtime.last_changes = 0;
                // (sqlite3_exec(): each statement of the text is prepared and run on its own,
                // C's program on the machine)
                let machine = if is_module_kind_runnable(&kind) {
                    crate::vdbe_host::run_module_statement(ctx, stmt_sql, params)
                } else {
                    None
                };
                let run_res = match machine {
                    Some(r) => r.map(|(_, n)| {
                        ctx.inner.runtime.last_changes = n;
                        QueryOutput::default()
                    }),
                    None => Err(module_kind_not_run(&kind)),
                };
                let sub_changes = ctx.inner.runtime.last_changes as usize;
                ctx.inner.runtime.last_changes = prev_last_changes;
                ctx.inner.runtime.total_changes = prev_total_changes;
                ctx.inner.runtime.last_insert_rowid = prev_last_rowid;
                run_res?;
                total_changes += sub_changes;
            }
            Ok(total_changes)
        }
    })();
    ctx.prepared_functions = prepared_functions;
    ctx.inner.db_set.vtab_registry_mut().internal_sql_depth = ctx
        .inner
        .db_set
        .vtab_registry()
        .internal_sql_depth
        .saturating_sub(1);
    res
}

/// Fast path for `VTabHostContext::query_sql_first_pointer` (`sqlite3_value_pointer`).
pub fn query_internal_vtab_sql_first_pointer(
    ctx: &mut ExecContext<'_>,
    sql: &str,
    params: &[Value],
) -> Result<Option<sqliters_types::RuntimePointer>> {
    ctx.inner.db_set.vtab_registry_mut().internal_sql_depth += 1;
    let prepared_functions = ctx.prepared_functions.take();
    let res = (|| {
        let prev = (
            ctx.inner.runtime.last_changes,
            ctx.inner.runtime.total_changes,
            ctx.inner.runtime.last_insert_rowid,
        );
        let (first_sql, _) = split_first_statement(sql);
        let Some(kind) = classify_module_sql(first_sql)? else {
            return Ok(None);
        };
        if !is_module_kind_runnable(&kind) {
            return Err(module_kind_not_run(&kind));
        }
        let mut mode = crate::vdbe_host::ModuleExecMode::FirstPointer(None);
        let machine = crate::vdbe_host::run_module_statement_mode(ctx, sql, params, &mut mode);
        ctx.inner.runtime.last_changes = prev.0;
        ctx.inner.runtime.total_changes = prev.1;
        ctx.inner.runtime.last_insert_rowid = prev.2;
        match machine {
            Some(r) => {
                r?;
                let crate::vdbe_host::ModuleExecMode::FirstPointer(v) = mode else { unreachable!() };
                Ok(v)
            }
            None => Err(module_kind_not_run(&kind)),
        }
    })();
    ctx.prepared_functions = prepared_functions;
    ctx.inner.db_set.vtab_registry_mut().internal_sql_depth = ctx
        .inner
        .db_set
        .vtab_registry()
        .internal_sql_depth
        .saturating_sub(1);
    res
}

/// Zero-allocation fast path for `VTabHostContext::query_sql_first_int_flags`.
pub fn query_internal_vtab_sql_first_int(
    ctx: &mut ExecContext<'_>,
    sql: &str,
    params: &[Value],
) -> Result<Option<i64>> {
    ctx.inner.db_set.vtab_registry_mut().internal_sql_depth += 1;
    let prepared_functions = ctx.prepared_functions.take();
    let res = (|| {
        let prev = (
            ctx.inner.runtime.last_changes,
            ctx.inner.runtime.total_changes,
            ctx.inner.runtime.last_insert_rowid,
        );
        let mut mode = crate::vdbe_host::ModuleExecMode::FirstInt(None);
        if let Some(kept) = crate::vdbe_host::run_kept_module_statement_mode(ctx, sql, params, &mut mode) {
            ctx.inner.runtime.last_changes = prev.0;
            ctx.inner.runtime.total_changes = prev.1;
            ctx.inner.runtime.last_insert_rowid = prev.2;
            kept?;
            let crate::vdbe_host::ModuleExecMode::FirstInt(v) = mode else { unreachable!() };
            return Ok(v);
        }
        let (first_sql, _) = split_first_statement(sql);
        let Some(kind) = classify_module_sql(first_sql)? else {
            return Ok(None);
        };
        if !is_module_kind_runnable(&kind) {
            return Err(module_kind_not_run(&kind));
        }
        let mut mode = crate::vdbe_host::ModuleExecMode::FirstInt(None);
        let machine = crate::vdbe_host::run_module_statement_mode(ctx, sql, params, &mut mode);
        ctx.inner.runtime.last_changes = prev.0;
        ctx.inner.runtime.total_changes = prev.1;
        ctx.inner.runtime.last_insert_rowid = prev.2;
        match machine {
            Some(r) => {
                r?;
                let crate::vdbe_host::ModuleExecMode::FirstInt(v) = mode else { unreachable!() };
                Ok(v)
            }
            None => Err(module_kind_not_run(&kind)),
        }
    })();
    ctx.prepared_functions = prepared_functions;
    ctx.inner.db_set.vtab_registry_mut().internal_sql_depth = ctx
        .inner
        .db_set
        .vtab_registry()
        .internal_sql_depth
        .saturating_sub(1);
    res
}

/// Zero-allocation fast path for `VTabHostContext::query_sql_first_blob_flags`.
pub fn query_internal_vtab_sql_first_blob(
    ctx: &mut ExecContext<'_>,
    sql: &str,
    params: &[Value],
    out: &mut Vec<u8>,
) -> Result<bool> {
    ctx.inner.db_set.vtab_registry_mut().internal_sql_depth += 1;
    let prepared_functions = ctx.prepared_functions.take();
    let res = (|| {
        let prev = (
            ctx.inner.runtime.last_changes,
            ctx.inner.runtime.total_changes,
            ctx.inner.runtime.last_insert_rowid,
        );
        let mut mode = crate::vdbe_host::ModuleExecMode::FirstBlob(out, false);
        if let Some(kept) = crate::vdbe_host::run_kept_module_statement_mode(ctx, sql, params, &mut mode) {
            ctx.inner.runtime.last_changes = prev.0;
            ctx.inner.runtime.total_changes = prev.1;
            ctx.inner.runtime.last_insert_rowid = prev.2;
            kept?;
            let crate::vdbe_host::ModuleExecMode::FirstBlob(_, found) = mode else { unreachable!() };
            return Ok(found);
        }
        let crate::vdbe_host::ModuleExecMode::FirstBlob(out, _) = mode else { unreachable!() };
        let (first_sql, _) = split_first_statement(sql);
        let Some(kind) = classify_module_sql(first_sql)? else {
            out.clear();
            return Ok(false);
        };
        if !is_module_kind_runnable(&kind) {
            return Err(module_kind_not_run(&kind));
        }
        let mut mode = crate::vdbe_host::ModuleExecMode::FirstBlob(out, false);
        let machine = crate::vdbe_host::run_module_statement_mode(ctx, sql, params, &mut mode);
        ctx.inner.runtime.last_changes = prev.0;
        ctx.inner.runtime.total_changes = prev.1;
        ctx.inner.runtime.last_insert_rowid = prev.2;
        match machine {
            Some(r) => {
                r?;
                let crate::vdbe_host::ModuleExecMode::FirstBlob(_, found) = mode else { unreachable!() };
                Ok(found)
            }
            None => Err(module_kind_not_run(&kind)),
        }
    })();
    ctx.prepared_functions = prepared_functions;
    ctx.inner.db_set.vtab_registry_mut().internal_sql_depth = ctx
        .inner
        .db_set
        .vtab_registry()
        .internal_sql_depth
        .saturating_sub(1);
    res
}

/// Executes an internal sub-query on behalf of a [`crate::vtab::CoreVTabHostContext`] callback.
pub fn query_internal_vtab_sql(
    ctx: &mut ExecContext<'_>,
    sql: &str,
    params: &[Value],
) -> Result<Vec<Vec<Value>>> {
    ctx.inner.db_set.vtab_registry_mut().internal_sql_depth += 1;
    let prepared_functions = ctx.prepared_functions.take();
    let res = (|| {
        // (a statement the module kept: run again, not parsed and prepared again)
        let prev = (
            ctx.inner.runtime.last_changes,
            ctx.inner.runtime.total_changes,
            ctx.inner.runtime.last_insert_rowid,
        );
        if let Some(kept) = crate::vdbe_host::run_kept_module_statement(ctx, sql, params) {
            ctx.inner.runtime.last_changes = prev.0;
            ctx.inner.runtime.total_changes = prev.1;
            ctx.inner.runtime.last_insert_rowid = prev.2;
            return kept.map(|(rows, _)| rows);
        }
        let (first_sql, _) = split_first_statement(sql);
        let Some(kind) = classify_module_sql(first_sql)? else {
            return Ok(Vec::new());
        };
        if let ModuleStmtKind::Pragma {
            schema: None,
            ref name,
            has_value: false,
        } = kind
            && name.eq_ignore_ascii_case("function_list")
        {
            // pragmaVtabFilter prepares this statement against the current
            // connection, outside the authorization context of its caller.
            use crate::driver::{AuthorizerAction, AuthorizerResult};
            // (auth.c:228: the call is made under the recursive db->mutex, so a scoped
            // authorizer is lent the connection as it is at prepare time)
            let decision = match ctx.inner.authorizer.scoped() {
                Some(cb) => {
                    let shared = ctx.shared.arc();
                    ctx.inner.publish(&shared);
                    let outcome = crate::execution_context::catch_infallible_callback_panic(
                        "authorizer",
                        || {
                            cb(
                                &mut crate::ScopedScalarSession {
                                    shared: &shared,
                                    inner: &mut *ctx.inner,
                                },
                                AuthorizerAction::Pragma,
                                Some(name),
                                None,
                                None,
                                None,
                            )
                        },
                    );
                    crate::driver::AuthorizerSlot::decision(Some(outcome))?
                }
                None => ctx
                    .inner
                    .authorizer
                    .check(AuthorizerAction::Pragma, Some(name), None, None, None)?,
            };
            if decision == AuthorizerResult::Ignore {
                return Ok(Vec::new());
            }
        }
        // A PRAGMA whose result C's code generator computes while preparing it (a constant
        // result row): the nested statement returns that row, as the direct one does.
        if let ModuleStmtKind::Pragma {
            ref name,
            has_value: false,
            ..
        } = kind
            && sqliters_codegen::pragma::prepare_constant(name)
            && let Some(program) = crate::cgen::prepare_nested_pragma_program(ctx, sql)
            && let Some(rows) = constant_pragma_rows(&program)
        {
            return Ok(rows);
        }
        let prev_last_changes = ctx.inner.runtime.last_changes;
        let prev_total_changes = ctx.inner.runtime.total_changes;
        let prev_last_rowid = ctx.inner.runtime.last_insert_rowid;
        // (a query or a row change of the module: C's program on the machine)
        let machine = if is_module_kind_runnable(&kind) {
            crate::vdbe_host::run_module_statement(ctx, sql, params)
        } else {
            None
        };
        let run_res = match machine {
            Some(r) => r.map(|(rows, _)| QueryOutput {
                column_names: Vec::new(),
                rows,
            }),
            None => Err(module_kind_not_run(&kind)),
        };
        ctx.inner.runtime.last_changes = prev_last_changes;
        ctx.inner.runtime.total_changes = prev_total_changes;
        ctx.inner.runtime.last_insert_rowid = prev_last_rowid;
        Ok(run_res?.rows)
    })();
    ctx.prepared_functions = prepared_functions;
    ctx.inner.db_set.vtab_registry_mut().internal_sql_depth = ctx
        .inner
        .db_set
        .vtab_registry()
        .internal_sql_depth
        .saturating_sub(1);
    res
}

/// The result row of a PRAGMA program that only loads a constant into register 1 and returns
/// it (none for a program without a result column).
#[allow(non_upper_case_globals)]
pub(crate) fn constant_pragma_rows(
    program: &sqliters_vdbe::vdbeaux::Program,
) -> Option<Vec<Vec<Value>>> {
    use sqliters_vdbe::opcodes::{OP_Int64, OP_Integer, OP_String8};
    use sqliters_vdbe::vdbeaux::P4;
    if program.n_res_column == 0 {
        return Some(Vec::new());
    }
    let op = program
        .a_op
        .iter()
        .find(|op| matches!(op.opcode, OP_Integer | OP_Int64 | OP_String8) && op.p2 == 1)?;
    let value = match op.opcode {
        OP_Integer => Value::Integer(i64::from(op.p1)),
        OP_Int64 => Value::Integer(sqliters_vdbe::vdbeaux::int32_to_64(op.p1, op.p3)),
        _ => match &op.p4 {
            P4::Static(s) => Value::Text((*s).to_owned()),
            P4::Dynamic(s) => Value::Text(String::from_utf8(s.clone()).ok()?),
            _ => return None,
        },
    };
    Some(vec![vec![value]])
}

pub(crate) fn quote_shadow_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}
