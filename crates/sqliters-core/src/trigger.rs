//! Trigger catalog descriptors, `SchemaFixer` schema-isolation pinning, `RAISE()` scope guards,
//! and static DDL validation (`sqlite/src/trigger.c` and `sqlite/src/attach.c`).
#![forbid(unsafe_code)]

use sqliters_syntax::{
    ColumnRef, CommonTableExpr, DeleteStmt, Expr, FromClause,
    IndexedColumn, InsertSource, InsertStmt, JoinClause, JoinConstraint, LimitClause,
    OrderByTerm, QualifiedName, ResultColumn, SelectBody, SelectCore, SelectStmt, SetAssignment,
    TableOrSubquery, TriggerEvent, TriggerStep, TriggerTiming, UpdateStmt, UpsertAction,
    UpsertClause, UpsertTarget, WindowFrame, WindowFrameBound, WindowRef, WindowSpec,
};
use sqliters_types::{ErrorCode, Result, SqliteError};

use crate::db_set::SchemaInstanceId;
use crate::ast_window::is_window_bound_constant;

/// Default `SQLITE_LIMIT_TRIGGER_STEPS` (`SQLITE_MAX_TRIGGER_STEPS` in `sqliteLimit.h`).
pub const SQLITE_MAX_TRIGGER_STEPS: usize = 65_000;

/// Default `SQLITE_LIMIT_TRIGGER_DEPTH` (`SQLITE_MAX_TRIGGER_DEPTH` in `sqliteLimit.h`).
pub const SQLITE_MAX_TRIGGER_DEPTH: usize = 1_000;

/// Parsed trigger entry from `sqlite_schema` / `sqlite_temp_schema` (`type = 'trigger'`, `rootpage = 0`).
#[derive(Debug, Clone)]
pub struct TriggerSchema {
    pub schema_rowid: i64,
    pub name: String,
    pub tbl_name: String,
    /// Explicit schema qualifier written on `ON <schema>.<table>`, if any (used when resolving `TEMP` triggers).
    pub on_table_schema: Option<String>,
    /// Resolved target schema instance for `TEMP` triggers (`Trigger::pTabSchema` in `sqliteInt.h`).
    pub target_schema_instance_id: Option<SchemaInstanceId>,
    /// `true` when `detach_temp_triggers` redirected this `TEMP` trigger away from a detached database.
    pub detached_to_temp: bool,
    /// `true` when loading `TEMP` schema found this trigger's target missing or incompatible (`db->init.orphanTrigger`).
    pub is_orphan: bool,
    pub timing: TriggerTiming,
    pub event: TriggerEvent,
    pub when_clause: Option<Expr>,
    pub body: Vec<TriggerStep>,
    /// `TriggerStep.zSpan` of each step of `body` (traced as `-- <span>` before the step runs).
    pub step_spans: Vec<String>,
    pub raw_sql: String,
}

/// Coarse DML event category used when matching candidate triggers (`TK_INSERT`, `TK_UPDATE`, `TK_DELETE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TriggerEventKind {
    Insert,
    Update,
    Delete,
}

impl TriggerSchema {
    /// Returns `true` when this trigger is installed in the active trigger namespace (`!self.is_orphan`).
    #[inline]
    pub const fn is_active(&self) -> bool {
        !self.is_orphan
    }

}

#[inline]
pub(crate) fn is_reserved_trigger_or_system_name(name: &str) -> bool {
    name.len() >= 7 && name.as_bytes()[..7].eq_ignore_ascii_case(b"sqlite_")
}

/// Rejects schema-qualified DML targets (`INSERT INTO db.t`, `UPDATE db.t`, `DELETE FROM db.t`)
/// inside trigger bodies (`triggerStepAllocate` in `sqlite/src/trigger.c`): "if( pNew &&
/// pNew->pSchema!=db->aDb[1].pSchema && pTabList->a[0].u4.zDatabase )" - a trigger that is stored
/// in the TEMP schema (`in_temp`) may name them.
pub fn validate_trigger_body_dml_targets(body: &[TriggerStep], in_temp: bool) -> Result<()> {
    if in_temp {
        return Ok(());
    }
    for step in body {
        let has_schema = match step {
            TriggerStep::Select(_) => false,
            TriggerStep::Insert(ins) => ins.table.schema.is_some(),
            TriggerStep::Update(upd) => upd.table.schema.is_some(),
            TriggerStep::Delete(del) => del.table.schema.is_some(),
        };
        if has_schema {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "qualified table names are not allowed on INSERT, UPDATE, and DELETE statements within triggers",
            ));
        }
    }
    Ok(())
}

/// Converts any embedded `Expr::Bind` parameter inside an existing catalog trigger into `Expr::Null`
/// during `Schema::load` (`if (pFix->pParse->db->init.busy) pExpr->op = TK_NULL;`, `attach.c:484-485`).
pub fn replace_bind_params_with_null_in_trigger(
    when_clause: &mut Option<Expr>,
    body: &mut [TriggerStep],
) {
    if let Some(w) = when_clause {
        replace_bind_in_expr(w);
    }
    for step in body {
        match step {
            TriggerStep::Select(sel) => replace_bind_in_select(sel),
            TriggerStep::Insert(ins) => {
                for cte in &mut ins.ctes {
                    replace_bind_in_select(&mut cte.query);
                }
                match &mut ins.source {
                    InsertSource::Values(rows) => {
                        for row in rows {
                            for e in row {
                                replace_bind_in_expr(e);
                            }
                        }
                    }
                    InsertSource::Select(sel) => replace_bind_in_select(sel),
                    InsertSource::DefaultValues => {}
                }
                for uc in &mut ins.upsert_clauses {
                    if let Some(ref mut tgt) = uc.target {
                        for ic in &mut tgt.columns {
                            if let Some(ref mut ie) = ic.expr {
                                replace_bind_in_expr(ie);
                            }
                        }
                        if let Some(ref mut tw) = tgt.where_clause {
                            replace_bind_in_expr(tw);
                        }
                    }
                    if let UpsertAction::DoUpdate {
                        ref mut assignments,
                        ref mut where_clause,
                    } = uc.action
                    {
                        for asgn in assignments {
                            replace_bind_in_expr(&mut asgn.expr);
                        }
                        if let Some(uw) = where_clause {
                            replace_bind_in_expr(uw);
                        }
                    }
                }
            }
            TriggerStep::Update(upd) => {
                for cte in &mut upd.ctes {
                    replace_bind_in_select(&mut cte.query);
                }
                for asgn in &mut upd.assignments {
                    replace_bind_in_expr(&mut asgn.expr);
                }
                if let Some(ref mut fc) = upd.from {
                    replace_bind_in_from(fc);
                }
                if let Some(ref mut w) = upd.selection {
                    replace_bind_in_expr(w);
                }
            }
            TriggerStep::Delete(del) => {
                for cte in &mut del.ctes {
                    replace_bind_in_select(&mut cte.query);
                }
                if let Some(ref mut w) = del.selection {
                    replace_bind_in_expr(w);
                }
            }
        }
    }
}

fn replace_bind_in_select(select: &mut SelectStmt) {
    for cte in &mut select.ctes {
        replace_bind_in_select(&mut cte.query);
    }
    replace_bind_in_core(&mut select.body.head);
    for (_, core) in &mut select.body.compounds {
        replace_bind_in_core(core);
    }
    for ob in &mut select.order_by {
        replace_bind_in_expr(&mut ob.expr);
    }
    if let Some(ref mut lim) = select.limit {
        replace_bind_in_expr(&mut lim.limit);
        if let Some(ref mut off) = lim.offset {
            replace_bind_in_expr(off);
        }
    }
}

fn replace_bind_in_core(core: &mut SelectCore) {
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
                    replace_bind_in_expr(expr);
                }
            }
            if let Some(fc) = from {
                replace_bind_in_from(fc);
            }
            if let Some(w) = selection {
                replace_bind_in_expr(w);
            }
            for g in group_by {
                replace_bind_in_expr(g);
            }
            if let Some(h) = having {
                replace_bind_in_expr(h);
            }
            for (_, ws) in windows {
                replace_bind_in_window_spec(ws);
            }
        }
        SelectCore::Values(rows) => {
            for row in rows {
                for e in row {
                    replace_bind_in_expr(e);
                }
            }
        }
    }
}

fn replace_bind_in_from(fc: &mut FromClause) {
    replace_bind_in_tos(&mut fc.head);
    for j in &mut fc.joins {
        replace_bind_in_tos(&mut j.right);
        if let Some(JoinConstraint::On(ref mut on_e)) = j.constraint {
            replace_bind_in_expr(on_e);
        }
    }
}

fn replace_bind_in_tos(tos: &mut TableOrSubquery) {
    match tos {
        TableOrSubquery::Table { table_args, .. } => {
            if let Some(args) = table_args {
                for a in args {
                    replace_bind_in_expr(a);
                }
            }
        }
        TableOrSubquery::TableFunction { args, .. } => {
            for a in args {
                replace_bind_in_expr(a);
            }
        }
        TableOrSubquery::Subquery { query, .. } => replace_bind_in_select(query),
    }
}

fn replace_bind_in_window_spec(ws: &mut WindowSpec) {
    for pe in &mut ws.partition_by {
        replace_bind_in_expr(pe);
    }
    for ob in &mut ws.order_by {
        replace_bind_in_expr(&mut ob.expr);
    }
    if let Some(ref mut wf) = ws.frame {
        for b in [&mut wf.start, &mut wf.end] {
            if let WindowFrameBound::Preceding(e) | WindowFrameBound::Following(e) = b {
                replace_bind_in_expr(e);
            }
        }
    }
}

fn replace_bind_in_expr(expr: &mut Expr) {
    match expr {
        Expr::Bind(_) => *expr = Expr::Null,
        Expr::Null
        | Expr::Bool(_)
        | Expr::Integer(_)
        | Expr::OversizedHex(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::CurrentTimeKw(_)
        | Expr::Column(_) => {}
        Expr::Unary { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::Collate { expr: inner, .. }
        | Expr::Cast { expr: inner, .. } => replace_bind_in_expr(inner),
        Expr::Binary { left, right, .. } => {
            replace_bind_in_expr(left);
            replace_bind_in_expr(right);
        }
        Expr::Between {
            expr: e, low, high, ..
        } => {
            replace_bind_in_expr(e);
            replace_bind_in_expr(low);
            replace_bind_in_expr(high);
        }
        Expr::InList { expr: e, list, .. } => {
            replace_bind_in_expr(e);
            for item in list {
                replace_bind_in_expr(item);
            }
        }
        Expr::InSubquery {
            expr: e, subquery, ..
        } => {
            replace_bind_in_expr(e);
            replace_bind_in_select(subquery);
        }
        Expr::InTable { expr: e, .. } => replace_bind_in_expr(e),
        Expr::Like {
            expr: e,
            pattern,
            escape,
            ..
        } => {
            replace_bind_in_expr(e);
            replace_bind_in_expr(pattern);
            if let Some(esc) = escape {
                replace_bind_in_expr(esc);
            }
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                replace_bind_in_expr(op);
            }
            for (c, v) in branches {
                replace_bind_in_expr(c);
                replace_bind_in_expr(v);
            }
            if let Some(el) = else_expr {
                replace_bind_in_expr(el);
            }
        }
        Expr::FunctionCall {
            args, filter, over, ..
        } => {
            for e in args.all_exprs_mut() {
                replace_bind_in_expr(e);
            }
            if let Some(f) = filter {
                replace_bind_in_expr(f);
            }
            if let Some(WindowRef::Spec(ws)) = over {
                replace_bind_in_window_spec(ws);
            }
        }
        Expr::Exists { subquery, .. } | Expr::Subquery(subquery) => {
            replace_bind_in_select(subquery);
        }
        Expr::RowValue(es) => {
            for e in es {
                replace_bind_in_expr(e);
            }
        }
        Expr::Raise { message, .. } => {
            if let Some(m) = message {
                replace_bind_in_expr(m);
            }
        }
    }
}

// ============================================================================
// Permanent Trigger `SchemaFixer` (`sqlite3FixInit` / `sqlite3FixTriggerStep` in `attach.c`)
// ============================================================================

/// Applies `SchemaFixer` (`sqlite3FixTriggerStep` + `sqlite3FixExpr`) to a permanent trigger:
/// - Rejects any bind parameter (`"trigger cannot use variables"`).
/// - Rejects any explicit reference to another database (`"trigger <name> cannot reference objects in database <other>"`).
/// - Pins all unqualified relation references in `WHEN` and `body` (`SELECT`, `FROM`, `CTE`s,
///   `IN table`, `UPDATE ... FROM`, and DML target tables) strictly to `db_schema_name` so `TEMP`
///   tables/views can never shadow objects referenced by a permanent trigger.
pub fn fix_permanent_trigger(
    trigger_name: &str,
    db_schema_name: &str,
    when_clause: Option<&Expr>,
    body: &[TriggerStep],
) -> Result<(Option<Expr>, Vec<TriggerStep>)> {
    let mut fixed_steps = Vec::with_capacity(body.len());
    for step in body {
        fixed_steps.push(fix_trig_step(trigger_name, db_schema_name, step)?);
    }
    let fixed_when = match when_clause {
        Some(w) => Some(fix_trig_expr(trigger_name, db_schema_name, w, &[])?),
        None => None,
    };
    Ok((fixed_when, fixed_steps))
}

fn check_allowed_trig_schema(
    trigger_name: &str,
    db_schema_name: &str,
    explicit: &str,
) -> Result<()> {
    if !explicit.eq_ignore_ascii_case(db_schema_name) {
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("trigger {trigger_name} cannot reference objects in database {explicit}"),
        ));
    }
    Ok(())
}

fn fix_trig_qualified_relation(
    trigger_name: &str,
    db_schema_name: &str,
    qn: &QualifiedName,
    in_scope_ctes: &[String],
) -> Result<QualifiedName> {
    if let Some(ref s) = qn.schema {
        check_allowed_trig_schema(trigger_name, db_schema_name, s)?;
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

fn fix_trig_step(
    trigger_name: &str,
    db_schema_name: &str,
    step: &TriggerStep,
) -> Result<TriggerStep> {
    match step {
        TriggerStep::Select(sel) => Ok(TriggerStep::Select(fix_trig_select(
            trigger_name,
            db_schema_name,
            sel,
            &[],
        )?)),
        TriggerStep::Insert(ins) => {
            let source = match &ins.source {
                InsertSource::Values(rows) => {
                    let mut fixed_rows = Vec::with_capacity(rows.len());
                    for row in rows {
                        let mut fixed_row = Vec::with_capacity(row.len());
                        for e in row {
                            fixed_row.push(fix_trig_expr(trigger_name, db_schema_name, e, &[])?);
                        }
                        fixed_rows.push(fixed_row);
                    }
                    InsertSource::Values(fixed_rows)
                }
                InsertSource::Select(sel) => InsertSource::Select(Box::new(fix_trig_select(
                    trigger_name,
                    db_schema_name,
                    sel,
                    &[],
                )?)),
                InsertSource::DefaultValues => InsertSource::DefaultValues,
            };
            let table = fix_trig_qualified_relation(trigger_name, db_schema_name, &ins.table, &[])?;
            let mut upsert_clauses = Vec::with_capacity(ins.upsert_clauses.len());
            for uc in &ins.upsert_clauses {
                let target = match &uc.target {
                    Some(tgt) => {
                        let mut cols = Vec::with_capacity(tgt.columns.len());
                        for ic in &tgt.columns {
                            let expr = match &ic.expr {
                                Some(ie) => {
                                    Some(fix_trig_expr(trigger_name, db_schema_name, ie, &[])?)
                                }
                                None => None,
                            };
                            cols.push(IndexedColumn {
                                name: ic.name.clone(),
                                name_double_quoted: ic.name_double_quoted,
                                expr,
                                collation: ic.collation.clone(),
                                desc: ic.desc,
                                nulls_last: ic.nulls_last,
                            });
                        }
                        let where_clause = match &tgt.where_clause {
                            Some(tw) => Some(fix_trig_expr(trigger_name, db_schema_name, tw, &[])?),
                            None => None,
                        };
                        Some(UpsertTarget {
                            columns: cols,
                            where_clause,
                        })
                    }
                    None => None,
                };
                let action = match &uc.action {
                    UpsertAction::DoNothing => UpsertAction::DoNothing,
                    UpsertAction::DoUpdate {
                        assignments,
                        where_clause,
                    } => {
                        let mut fixed_asgns = Vec::with_capacity(assignments.len());
                        for asgn in assignments {
                            fixed_asgns.push(SetAssignment {
                                columns: asgn.columns.clone(),
                                row_value: asgn.row_value,
                                expr: fix_trig_expr(trigger_name, db_schema_name, &asgn.expr, &[])?,
                            });
                        }
                        let fixed_where = match where_clause {
                            Some(uw) => Some(fix_trig_expr(trigger_name, db_schema_name, uw, &[])?),
                            None => None,
                        };
                        UpsertAction::DoUpdate {
                            assignments: fixed_asgns,
                            where_clause: fixed_where,
                        }
                    }
                };
                upsert_clauses.push(UpsertClause { target, action });
            }
            Ok(TriggerStep::Insert(InsertStmt {
                ctes: Vec::new(),
                or_conflict: ins.or_conflict,
                table,
                alias: ins.alias.clone(),
                columns: ins.columns.clone(),
                source,
                upsert_clauses,
                returning: Vec::new(),
            }))
        }
        TriggerStep::Update(upd) => {
            // Match order in `sqlite3FixTriggerStep`: pWhere -> pExprList -> pSrc (target + FROM)
            let selection = match &upd.selection {
                Some(w) => Some(fix_trig_expr(trigger_name, db_schema_name, w, &[])?),
                None => None,
            };
            let mut assignments = Vec::with_capacity(upd.assignments.len());
            for asgn in &upd.assignments {
                assignments.push(SetAssignment {
                    columns: asgn.columns.clone(),
                    row_value: asgn.row_value,
                    expr: fix_trig_expr(trigger_name, db_schema_name, &asgn.expr, &[])?,
                });
            }
            let table = fix_trig_qualified_relation(trigger_name, db_schema_name, &upd.table, &[])?;
            let from = match &upd.from {
                Some(fc) => Some(fix_trig_from(trigger_name, db_schema_name, fc, &[])?),
                None => None,
            };
            Ok(TriggerStep::Update(UpdateStmt {
                ctes: Vec::new(),
                or_conflict: upd.or_conflict,
                table,
                alias: upd.alias.clone(),
                indexed_by: None,
                assignments,
                from,
                selection,
                returning: Vec::new(),
            }))
        }
        TriggerStep::Delete(del) => {
            let selection = match &del.selection {
                Some(w) => Some(fix_trig_expr(trigger_name, db_schema_name, w, &[])?),
                None => None,
            };
            let table = fix_trig_qualified_relation(trigger_name, db_schema_name, &del.table, &[])?;
            Ok(TriggerStep::Delete(DeleteStmt {
                ctes: Vec::new(),
                table,
                alias: del.alias.clone(),
                indexed_by: None,
                selection,
                returning: Vec::new(),
            }))
        }
    }
}

fn fix_trig_select(
    trigger_name: &str,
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
        fixed_ctes.push(CommonTableExpr {
            name: cte.name.clone(),
            columns: cte.columns.clone(),
            materialized: cte.materialized,
            query: fix_trig_select(trigger_name, db_schema_name, &cte.query, &full_scope)?,
        });
    }
    let head = fix_trig_core(trigger_name, db_schema_name, &select.body.head, &full_scope)?;
    let mut compounds = Vec::with_capacity(select.body.compounds.len());
    for (op, core) in &select.body.compounds {
        compounds.push((
            *op,
            fix_trig_core(trigger_name, db_schema_name, core, &full_scope)?,
        ));
    }
    let mut order_by = Vec::with_capacity(select.order_by.len());
    for ob in &select.order_by {
        order_by.push(OrderByTerm {
            expr: fix_trig_expr(trigger_name, db_schema_name, &ob.expr, &full_scope)?,
            desc: ob.desc,
            nulls_last: ob.nulls_last,
        });
    }
    let limit = match &select.limit {
        Some(lim) => Some(LimitClause {
            limit: fix_trig_expr(trigger_name, db_schema_name, &lim.limit, &full_scope)?,
            offset: match &lim.offset {
                Some(off) => Some(fix_trig_expr(
                    trigger_name,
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

fn fix_trig_core(
    trigger_name: &str,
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
            let fixed_from = match from {
                Some(fc) => Some(fix_trig_from(
                    trigger_name,
                    db_schema_name,
                    fc,
                    in_scope_ctes,
                )?),
                None => None,
            };
            let mut fixed_proj = Vec::with_capacity(projection.len());
            for rc in projection {
                match rc {
                    ResultColumn::Star => fixed_proj.push(ResultColumn::Star),
                    ResultColumn::TableStar { schema, table } => {
                        if let Some(s) = schema {
                            check_allowed_trig_schema(trigger_name, db_schema_name, s)?;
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
                            expr: fix_trig_expr(trigger_name, db_schema_name, expr, in_scope_ctes)?,
                            alias: alias.clone(),
                            span_text: span_text.clone(),
                        });
                    }
                }
            }
            let fixed_sel = match selection {
                Some(w) => Some(fix_trig_expr(
                    trigger_name,
                    db_schema_name,
                    w,
                    in_scope_ctes,
                )?),
                None => None,
            };
            let mut fixed_gb = Vec::with_capacity(group_by.len());
            for g in group_by {
                fixed_gb.push(fix_trig_expr(
                    trigger_name,
                    db_schema_name,
                    g,
                    in_scope_ctes,
                )?);
            }
            let fixed_hav = match having {
                Some(h) => Some(fix_trig_expr(
                    trigger_name,
                    db_schema_name,
                    h,
                    in_scope_ctes,
                )?),
                None => None,
            };
            let mut fixed_windows = Vec::with_capacity(windows.len());
            for (wname, ws) in windows {
                fixed_windows.push((
                    wname.clone(),
                    fix_trig_window_spec(trigger_name, db_schema_name, ws, in_scope_ctes)?,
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
            for row in rows {
                let mut row_out = Vec::with_capacity(row.len());
                for e in row {
                    row_out.push(fix_trig_expr(
                        trigger_name,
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

fn fix_trig_from(
    trigger_name: &str,
    db_schema_name: &str,
    fc: &FromClause,
    in_scope_ctes: &[String],
) -> Result<FromClause> {
    let head = fix_trig_tos(trigger_name, db_schema_name, &fc.head, in_scope_ctes)?;
    let mut joins = Vec::with_capacity(fc.joins.len());
    for j in &fc.joins {
        let right = fix_trig_tos(trigger_name, db_schema_name, &j.right, in_scope_ctes)?;
        let constraint = match &j.constraint {
            Some(JoinConstraint::On(e)) => Some(JoinConstraint::On(fix_trig_expr(
                trigger_name,
                db_schema_name,
                e,
                in_scope_ctes,
            )?)),
            Some(JoinConstraint::Using(cols)) => Some(JoinConstraint::Using(cols.clone())),
            None => None,
        };
        joins.push(JoinClause {
            join_type: j.join_type,
            natural: j.natural,
            right,
            constraint,
        });
    }
    Ok(FromClause { head, joins })
}

fn fix_trig_tos(
    trigger_name: &str,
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
            let fixed_name =
                fix_trig_qualified_relation(trigger_name, db_schema_name, name, in_scope_ctes)?;
            let fixed_args = match table_args {
                Some(args) => {
                    let mut out = Vec::with_capacity(args.len());
                    for e in args {
                        out.push(fix_trig_expr(
                            trigger_name,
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
                name: fixed_name,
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
            let qn = match schema {
                Some(s) => QualifiedName::qualified(s.clone(), name.clone()),
                None => QualifiedName::unqualified(name.clone()),
            };
            let fixed_qn =
                fix_trig_qualified_relation(trigger_name, db_schema_name, &qn, in_scope_ctes)?;
            let mut fixed_args = Vec::with_capacity(args.len());
            for e in args {
                fixed_args.push(fix_trig_expr(
                    trigger_name,
                    db_schema_name,
                    e,
                    in_scope_ctes,
                )?);
            }
            Ok(TableOrSubquery::TableFunction {
                schema: fixed_qn.schema,
                name: fixed_qn.name,
                args: fixed_args,
                alias: alias.clone(),
            })
        }
        TableOrSubquery::Subquery { query, alias } => Ok(TableOrSubquery::Subquery {
            query: Box::new(fix_trig_select(
                trigger_name,
                db_schema_name,
                query,
                in_scope_ctes,
            )?),
            alias: alias.clone(),
        }),
    }
}

fn fix_trig_expr(
    trigger_name: &str,
    db_schema_name: &str,
    expr: &Expr,
    in_scope_ctes: &[String],
) -> Result<Expr> {
    match expr {
        Expr::Bind(_) => Err(SqliteError::new(
            ErrorCode::Error,
            "trigger cannot use variables",
        )),
        Expr::Null
        | Expr::Bool(_)
        | Expr::Integer(_)
        | Expr::OversizedHex(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::CurrentTimeKw(_) => Ok(expr.clone()),
        Expr::Column(ColumnRef {
            schema,
            table,
            column,
            double_quoted,
        }) => {
            if let Some(s) = schema {
                check_allowed_trig_schema(trigger_name, db_schema_name, s)?;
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
            expr: Box::new(fix_trig_expr(
                trigger_name,
                db_schema_name,
                inner,
                in_scope_ctes,
            )?),
        }),
        Expr::Binary { left, op, right } => Ok(Expr::Binary {
            left: Box::new(fix_trig_expr(
                trigger_name,
                db_schema_name,
                left,
                in_scope_ctes,
            )?),
            op: *op,
            right: Box::new(fix_trig_expr(
                trigger_name,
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
            expr: Box::new(fix_trig_expr(
                trigger_name,
                db_schema_name,
                e,
                in_scope_ctes,
            )?),
            low: Box::new(fix_trig_expr(
                trigger_name,
                db_schema_name,
                low,
                in_scope_ctes,
            )?),
            high: Box::new(fix_trig_expr(
                trigger_name,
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
            let fixed_e = fix_trig_expr(trigger_name, db_schema_name, e, in_scope_ctes)?;
            let mut fixed_list = Vec::with_capacity(list.len());
            for item in list {
                fixed_list.push(fix_trig_expr(
                    trigger_name,
                    db_schema_name,
                    item,
                    in_scope_ctes,
                )?);
            }
            Ok(Expr::InList {
                expr: Box::new(fixed_e),
                list: fixed_list,
                negated: *negated,
            })
        }
        Expr::InSubquery {
            expr: e,
            subquery,
            negated,
        } => Ok(Expr::InSubquery {
            expr: Box::new(fix_trig_expr(
                trigger_name,
                db_schema_name,
                e,
                in_scope_ctes,
            )?),
            subquery: Box::new(fix_trig_select(
                trigger_name,
                db_schema_name,
                subquery,
                in_scope_ctes,
            )?),
            negated: *negated,
        }),
        Expr::InTable {
            expr: e,
            table,
            args,
            negated,
        } => Ok(Expr::InTable {
            expr: Box::new(fix_trig_expr(
                trigger_name,
                db_schema_name,
                e,
                in_scope_ctes,
            )?),
            table: fix_trig_qualified_relation(trigger_name, db_schema_name, table, in_scope_ctes)?,
            args: args
                .iter()
                .map(|a| fix_trig_expr(trigger_name, db_schema_name, a, in_scope_ctes))
                .collect::<Result<Vec<_>>>()?,
            negated: *negated,
        }),
        Expr::Like {
            expr: e,
            pattern,
            escape,
            op,
            negated,
        } => Ok(Expr::Like {
            expr: Box::new(fix_trig_expr(
                trigger_name,
                db_schema_name,
                e,
                in_scope_ctes,
            )?),
            pattern: Box::new(fix_trig_expr(
                trigger_name,
                db_schema_name,
                pattern,
                in_scope_ctes,
            )?),
            escape: match escape {
                Some(esc) => Some(Box::new(fix_trig_expr(
                    trigger_name,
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
            expr: Box::new(fix_trig_expr(
                trigger_name,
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
            expr: Box::new(fix_trig_expr(
                trigger_name,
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
            expr: Box::new(fix_trig_expr(
                trigger_name,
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
                Some(op) => Some(Box::new(fix_trig_expr(
                    trigger_name,
                    db_schema_name,
                    op,
                    in_scope_ctes,
                )?)),
                None => None,
            };
            let mut fixed_branches = Vec::with_capacity(branches.len());
            for (c, v) in branches {
                fixed_branches.push((
                    fix_trig_expr(trigger_name, db_schema_name, c, in_scope_ctes)?,
                    fix_trig_expr(trigger_name, db_schema_name, v, in_scope_ctes)?,
                ));
            }
            let fixed_else = match else_expr {
                Some(el) => Some(Box::new(fix_trig_expr(
                    trigger_name,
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
                fix_trig_expr(trigger_name, db_schema_name, e, in_scope_ctes)
            })?;
            let fixed_filter = match filter {
                Some(f) => Some(Box::new(fix_trig_expr(
                    trigger_name,
                    db_schema_name,
                    f,
                    in_scope_ctes,
                )?)),
                None => None,
            };
            let fixed_over =
                match over {
                    Some(WindowRef::Name(wn)) => Some(WindowRef::Name(wn.clone())),
                    Some(WindowRef::Spec(ws)) => Some(WindowRef::Spec(Box::new(
                        fix_trig_window_spec(trigger_name, db_schema_name, ws, in_scope_ctes)?,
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
            subquery: Box::new(fix_trig_select(
                trigger_name,
                db_schema_name,
                subquery,
                in_scope_ctes,
            )?),
            negated: *negated,
        }),
        Expr::Subquery(subquery) => Ok(Expr::Subquery(Box::new(fix_trig_select(
            trigger_name,
            db_schema_name,
            subquery,
            in_scope_ctes,
        )?))),
        Expr::RowValue(es) => {
            let mut out = Vec::with_capacity(es.len());
            for e in es {
                out.push(fix_trig_expr(
                    trigger_name,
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
                Some(m) => Some(Box::new(fix_trig_expr(
                    trigger_name,
                    db_schema_name,
                    m,
                    in_scope_ctes,
                )?)),
                None => None,
            },
        }),
    }
}

// ============================================================================
// `RAISE(...)` Outside-Trigger Guards (`TK_RAISE` in `sqlite/src/expr.c:5872`)
// ============================================================================

/// Returns `Err("RAISE() may only be used within a trigger-program")` if `expr` contains `Expr::Raise`.
pub fn reject_raise_outside_trigger_expr(expr: &Expr) -> Result<()> {
    if expr_contains_raise(expr) {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "RAISE() may only be used within a trigger-program",
        ));
    }
    Ok(())
}

/// Returns `true` if `select` or any nested CTE/subquery/expression contains `Expr::Raise`.
pub fn select_contains_raise(select: &SelectStmt) -> bool {
    select
        .ctes
        .iter()
        .any(|cte| select_contains_raise(&cte.query))
        || core_contains_raise(&select.body.head)
        || select
            .body
            .compounds
            .iter()
            .any(|(_, c)| core_contains_raise(c))
        || select
            .order_by
            .iter()
            .any(|ob| expr_contains_raise(&ob.expr))
        || select.limit.as_ref().is_some_and(|lim| {
            expr_contains_raise(&lim.limit) || lim.offset.as_ref().is_some_and(expr_contains_raise)
        })
}

fn core_contains_raise(core: &SelectCore) -> bool {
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
            projection.iter().any(
                |rc| matches!(rc, ResultColumn::Expr { expr, .. } if expr_contains_raise(expr)),
            ) || from.as_ref().is_some_and(from_contains_raise)
                || selection.as_ref().is_some_and(expr_contains_raise)
                || group_by.iter().any(expr_contains_raise)
                || having.as_ref().is_some_and(expr_contains_raise)
                || windows.iter().any(|(_, ws)| window_spec_contains_raise(ws))
        }
        SelectCore::Values(rows) => rows.iter().any(|r| r.iter().any(expr_contains_raise)),
    }
}

pub(crate) fn from_contains_raise(fc: &FromClause) -> bool {
    tos_contains_raise(&fc.head)
        || fc.joins.iter().any(|j| {
            tos_contains_raise(&j.right)
                || matches!(
                    &j.constraint,
                    Some(JoinConstraint::On(e)) if expr_contains_raise(e)
                )
        })
}

fn tos_contains_raise(tos: &TableOrSubquery) -> bool {
    match tos {
        TableOrSubquery::Table { table_args, .. } => table_args
            .as_ref()
            .is_some_and(|args| args.iter().any(expr_contains_raise)),
        TableOrSubquery::TableFunction { args, .. } => args.iter().any(expr_contains_raise),
        TableOrSubquery::Subquery { query, .. } => select_contains_raise(query),
    }
}

/// Returns `true` if `expr` or any nested subexpression/subquery contains `Expr::Raise`.
pub fn expr_contains_raise(expr: &Expr) -> bool {
    match expr {
        Expr::Raise { .. } => true,
        Expr::Null
        | Expr::Bool(_)
        | Expr::Integer(_)
        | Expr::OversizedHex(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::CurrentTimeKw(_)
        | Expr::Bind(_)
        | Expr::Column(_) => false,
        Expr::Unary { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::Collate { expr: inner, .. }
        | Expr::Cast { expr: inner, .. } => expr_contains_raise(inner),
        Expr::Binary { left, right, .. } => expr_contains_raise(left) || expr_contains_raise(right),
        Expr::Between {
            expr: e, low, high, ..
        } => expr_contains_raise(e) || expr_contains_raise(low) || expr_contains_raise(high),
        Expr::InList { expr: e, list, .. } => {
            expr_contains_raise(e) || list.iter().any(expr_contains_raise)
        }
        Expr::InSubquery {
            expr: e, subquery, ..
        } => expr_contains_raise(e) || select_contains_raise(subquery),
        Expr::InTable { expr: e, .. } => expr_contains_raise(e),
        Expr::Like {
            expr: e,
            pattern,
            escape,
            ..
        } => {
            expr_contains_raise(e)
                || expr_contains_raise(pattern)
                || escape.as_deref().is_some_and(expr_contains_raise)
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_contains_raise)
                || branches
                    .iter()
                    .any(|(c, v)| expr_contains_raise(c) || expr_contains_raise(v))
                || else_expr.as_deref().is_some_and(expr_contains_raise)
        }
        Expr::FunctionCall {
            args, filter, over, ..
        } => {
            args.all_exprs().any(expr_contains_raise)
                || filter.as_deref().is_some_and(expr_contains_raise)
                || matches!(over, Some(WindowRef::Spec(ws)) if window_spec_contains_raise(ws))
        }
        Expr::Exists { subquery, .. } | Expr::Subquery(subquery) => select_contains_raise(subquery),
        Expr::RowValue(es) => es.iter().any(expr_contains_raise),
    }
}

fn fix_trig_window_bound(
    trigger_name: &str,
    db_schema_name: &str,
    bound: &WindowFrameBound,
    in_scope_ctes: &[String],
) -> Result<WindowFrameBound> {
    match bound {
        WindowFrameBound::UnboundedPreceding => Ok(WindowFrameBound::UnboundedPreceding),
        WindowFrameBound::CurrentRow => Ok(WindowFrameBound::CurrentRow),
        WindowFrameBound::UnboundedFollowing => Ok(WindowFrameBound::UnboundedFollowing),
        WindowFrameBound::Preceding(e) => {
            let fixed = if is_window_bound_constant(e) {
                fix_trig_expr(trigger_name, db_schema_name, e, in_scope_ctes)?
            } else {
                Expr::Null
            };
            Ok(WindowFrameBound::Preceding(Box::new(fixed)))
        }
        WindowFrameBound::Following(e) => {
            let fixed = if is_window_bound_constant(e) {
                fix_trig_expr(trigger_name, db_schema_name, e, in_scope_ctes)?
            } else {
                Expr::Null
            };
            Ok(WindowFrameBound::Following(Box::new(fixed)))
        }
    }
}

fn fix_trig_window_spec(
    trigger_name: &str,
    db_schema_name: &str,
    ws: &WindowSpec,
    in_scope_ctes: &[String],
) -> Result<WindowSpec> {
    let mut part = Vec::with_capacity(ws.partition_by.len());
    for pe in &ws.partition_by {
        part.push(fix_trig_expr(
            trigger_name,
            db_schema_name,
            pe,
            in_scope_ctes,
        )?);
    }
    let mut ob_out = Vec::with_capacity(ws.order_by.len());
    for ob in &ws.order_by {
        ob_out.push(OrderByTerm {
            expr: fix_trig_expr(trigger_name, db_schema_name, &ob.expr, in_scope_ctes)?,
            desc: ob.desc,
            nulls_last: ob.nulls_last,
        });
    }
    let frame = match &ws.frame {
        Some(f) => Some(WindowFrame {
            units: f.units,
            start: fix_trig_window_bound(trigger_name, db_schema_name, &f.start, in_scope_ctes)?,
            end: fix_trig_window_bound(trigger_name, db_schema_name, &f.end, in_scope_ctes)?,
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

fn window_spec_contains_raise(ws: &WindowSpec) -> bool {
    ws.partition_by.iter().any(expr_contains_raise)
        || ws.order_by.iter().any(|ob| expr_contains_raise(&ob.expr))
        || ws.frame.as_ref().is_some_and(|wf| {
            [&wf.start, &wf.end].into_iter().any(|b| match b {
                WindowFrameBound::Preceding(e) | WindowFrameBound::Following(e) => {
                    is_window_bound_constant(e) && expr_contains_raise(e)
                }
                _ => false,
            })
        })
}
