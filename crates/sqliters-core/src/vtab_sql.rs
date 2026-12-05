//! SQL a virtual-table module (or an application function) runs on the host connection while a
//! statement is running: the nested statements of `sqlite3_prepare`/`sqlite3_step` a C module
//! issues on its `sqlite3 *`.
#![forbid(unsafe_code)]

use std::sync::Arc;

use sqliters_syntax::{
    SelectStmt, Stmt, parse_one,
};
use sqliters_types::{
    DatabaseId, ErrorCode, Result, SqliteError, Value,
};

use crate::schema::{
    ViewSchema, fix_permanent_view_select,
    validate_view_no_parameters,
};

use crate::exec_ctx::*;

/// Executes internal sub-SQL on behalf of a [`crate::vtab::CoreVTabHostContext`] callback
/// within the outer statement's active transaction and statement subsavepoint.
/// The SQL access an application function gets while the core runs a statement (a Tcl
/// function that calls `db eval`): C runs the nested statement on the same connection,
/// inside the transaction of the running one, so it sees what that statement wrote so far.
/// A SELECT runs through the core's nested query; other statements stay refused.
pub(crate) struct NestedScopedSql<'a, 'c> {
    pub(crate) ctx: &'a mut ExecContext<'c>,
}

/// The parameters of `sql` numbered as sqlite3ExprAssignVarNumber numbers them (`?` the next
/// number, `?NNN` that number, a name its first number), with the value `bind` gives a name.
pub(crate) fn scoped_sql_parameters(sql: &str, bind: &mut dyn FnMut(&str) -> Option<Value>) -> Vec<Value> {
    let Ok(tokens) = sqliters_syntax::tokenize(sql) else { return Vec::new() };
    let mut names: Vec<(usize, String)> = Vec::new();
    let mut n_var = 0usize;
    for token in tokens.iter().filter(|t| t.kind == sqliters_syntax::TokenKind::Variable) {
        let text = token.text;
        if text == "?" {
            n_var += 1;
        } else if let Some(number) = text.strip_prefix('?').and_then(|n| n.parse::<usize>().ok()) {
            n_var = n_var.max(number);
        } else if !names.iter().any(|(_, name)| name == text) {
            n_var += 1;
            names.push((n_var, text.to_owned()));
        }
    }
    let mut params = vec![Value::Null; n_var];
    for (index, name) in names {
        if let Some(value) = bind(&name) {
            params[index - 1] = value;
        }
    }
    params
}

impl crate::ScopedScalarSql for NestedScopedSql<'_, '_> {
    fn execute_one(
        &mut self,
        sql: &str,
        _first_row_only: bool,
        binding: &mut dyn FnMut(&str) -> Option<Value>,
    ) -> Result<(usize, crate::QueryResult)> {
        let (stmt, tail) = parse_one(sql)?;
        let consumed = sql.len() - tail.len();
        let text = &sql[..consumed];
        let mut result = crate::QueryResult { column_names: Vec::new(), rows: Vec::new() };
        match stmt {
            None => {}
            Some(Stmt::Select(_)) => {
                let params = scoped_sql_parameters(text, binding);
                result.rows = query_internal_vtab_sql(self.ctx, text, &params)?
                    .into_iter()
                    .map(crate::Row::new)
                    .collect();
            }
            // (a nested write needs its own statement journal, so that its failure rolls back
            // only its own changes: not done yet)
            Some(_) => {
                return Err(SqliteError::misuse(
                    "reentrant call into active Connection on the same thread",
                ));
            }
        }
        Ok((consumed, result))
    }
}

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
    ctx.runtime.last_changes = n;
    ctx.runtime.nested_changes += n;
}

/// A module statement the machine runs (F1.10): a query, a row change, the schema statements
/// of xCreate / xDestroy / xRename (CREATE TABLE, DROP TABLE, ALTER TABLE), `PRAGMA
/// data_version` (fts5's pDataVersion statement: OP_ReadCookie at run time) and the pragmas
/// that read the schema (pragma.c codes their rows from it while it prepares them). The
/// other pragmas stay on the core's path: a nested prepare does not apply the effects
/// their prepare has (cache_size, ...) yet.
pub(crate) fn is_module_dml_or_query(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::Select(_) | Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_)
        | Stmt::Explain { .. }
        | Stmt::CreateTable(_) | Stmt::DropTable { .. } | Stmt::AlterTable { .. }
        // (spellfix1's xCreate: sqlite3_exec("CREATE INDEX IF NOT EXISTS ..."))
        | Stmt::CreateIndex(_)
        | Stmt::Savepoint(_) | Stmt::Release(_) | Stmt::Rollback { .. })
        || matches!(stmt, Stmt::Pragma { name, .. } if [
            "data_version", "table_info", "table_xinfo", "index_list", "index_info", "index_xinfo",
            "foreign_key_list", "database_list", "page_count", "table_list",
        ].iter().any(|n| name.eq_ignore_ascii_case(n)))
        // (a pragma read without a value - the form of the pragma_* tables, pragma.c's
        // pragmaVtabFilter: its prepare changes nothing; PRAGMA shrink_memory does)
        || matches!(stmt, Stmt::Pragma { name, value: None, .. } if !name.eq_ignore_ascii_case("shrink_memory"))
}

/// SQLITERS_ROUTE_STATS: a module statement the core runs ("module sql: <kind>").
/// A module's statement C's generator made no program for (the core ran these; its executor
/// is gone, F1.12).
pub(crate) fn module_statement_not_run(stmt: &Stmt) -> SqliteError {
    let kind = format!("{stmt:?}");
    let kind = match stmt {
        Stmt::Pragma { name, .. } => format!("Pragma {}", name.to_ascii_lowercase()),
        _ => kind.split(['(', ' ', '{']).next().unwrap_or("").to_owned(),
    };
    SqliteError::new(ErrorCode::Error, format!("not ported: module sql: {kind}"))
}

pub(crate) fn execute_internal_vtab_sql_impl(
    ctx: &mut ExecContext<'_>,
    sql: &str,
    params: &[Value],
    counted: bool,
    ordinary_only: bool,
) -> Result<usize> {
    ctx.db_set.vtab_registry_mut().internal_sql_depth += 1;
    let prepared_functions = std::mem::replace(&mut ctx.functions, ctx.current_functions);
    // (sqlite3_prepare_v3(..., SQLITE_PREPARE_NO_VTAB): build.c:442, 465 refuse a virtual table
    // in C's generator; the statement runs with the flag too)
    let _no_vtab = ordinary_only.then(|| {
        crate::cgen::ModulePrepFlagsScope::enter(
            u32::from(crate::cgen::module_prep_flags()) | sqliters_codegen::consts::SQLITE_PREPARE_NO_VTAB as u32,
        )
    });
    let prepare = |ctx: &mut ExecContext<'_>, stmt: &Stmt, stmt_sql: &str| {
        let _ = stmt;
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
    let res = (|| match ctx
        .db_set
        .vtab_registry_mut()
        .get_or_parse_single_sub_sql(sql)?
    {
        crate::vtab::CachedSubSql::Empty => Ok(0),
        crate::vtab::CachedSubSql::Single(stmt_arc) => {
            prepare(ctx, &stmt_arc, sql)?;
            let prev_last_changes = ctx.runtime.last_changes;
            let prev_total_changes = ctx.runtime.total_changes;
            let prev_last_rowid = ctx.runtime.last_insert_rowid;
            ctx.runtime.last_changes = 0;
            // (a query or a row change of the module: C's program on the machine)
            let machine = if is_module_dml_or_query(&stmt_arc) {
                crate::vdbe_host::run_module_statement(ctx, sql, params)
            } else {
                None
            };
            let run_res = match machine {
                Some(r) => r.map(|(_, n)| {
                    ctx.runtime.last_changes = n;
                    QueryOutput::default()
                }),
                None => {
                    Err(module_statement_not_run(&stmt_arc))
                }
            };
            let sub_changes = ctx.runtime.last_changes as usize;
            ctx.runtime.total_changes = prev_total_changes;
            if counted {
                match run_res {
                    Ok(_) => note_nested_statement_changes(ctx, sub_changes as u64),
                    Err(e) => {
                        ctx.runtime.last_changes = 0;
                        return Err(e);
                    }
                }
                return Ok(sub_changes);
            }
            ctx.runtime.last_changes = prev_last_changes;
            ctx.runtime.last_insert_rowid = prev_last_rowid;
            run_res?;
            Ok(sub_changes)
        }
        crate::vtab::CachedSubSql::Multi => {
            let mut total_changes = 0usize;
            let mut rest = sql;
            while !rest.trim().is_empty() {
                let rest_before = rest;
                let (opt_stmt, tail) = parse_one(rest)?;
                rest = tail;
                let Some(stmt) = opt_stmt else {
                    continue;
                };
                let stmt_sql = &sql[sql.len() - rest_before.len()..sql.len() - rest.len()];
                prepare(ctx, &stmt, stmt_sql)?;
                let prev_last_changes = ctx.runtime.last_changes;
                let prev_total_changes = ctx.runtime.total_changes;
                let prev_last_rowid = ctx.runtime.last_insert_rowid;
                ctx.runtime.last_changes = 0;
                // (sqlite3_exec(): each statement of the text is prepared and run on its own,
                // C's program on the machine)
                let machine = if is_module_dml_or_query(&stmt) {
                    crate::vdbe_host::run_module_statement(ctx, stmt_sql, params)
                } else {
                    None
                };
                let run_res = match machine {
                    Some(r) => r.map(|(_, n)| {
                        ctx.runtime.last_changes = n;
                        QueryOutput::default()
                    }),
                    None => {
                        Err(module_statement_not_run(&stmt))
                    }
                };
                let sub_changes = ctx.runtime.last_changes as usize;
                ctx.runtime.last_changes = prev_last_changes;
                ctx.runtime.total_changes = prev_total_changes;
                ctx.runtime.last_insert_rowid = prev_last_rowid;
                run_res?;
                total_changes += sub_changes;
            }
            Ok(total_changes)
        }
    })();
    ctx.functions = prepared_functions;
    ctx.db_set.vtab_registry_mut().internal_sql_depth = ctx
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
    ctx.db_set.vtab_registry_mut().internal_sql_depth += 1;
    let prepared_functions = std::mem::replace(&mut ctx.functions, ctx.current_functions);
    let res = (|| {
        // (a statement the module kept: run again, not parsed and prepared again)
        let prev = (ctx.runtime.last_changes, ctx.runtime.total_changes, ctx.runtime.last_insert_rowid);
        if let Some(kept) = crate::vdbe_host::run_kept_module_statement(ctx, sql, params) {
            ctx.runtime.last_changes = prev.0;
            ctx.runtime.total_changes = prev.1;
            ctx.runtime.last_insert_rowid = prev.2;
            return kept.map(|(rows, _)| rows);
        }
        let stmt_arc = match ctx
            .db_set
            .vtab_registry_mut()
            .get_or_parse_single_sub_sql(sql)?
        {
            crate::vtab::CachedSubSql::Single(s) => s,
            crate::vtab::CachedSubSql::Empty => return Ok(Vec::new()),
            crate::vtab::CachedSubSql::Multi => {
                let (opt_stmt, _) = parse_one(sql)?;
                let Some(stmt) = opt_stmt else {
                    return Ok(Vec::new());
                };
                Arc::new(stmt)
            }
        };
        if let Stmt::Pragma { schema: None, name, value: None } = stmt_arc.as_ref()
            && name.eq_ignore_ascii_case("function_list")
        {
            // pragmaVtabFilter prepares this statement against the current
            // connection, outside the authorization context of its caller.
            use crate::driver::{AuthorizerAction, AuthorizerResult};
            let decision = ctx.authorizer.check(
                AuthorizerAction::Pragma, Some(name), None, None, None,
            )?;
            if decision == AuthorizerResult::Ignore {
                return Ok(Vec::new());
            }
        }
        // A PRAGMA whose result C's code generator computes while preparing it (a constant
        // result row): the nested statement returns that row, as the direct one does.
        if let Stmt::Pragma { name, value: None, .. } = stmt_arc.as_ref()
            && sqliters_codegen::pragma::prepare_constant(name)
            && let Some(program) = crate::cgen::prepare_nested_pragma_program(ctx, sql)
            && let Some(rows) = constant_pragma_rows(&program)
        {
            return Ok(rows);
        }
        let prev_last_changes = ctx.runtime.last_changes;
        let prev_total_changes = ctx.runtime.total_changes;
        let prev_last_rowid = ctx.runtime.last_insert_rowid;
        // (a query or a row change of the module: C's program on the machine)
        let machine = if is_module_dml_or_query(&stmt_arc) {
            crate::vdbe_host::run_module_statement(ctx, sql, params)
        } else {
            None
        };
        if machine.is_none() {
        }
        let run_res = match machine {
            Some(r) => r.map(|(rows, _)| QueryOutput { column_names: Vec::new(), rows }),
            None => Err(module_statement_not_run(&stmt_arc)),
        };
        ctx.runtime.last_changes = prev_last_changes;
        ctx.runtime.total_changes = prev_total_changes;
        ctx.runtime.last_insert_rowid = prev_last_rowid;
        Ok(run_res?.rows)
    })();
    ctx.functions = prepared_functions;
    ctx.db_set.vtab_registry_mut().internal_sql_depth = ctx
        .db_set
        .vtab_registry()
        .internal_sql_depth
        .saturating_sub(1);
    res
}

/// The result row of a PRAGMA program that only loads a constant into register 1 and returns
/// it (none for a program without a result column).
#[allow(non_upper_case_globals)]
pub(crate) fn constant_pragma_rows(program: &sqliters_vdbe::vdbeaux::Program) -> Option<Vec<Vec<Value>>> {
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

// ============================================================================
// Relational SELECT Engine (Joins, CTEs, Aggregates, Compounds, Subqueries)
// ============================================================================

pub(crate) fn prepare_fixed_view_select(
    db_id: DatabaseId,
    schema_name: &str,
    view: &ViewSchema,
) -> Result<SelectStmt> {
    validate_view_no_parameters(&view.select)?;
    if db_id != DatabaseId::TEMP {
        fix_permanent_view_select(&view.name, schema_name, &view.select)
    } else {
        Ok(view.select.clone())
    }
}

