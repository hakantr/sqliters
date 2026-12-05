//! The table and index roots a read statement references (the cursors its lease keeps while it
//! is stepped): `LeaseCursorSpec` and the walk of the statement that collects them.
#![forbid(unsafe_code)]

use std::collections::HashSet;

use sqliters_syntax::{
    Expr, JoinConstraint, QualifiedName, ResultColumn,
    SelectCore, SelectStmt, Stmt, TableOrSubquery,
    WindowFrameBound, WindowRef, WindowSpec,
};
use sqliters_types::{
    DatabaseId, KeySortOrder, Pgno,
};

use crate::db_set::DatabaseSet;

use crate::stmt_class::*;
use crate::vtab_sql::*;

/// Lease cursor descriptor opened for interpreter `Read` statements so cursor-trip and
/// `OP_Destroy` table-lock semantics match VDBE cursors.
#[derive(Debug, Clone)]
pub(crate) enum LeaseCursorSpec {
    /// `OP_VOpen` needs a read transaction but does not open a catalog cursor.
    ReadTransaction(DatabaseId),
    Table(DatabaseId, Pgno),
    Index(DatabaseId, Pgno, Vec<KeySortOrder>),
}

impl LeaseCursorSpec {
    pub(crate) fn db_id(&self) -> DatabaseId {
        match self {
            Self::ReadTransaction(id) | Self::Table(id, _) | Self::Index(id, _, _) => *id,
        }
    }
}

/// Collects B-tree roots referenced by a `Read` statement (`SELECT` / `PRAGMA`) so interpreter
/// queries keep open read cursors alive while paused at `StepResult::Row`.
pub(crate) fn collect_select_referenced_roots(
    stmt: &Stmt,
    db_set: &DatabaseSet,
) -> Vec<LeaseCursorSpec> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    match stmt {
        Stmt::Select(sel) => {
            let mut cte_names = Vec::new();
            let mut view_stack = Vec::new();
            collect_select_roots_rec(
                sel,
                db_set,
                &mut cte_names,
                &mut view_stack,
                &mut seen,
                &mut out,
            );
        }
        Stmt::Pragma {
            schema,
            name,
            value,
        } => {
            let upper = name.to_ascii_uppercase();
            match upper.as_str() {
                "INTEGRITY_CHECK" | "QUICK_CHECK" => {
                    if let Some(s) = schema {
                        if let Some(db_id) = db_set.find_db_id(s)
                            && db_set.slot(db_id).is_some_and(|sl| sl.btree.is_some())
                            && seen.insert((db_id, 1))
                        {
                            out.push(LeaseCursorSpec::Table(db_id, 1));
                        }
                    } else {
                        for idx in 0..db_set.slot_count() {
                            let db_id = DatabaseId(idx);
                            if db_set.slot(db_id).is_some_and(|sl| sl.btree.is_some())
                                && seen.insert((db_id, 1))
                            {
                                out.push(LeaseCursorSpec::Table(db_id, 1));
                            }
                        }
                    }
                }
                "TABLE_INFO" | "TABLE_XINFO" | "INDEX_LIST" | "INDEX_INFO" | "FOREIGN_KEY_LIST"
                | "FOREIGN_KEY_CHECK" => {
                    let target_db = if let Some(s) = schema {
                        db_set.find_db_id(s)
                    } else if let Some(pv) = value {
                        let arg = pragma_to_string(pv);
                        let qn = QualifiedName::unqualified(arg);
                        if upper == "INDEX_INFO" {
                            db_set
                                .find_index_including_without_rowid_pk_in_set(&qn)
                                .map(|(id, _)| id)
                        } else {
                            db_set
                                .find_table_in_set(&qn)
                                .ok()
                                .flatten()
                                .map(|(id, _)| id)
                                .or_else(|| db_set.find_view_in_set(&qn).map(|(id, _)| id))
                        }
                        .or(Some(DatabaseId::MAIN))
                    } else {
                        Some(DatabaseId::MAIN)
                    };
                    if let Some(db_id) = target_db
                        && db_set.slot(db_id).is_some_and(|sl| sl.btree.is_some())
                        && seen.insert((db_id, 1))
                    {
                        out.push(LeaseCursorSpec::Table(db_id, 1));
                    }
                }
                "PAGE_COUNT" | "MAX_PAGE_COUNT" | "FREELIST_COUNT" | "SCHEMA_VERSION"
                | "USER_VERSION" | "APPLICATION_ID" | "DEFAULT_CACHE_SIZE" => {
                    let target_db = match schema.as_deref() {
                        Some(s) => db_set.find_db_id(s),
                        None => Some(DatabaseId::MAIN),
                    };
                    if let Some(db_id) = target_db
                        && db_set.slot(db_id).is_some_and(|sl| sl.btree.is_some())
                        && seen.insert((db_id, 1))
                    {
                        out.push(LeaseCursorSpec::Table(db_id, 1));
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
    out
}

pub(crate) fn collect_select_roots_rec(
    sel: &SelectStmt,
    db_set: &DatabaseSet,
    cte_stack: &mut Vec<String>,
    view_stack: &mut Vec<(DatabaseId, String)>,
    seen: &mut HashSet<(DatabaseId, Pgno)>,
    out: &mut Vec<LeaseCursorSpec>,
) {
    let base_len = cte_stack.len();
    for cte in &sel.ctes {
        cte_stack.push(cte.name.clone());
        collect_select_roots_rec(&cte.query, db_set, cte_stack, view_stack, seen, out);
    }
    collect_core_roots_rec(&sel.body.head, db_set, cte_stack, view_stack, seen, out);
    for (_, rhs) in &sel.body.compounds {
        collect_core_roots_rec(rhs, db_set, cte_stack, view_stack, seen, out);
    }
    for ob in &sel.order_by {
        collect_expr_roots_rec(&ob.expr, db_set, cte_stack, view_stack, seen, out);
    }
    if let Some(ref lim) = sel.limit {
        collect_expr_roots_rec(&lim.limit, db_set, cte_stack, view_stack, seen, out);
        if let Some(ref off) = lim.offset {
            collect_expr_roots_rec(off, db_set, cte_stack, view_stack, seen, out);
        }
    }
    cte_stack.truncate(base_len);
}

pub(crate) fn collect_core_roots_rec(
    core: &SelectCore,
    db_set: &DatabaseSet,
    cte_stack: &mut Vec<String>,
    view_stack: &mut Vec<(DatabaseId, String)>,
    seen: &mut HashSet<(DatabaseId, Pgno)>,
    out: &mut Vec<LeaseCursorSpec>,
) {
    match core {
        SelectCore::Values(rows) => {
            for r in rows {
                for e in r {
                    collect_expr_roots_rec(e, db_set, cte_stack, view_stack, seen, out);
                }
            }
        }
        SelectCore::Select {
            projection,
            from,
            selection,
            group_by,
            having,
            windows,
            ..
        } => {
            if let Some(fc) = from {
                collect_tos_roots_rec(&fc.head, db_set, cte_stack, view_stack, seen, out);
                for j in &fc.joins {
                    collect_tos_roots_rec(&j.right, db_set, cte_stack, view_stack, seen, out);
                    if let Some(JoinConstraint::On(ref e)) = j.constraint {
                        collect_expr_roots_rec(e, db_set, cte_stack, view_stack, seen, out);
                    }
                }
            }
            for rc in projection {
                if let ResultColumn::Expr { expr, .. } = rc {
                    collect_expr_roots_rec(expr, db_set, cte_stack, view_stack, seen, out);
                }
            }
            if let Some(w) = selection {
                collect_expr_roots_rec(w, db_set, cte_stack, view_stack, seen, out);
            }
            for g in group_by {
                collect_expr_roots_rec(g, db_set, cte_stack, view_stack, seen, out);
            }
            if let Some(h) = having {
                collect_expr_roots_rec(h, db_set, cte_stack, view_stack, seen, out);
            }
            for (_, ws) in windows {
                collect_window_spec_roots_rec(ws, db_set, cte_stack, view_stack, seen, out);
            }
        }
    }
}

pub(crate) fn collect_window_spec_roots_rec(
    ws: &WindowSpec,
    db_set: &DatabaseSet,
    cte_stack: &mut Vec<String>,
    view_stack: &mut Vec<(DatabaseId, String)>,
    seen: &mut HashSet<(DatabaseId, Pgno)>,
    out: &mut Vec<LeaseCursorSpec>,
) {
    for pe in &ws.partition_by {
        collect_expr_roots_rec(pe, db_set, cte_stack, view_stack, seen, out);
    }
    for ob in &ws.order_by {
        collect_expr_roots_rec(&ob.expr, db_set, cte_stack, view_stack, seen, out);
    }
    if let Some(ref wf) = ws.frame {
        for b in [&wf.start, &wf.end] {
            if let WindowFrameBound::Preceding(be) | WindowFrameBound::Following(be) = b {
                collect_expr_roots_rec(be, db_set, cte_stack, view_stack, seen, out);
            }
        }
    }
}

pub(crate) fn collect_table_root_spec(
    name: &QualifiedName,
    db_set: &DatabaseSet,
    cte_stack: &[String],
    view_stack: &mut Vec<(DatabaseId, String)>,
    seen: &mut HashSet<(DatabaseId, Pgno)>,
    out: &mut Vec<LeaseCursorSpec>,
) {
    if name.schema.is_none() && cte_stack.iter().any(|c| c.eq_ignore_ascii_case(&name.name)) {
        return;
    }
    if let Ok(Some(cat_db_id)) = db_set.resolve_catalog_table(name) {
        if (cat_db_id != DatabaseId::TEMP || db_set.is_temp_open()) && seen.insert((cat_db_id, 1)) {
            out.push(LeaseCursorSpec::Table(cat_db_id, 1));
        }
        return;
    }
    if let Some((v_db_id, view)) = db_set.find_view_in_set(name) {
        let lower = view.name.to_ascii_lowercase();
        if view_stack
            .iter()
            .any(|(id, n)| *id == v_db_id && *n == lower)
        {
            return;
        }
        let slot_name = db_set
            .slot(v_db_id)
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "main".to_owned());
        if (v_db_id != DatabaseId::TEMP || db_set.is_temp_open()) && seen.insert((v_db_id, 1)) {
            out.push(LeaseCursorSpec::Table(v_db_id, 1));
        }
        if let Ok(fixed_sel) = prepare_fixed_view_select(v_db_id, &slot_name, view) {
            view_stack.push((v_db_id, lower));
            let mut inner_ctes = Vec::new();
            collect_select_roots_rec(&fixed_sel, db_set, &mut inner_ctes, view_stack, seen, out);
            view_stack.pop();
        }
        return;
    }
    if let Some((db_id, tbl)) = db_set.find_user_table_in_set(name)
        && tbl.root_pgno != 0
        && seen.insert((db_id, tbl.root_pgno))
    {
        if tbl.without_rowid {
            out.push(LeaseCursorSpec::Index(
                db_id,
                tbl.root_pgno,
                tbl.without_rowid_pk_orders(),
            ));
        } else {
            out.push(LeaseCursorSpec::Table(db_id, tbl.root_pgno));
        }
        return;
    }
    if let Some((db_id, _, _, declared)) = db_set.find_connected_vtab_in_set(name, true) {
        if (db_id != DatabaseId::TEMP || db_set.is_temp_open())
            && db_set.slot(db_id).is_some_and(|sl| sl.btree.is_some())
            && seen.insert((db_id, 0))
        {
            out.push(LeaseCursorSpec::ReadTransaction(db_id));
        }
        // SQLITE_VTAB_USES_ALL_SCHEMAS (`sqlite3VtabUsesAllSchemas`): the statement's program
        // opens a read transaction on every database, so each one is in one when the
        // machine's OP_Transaction looks at it.
        if declared.uses_all_schemas {
            for (i, slot) in db_set.slots().iter().enumerate() {
                let all_id = DatabaseId(i);
                if slot.btree.is_some()
                    && (all_id != DatabaseId::TEMP || db_set.is_temp_open())
                    && seen.insert((all_id, 0))
                {
                    out.push(LeaseCursorSpec::ReadTransaction(all_id));
                }
            }
        }
    }
}

pub(crate) fn collect_tos_roots_rec(
    tos: &TableOrSubquery,
    db_set: &DatabaseSet,
    cte_stack: &mut Vec<String>,
    view_stack: &mut Vec<(DatabaseId, String)>,
    seen: &mut HashSet<(DatabaseId, Pgno)>,
    out: &mut Vec<LeaseCursorSpec>,
) {
    match tos {
        TableOrSubquery::Table {
            name, table_args, ..
        } => {
            collect_table_root_spec(name, db_set, cte_stack, view_stack, seen, out);
            if let Some(args) = table_args {
                for a in args {
                    collect_expr_roots_rec(a, db_set, cte_stack, view_stack, seen, out);
                }
            }
        }
        TableOrSubquery::TableFunction {
            schema, name, args, ..
        } => {
            let qn = QualifiedName {
                schema: schema.clone(),
                name: name.clone(),
            };
            collect_table_root_spec(&qn, db_set, cte_stack, view_stack, seen, out);
            for a in args {
                collect_expr_roots_rec(a, db_set, cte_stack, view_stack, seen, out);
            }
        }
        TableOrSubquery::Subquery { query, .. } => {
            collect_select_roots_rec(query, db_set, cte_stack, view_stack, seen, out);
        }
    }
}

pub(crate) fn collect_expr_roots_rec(
    expr: &Expr,
    db_set: &DatabaseSet,
    cte_stack: &mut Vec<String>,
    view_stack: &mut Vec<(DatabaseId, String)>,
    seen: &mut HashSet<(DatabaseId, Pgno)>,
    out: &mut Vec<LeaseCursorSpec>,
) {
    match expr {
        Expr::Unary { expr: e, .. }
        | Expr::Collate { expr: e, .. }
        | Expr::IsNull { expr: e, .. }
        | Expr::Cast { expr: e, .. } => {
            collect_expr_roots_rec(e, db_set, cte_stack, view_stack, seen, out)
        }
        Expr::RowValue(es) => {
            for e in es {
                collect_expr_roots_rec(e, db_set, cte_stack, view_stack, seen, out);
            }
        }
        Expr::Binary { left, right, .. } => {
            collect_expr_roots_rec(left, db_set, cte_stack, view_stack, seen, out);
            collect_expr_roots_rec(right, db_set, cte_stack, view_stack, seen, out);
        }
        Expr::Between {
            expr: e, low, high, ..
        } => {
            collect_expr_roots_rec(e, db_set, cte_stack, view_stack, seen, out);
            collect_expr_roots_rec(low, db_set, cte_stack, view_stack, seen, out);
            collect_expr_roots_rec(high, db_set, cte_stack, view_stack, seen, out);
        }
        Expr::InList { expr: e, list, .. } => {
            collect_expr_roots_rec(e, db_set, cte_stack, view_stack, seen, out);
            for x in list {
                collect_expr_roots_rec(x, db_set, cte_stack, view_stack, seen, out);
            }
        }
        Expr::InSubquery {
            expr: e, subquery, ..
        } => {
            collect_expr_roots_rec(e, db_set, cte_stack, view_stack, seen, out);
            collect_select_roots_rec(subquery, db_set, cte_stack, view_stack, seen, out);
        }
        Expr::InTable { expr: e, table, args, .. } => {
            collect_expr_roots_rec(e, db_set, cte_stack, view_stack, seen, out);
            for a in args {
                collect_expr_roots_rec(a, db_set, cte_stack, view_stack, seen, out);
            }
            collect_table_root_spec(table, db_set, cte_stack, view_stack, seen, out);
        }
        Expr::Like {
            expr: e,
            pattern,
            escape,
            ..
        } => {
            collect_expr_roots_rec(e, db_set, cte_stack, view_stack, seen, out);
            collect_expr_roots_rec(pattern, db_set, cte_stack, view_stack, seen, out);
            if let Some(esc) = escape {
                collect_expr_roots_rec(esc, db_set, cte_stack, view_stack, seen, out);
            }
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                collect_expr_roots_rec(op, db_set, cte_stack, view_stack, seen, out);
            }
            for (w, t) in branches {
                collect_expr_roots_rec(w, db_set, cte_stack, view_stack, seen, out);
                collect_expr_roots_rec(t, db_set, cte_stack, view_stack, seen, out);
            }
            if let Some(el) = else_expr {
                collect_expr_roots_rec(el, db_set, cte_stack, view_stack, seen, out);
            }
        }
        Expr::FunctionCall {
            args, filter, over, ..
        } => {
            for e in args.all_exprs() {
                collect_expr_roots_rec(e, db_set, cte_stack, view_stack, seen, out);
            }
            if let Some(f) = filter {
                collect_expr_roots_rec(f, db_set, cte_stack, view_stack, seen, out);
            }
            if let Some(WindowRef::Spec(ws)) = over {
                collect_window_spec_roots_rec(ws, db_set, cte_stack, view_stack, seen, out);
            }
        }
        Expr::Subquery(sub) | Expr::Exists { subquery: sub, .. } => {
            collect_select_roots_rec(sub, db_set, cte_stack, view_stack, seen, out);
        }
        _ => {}
    }
}

