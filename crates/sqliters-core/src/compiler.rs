//! SQL-to-VDBE bytecode compiler (`select.c`, `where.c`, `expr.c`, `insert.c`) and
//! `EXPLAIN` / `EXPLAIN QUERY PLAN` planner.
#![forbid(unsafe_code)]

use std::sync::Arc;

use sqliters_codegen::callback::{is_aggregate_def, sqlite3_find_function};
use sqliters_codegen::consts::{SQLITE_FUNC_CONSTANT, SQLITE_FUNC_SLOCHNG};
use sqliters_syntax::{
    BinaryOp, BindParam, ColumnRef, CommonTableExpr, CompoundOp, ConflictAction, CurrentTimeKind,
    DeleteStmt, Expr, FromClause, FunctionArgs, IndexHint, InsertSource, InsertStmt,
    JoinConstraint, JoinType, LikeOp, LimitClause, OrderByTerm, QualifiedName, ResultColumn,
    SelectBody, SelectCore, SelectStmt, SetAssignment, Stmt, TableOrSubquery, TriggerStep,
    TriggerTiming, UnaryOp, UpdateStmt, UpsertAction, WindowFrameBound, WindowRef, WindowSpec,
};
use sqliters_types::{
    Collation, DatabaseId, ErrorCode, KeySortOrder, Result, SqliteError, TypeAffinity, Value,
};
use sqliters_vdbe::{
    AggregateKind, InsertValSource, Instruction, Opcode, P4, PointDmlIndex, PointProjCol,
    PointUpdateSet, RowidKeySource, RowidPointDeletePlan, RowidPointSelectPlan,
    RowidPointUpdatePlan, SingleRowInsertCol, SingleRowInsertIndex, SingleRowInsertPlan,
    VdbeProgram, affinity_to_p5, sqlite_compare_affinity,
};

use crate::db_set::{DatabaseSet, ResolvedRelation};
use crate::dml_c::{Walk, walk_expr};
use crate::engine::{first_explicit_collate_in_expr, skip_unary_plus_for_collation};
use crate::execution_context::{CollationRegistry, FunctionRegistry, step_clock_date_scalar};
use crate::schema::{
    IndexSchema, IndexedColSchema, Schema, TableSchema, ViewSchema, fix_permanent_view_select,
    sqlite_log_est, sqlite_log_est_add,
};
use crate::trigger::TriggerEventKind;
use crate::window::{core_has_window, expr_contains_window, is_window_bound_constant};

#[derive(Debug, Clone)]
pub struct RangeBound {
    pub expr: Expr,
    pub inclusive: bool,
}

thread_local! {
    /// `db->dbOptFlags` of the connection preparing or running a statement on this thread
    /// (`sqlite3_test_control(SQLITE_TESTCTRL_OPTIMIZATIONS)`): the optimizations turned off.
    static OPT_DISABLED_MASK: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Makes `mask` the disabled-optimization mask while it lives (restoring the previous one).
pub(crate) struct OptMaskGuard(u32);

impl OptMaskGuard {
    pub(crate) fn set(mask: u32) -> Self {
        Self(OPT_DISABLED_MASK.with(|m| m.replace(mask)))
    }
}

impl Drop for OptMaskGuard {
    fn drop(&mut self) {
        OPT_DISABLED_MASK.with(|m| m.set(self.0));
    }
}

/// `OptimizationEnabled(db, mask)`
pub(crate) fn optimization_enabled(flag: u64) -> bool {
    OPT_DISABLED_MASK.with(|m| u64::from(m.get()) & flag == 0)
}

#[derive(Debug, Clone, Copy, Default)]
pub struct QueryPlanContext<'a> {
    pub projection: Option<&'a [ResultColumn]>,
    pub group_by: &'a [Expr],
    pub having: Option<&'a Expr>,
    pub order_by: &'a [OrderByTerm],
    pub indexed_by: Option<&'a IndexHint>,
    pub is_count_star_only: bool,
}

fn explain_index_col_name(ic: &IndexedColSchema) -> &str {
    if ic.col_idx.is_some() {
        &ic.name
    } else if matches!(
        ic.expr.as_ref(),
        Some(Expr::Column(cref))
            if cref.table.is_none()
                && (cref.column.eq_ignore_ascii_case("rowid")
                    || cref.column.eq_ignore_ascii_case("_rowid_")
                    || cref.column.eq_ignore_ascii_case("oid"))
    ) {
        "rowid"
    } else {
        "<expr>"
    }
}

/// Chosen B-Tree access strategy for a single table (`where.c`).
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum AccessPlan {
    FullScan,
    IndexFullScan {
        index: IndexSchema,
        is_covering: bool,
    },
    RowidSeek {
        key_expr: Expr,
    },
    RowidRange {
        lower: Option<RangeBound>,
        upper: Option<RangeBound>,
    },
    RowidIn {
        list: Vec<Expr>,
    },
    IndexSeek {
        index: IndexSchema,
        prefix_exprs: Vec<Expr>,
        is_covering: bool,
    },
    IndexRangeScan {
        index: IndexSchema,
        prefix_exprs: Vec<Expr>,
        prefix_in_lists: Vec<(usize, Vec<Expr>)>,
        range_col_idx: Option<usize>,
        lower: Option<RangeBound>,
        upper: Option<RangeBound>,
        is_covering: bool,
        skip_scan_cols: usize,
    },
    MultiIndexOr {
        branches: Vec<AccessPlan>,
    },
}

impl AccessPlan {
    pub fn explain_detail(&self, display_name: &str) -> String {
        match self {
            Self::FullScan => format!("SCAN {display_name}"),
            Self::IndexFullScan { index, is_covering } => {
                if index.table_without_rowid && index.origin == "pk" {
                    format!("SCAN {display_name}")
                } else {
                    let cov = if *is_covering { "COVERING " } else { "" };
                    format!("SCAN {display_name} USING {cov}INDEX {}", index.name)
                }
            }
            Self::RowidSeek { .. } | Self::RowidIn { .. } => {
                format!("SEARCH {display_name} USING INTEGER PRIMARY KEY (rowid=?)")
            }
            Self::RowidRange { lower, upper } => {
                let cond = match (lower, upper) {
                    (Some(_), Some(_)) => "rowid>? AND rowid<?",
                    (Some(_), None) => "rowid>?",
                    (None, Some(_)) => "rowid<?",
                    (None, None) => "rowid=?",
                };
                format!("SEARCH {display_name} USING INTEGER PRIMARY KEY ({cond})")
            }
            Self::IndexSeek {
                index,
                prefix_exprs,
                is_covering,
            } => {
                let cols: Vec<String> = index
                    .columns
                    .iter()
                    .take(prefix_exprs.len())
                    .map(|c| format!("{}=?", explain_index_col_name(c)))
                    .collect();
                if index.table_without_rowid && index.origin == "pk" {
                    format!(
                        "SEARCH {display_name} USING PRIMARY KEY ({})",
                        cols.join(" AND ")
                    )
                } else {
                    let cov = if *is_covering { "COVERING " } else { "" };
                    format!(
                        "SEARCH {display_name} USING {cov}INDEX {} ({})",
                        index.name,
                        cols.join(" AND ")
                    )
                }
            }
            Self::IndexRangeScan {
                index,
                prefix_exprs,
                prefix_in_lists,
                range_col_idx,
                lower,
                upper,
                is_covering,
                skip_scan_cols,
            } => {
                let n_eq = prefix_exprs.len() + prefix_in_lists.len() + *skip_scan_cols;
                let mut parts: Vec<String> = Vec::new();
                for i in 0..n_eq.min(index.columns.len()) {
                    let cname = explain_index_col_name(&index.columns[i]);
                    if i < *skip_scan_cols {
                        parts.push(format!("ANY({cname})"));
                    } else {
                        parts.push(format!("{cname}=?"));
                    }
                }
                if let Some(rc_idx) = *range_col_idx
                    && let Some(rc) = index.columns.get(rc_idx)
                {
                    let cname = explain_index_col_name(rc);
                    if lower.is_some() {
                        parts.push(format!("{cname}>?"));
                    }
                    if upper.is_some() {
                        parts.push(format!("{cname}<?"));
                    }
                }
                let cond_str = if parts.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", parts.join(" AND "))
                };
                if index.table_without_rowid && index.origin == "pk" {
                    format!("SEARCH {display_name} USING PRIMARY KEY{cond_str}")
                } else {
                    let cov = if *is_covering { "COVERING " } else { "" };
                    format!(
                        "SEARCH {display_name} USING {cov}INDEX {}{cond_str}",
                        index.name
                    )
                }
            }
            Self::MultiIndexOr { .. } => "MULTI-INDEX OR".to_owned(),
        }
    }
}

/// Inspects a `WHERE` clause (`selection`) for equality predicates matching `rowid` / `INTEGER PRIMARY KEY`
/// or a leading prefix of any secondary index on `tbl`.
pub fn choose_access_plan(
    tbl: &TableSchema,
    alias: Option<&str>,
    selection: Option<&Expr>,
    schema: &Schema,
) -> AccessPlan {
    choose_access_plan_with_schema_name(tbl, "main", alias, selection, schema)
}

/// Multi-database variant of [`choose_access_plan`] honoring `schema_name` in 3-part `schema.table.col` predicates.
pub fn choose_access_plan_with_schema_name(
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
    selection: Option<&Expr>,
    schema: &Schema,
) -> AccessPlan {
    choose_access_plan_with_context(
        tbl,
        schema_name,
        alias,
        selection,
        schema,
        QueryPlanContext::default(),
    )
}

pub fn choose_access_plan_with_context(
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
    selection: Option<&Expr>,
    schema: &Schema,
    ctx: QueryPlanContext<'_>,
) -> AccessPlan {
    if matches!(ctx.indexed_by, Some(IndexHint::NotIndexed)) {
        return AccessPlan::FullScan;
    }

    let forced_idx_name = match ctx.indexed_by {
        Some(IndexHint::IndexedBy(name)) => Some(name.as_str()),
        _ => None,
    };

    // Unfiltered `SELECT count(*) FROM tbl` (when no forced index and no WHERE clause)
    // can pick the narrowest non-partial index as a covering index scan (`where.c`).
    if selection.is_none()
        && forced_idx_name.is_none()
        && ctx.is_count_star_only
        && ctx.group_by.is_empty()
        && ctx.having.is_none()
    {
        let mut best_idx: Option<(i16, IndexSchema)> = None;
        // (in the order of C's pTab->pIndex list: the first of equally narrow indexes wins)
        let in_c_order: Vec<IndexSchema> = crate::engine::c_index_list_order(schema, tbl)
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        for idx in in_c_order {
            if idx.where_clause.is_some() || idx.is_unordered() {
                continue;
            }
            let sz = idx.effective_sz_idx_row(tbl);
            if sz < tbl.effective_sz_tab_row()
                && best_idx.as_ref().is_none_or(|(b_sz, _)| sz < *b_sz)
            {
                best_idx = Some((sz, idx));
            }
        }
        if let Some((_, index)) = best_idx {
            return AccessPlan::IndexFullScan {
                index,
                is_covering: true,
            };
        }
        return AccessPlan::FullScan;
    }

    let single_plan = choose_single_term_plan(tbl, schema_name, alias, selection, schema, ctx);
    if !matches!(
        single_plan,
        AccessPlan::FullScan | AccessPlan::IndexFullScan { .. }
    ) {
        return single_plan;
    }

    // Check for top-level `OR` (`MULTI-INDEX OR`) when not satisfied by a single index scan
    // and every OR branch can use an index (`whereexpr.c` / `where.c`).
    if let Some(where_expr) = selection {
        let mut or_terms = Vec::new();
        collect_or_disjuncts(where_expr, &mut or_terms);
        if or_terms.len() >= 2 {
            let mut branch_plans = Vec::with_capacity(or_terms.len());
            let mut all_indexed = true;
            for branch_expr in &or_terms {
                let sub_ctx = QueryPlanContext {
                    projection: None,
                    group_by: &[],
                    having: None,
                    order_by: &[],
                    indexed_by: ctx.indexed_by,
                    is_count_star_only: false,
                };
                let bp = choose_single_term_plan(
                    tbl,
                    schema_name,
                    alias,
                    Some(branch_expr),
                    schema,
                    sub_ctx,
                );
                if matches!(bp, AccessPlan::FullScan | AccessPlan::IndexFullScan { .. }) {
                    all_indexed = false;
                    break;
                }
                branch_plans.push(bp);
            }
            if all_indexed {
                return AccessPlan::MultiIndexOr {
                    branches: branch_plans,
                };
            }
        }
    }

    single_plan
}

fn collect_or_disjuncts<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    if let Expr::Binary {
        left,
        op: BinaryOp::Or,
        right,
    } = expr
    {
        collect_or_disjuncts(left, out);
        collect_or_disjuncts(right, out);
    } else {
        out.push(expr);
    }
}

fn choose_single_term_plan(
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
    selection: Option<&Expr>,
    schema: &Schema,
    ctx: QueryPlanContext<'_>,
) -> AccessPlan {
    // Keep the full-scan correction in the STORED generated-column case
    // where the secondary index competes with the stored PRIMARY KEY.
    if tbl.without_rowid
        && tbl
            .columns
            .iter()
            .any(|col| col.generated.as_ref().is_some_and(|(_, stored)| *stored))
        && selection.is_none()
        && ctx.projection.is_some()
        && ctx.indexed_by.is_none()
        && ctx.order_by.is_empty()
        && ctx.group_by.is_empty()
        && ctx.having.is_none()
        && let Some(plan) =
            choose_unordered_without_rowid_scan(tbl, schema_name, alias, schema, &ctx, None, false)
    {
        return plan;
    }

    let forced_idx_name = match ctx.indexed_by {
        Some(IndexHint::IndexedBy(name)) => Some(name.as_str()),
        _ => None,
    };

    let mut conjuncts = Vec::new();
    if let Some(where_expr) = selection {
        collect_and_conjuncts_with_between(where_expr, &mut conjuncts);
    }

    let tbl_row_est = tbl.stat1.n_row_log_est;
    let full_scan_cost: i16 = if forced_idx_name.is_some() {
        i16::MAX
    } else {
        tbl_row_est.saturating_add(16)
    };
    let mut best_cost: i16 = full_scan_cost;
    let mut best_sz: i16 = tbl.effective_sz_tab_row();
    let mut best_is_uniq = false;
    let mut best_eq_len: usize = 0;
    let mut best_plan = AccessPlan::FullScan;

    // 1. Check `rowid` / `INTEGER PRIMARY KEY` constraints (when table has rowid and no forced secondary index)
    if !tbl.without_rowid && forced_idx_name.is_none() {
        // 1a. `rowid = expr`
        let mut rowid_eq: Option<Expr> = None;
        let mut rowid_in: Option<Vec<Expr>> = None;
        let mut rowid_lower: Option<RangeBound> = None;
        let mut rowid_upper: Option<RangeBound> = None;

        for conj in &conjuncts {
            if let Some((col_name, rhs)) = extract_table_col_eq(conj, tbl, schema_name, alias)
                && is_rowid_or_ipk_name(tbl, &col_name)
            {
                let comp_aff = sqlite_compare_affinity(
                    Some(TypeAffinity::Integer),
                    compiler_expr_affinity(&rhs, Some((tbl, schema_name)), alias),
                );
                if index_affinity_ok(comp_aff, TypeAffinity::Integer) {
                    rowid_eq = Some(rhs);
                    break;
                }
            }
            if rowid_in.is_none()
                && let Some((col_name, list)) =
                    extract_table_col_in_list(conj, tbl, schema_name, alias)
                && is_rowid_or_ipk_name(tbl, &col_name)
            {
                rowid_in = Some(list);
            }
            if let Some((col_name, op, rhs)) =
                extract_table_col_range(conj, tbl, schema_name, alias)
                && is_rowid_or_ipk_name(tbl, &col_name)
            {
                let comp_aff = sqlite_compare_affinity(
                    Some(TypeAffinity::Integer),
                    compiler_expr_affinity(&rhs, Some((tbl, schema_name)), alias),
                );
                if index_affinity_ok(comp_aff, TypeAffinity::Integer) {
                    match op {
                        BinaryOp::Gt => {
                            if rowid_lower.is_none() {
                                rowid_lower = Some(RangeBound {
                                    expr: rhs,
                                    inclusive: false,
                                });
                            }
                        }
                        BinaryOp::Ge => {
                            if rowid_lower.is_none() {
                                rowid_lower = Some(RangeBound {
                                    expr: rhs,
                                    inclusive: true,
                                });
                            }
                        }
                        BinaryOp::Lt if rowid_upper.is_none() => {
                            rowid_upper = Some(RangeBound {
                                expr: rhs,
                                inclusive: false,
                            });
                        }
                        BinaryOp::Le if rowid_upper.is_none() => {
                            rowid_upper = Some(RangeBound {
                                expr: rhs,
                                inclusive: true,
                            });
                        }
                        _ => {}
                    }
                }
            }
            if let Some((col_name, low, high)) =
                extract_table_col_between(conj, tbl, schema_name, alias)
                && is_rowid_or_ipk_name(tbl, &col_name)
            {
                let low_aff = sqlite_compare_affinity(
                    Some(TypeAffinity::Integer),
                    compiler_expr_affinity(&low, Some((tbl, schema_name)), alias),
                );
                let high_aff = sqlite_compare_affinity(
                    Some(TypeAffinity::Integer),
                    compiler_expr_affinity(&high, Some((tbl, schema_name)), alias),
                );
                if index_affinity_ok(low_aff, TypeAffinity::Integer)
                    && index_affinity_ok(high_aff, TypeAffinity::Integer)
                {
                    if rowid_lower.is_none() {
                        rowid_lower = Some(RangeBound {
                            expr: low,
                            inclusive: true,
                        });
                    }
                    if rowid_upper.is_none() {
                        rowid_upper = Some(RangeBound {
                            expr: high,
                            inclusive: true,
                        });
                    }
                }
            }
        }

        if let Some(key_expr) = rowid_eq {
            // `where.c`: IPK equality seek cost is ~10 (1 row output).
            best_cost = 10;
            best_is_uniq = true;
            best_eq_len = 1;
            best_plan = AccessPlan::RowidSeek { key_expr };
        } else if let Some(list) = rowid_in {
            let n_in = sqlite_log_est((list.len().max(1)) as u64);
            let cost = n_in.saturating_add(10);
            if cost < best_cost {
                best_cost = cost;
                best_eq_len = 1;
                best_plan = AccessPlan::RowidIn { list };
            }
        } else if rowid_lower.is_some() || rowid_upper.is_some() {
            let mut r_size = tbl_row_est;
            if rowid_lower.is_some() {
                r_size = (r_size - 10).max(0);
            }
            if rowid_upper.is_some() {
                r_size = (r_size - 10).max(0);
            }
            let cost = sqlite_log_est_add(r_size + 16, 10);
            if cost < best_cost {
                best_cost = cost;
                best_plan = AccessPlan::RowidRange {
                    lower: rowid_lower,
                    upper: rowid_upper,
                };
            }
        }
    }

    // 2. Check secondary indexes (and primary Index B-Tree for `WITHOUT ROWID` tables)
    let mut indexes = schema.indexes_for_table(&tbl.name);
    if let Some(pk_idx) = tbl.without_rowid_pk_as_index() {
        indexes.insert(0, pk_idx);
    }

    for idx in indexes {
        if let Some(forced) = forced_idx_name
            && !idx.name.eq_ignore_ascii_case(forced)
        {
            continue;
        }
        // Partial index usability check (`whereUsablePartialIndex` in `whereexpr.c`):
        if let Some(ref part_where) = idx.where_clause {
            let implied = selection.is_some_and(|sel| {
                expr_implies_partial_where(sel, part_where, tbl, schema_name, alias)
            });
            if !implied {
                continue;
            }
        }

        let is_primary_without_rowid = idx.table_without_rowid && idx.origin == "pk";
        let is_covering = is_primary_without_rowid
            || index_is_covering_for_query(&idx, tbl, schema_name, alias, selection, &ctx);
        let idx_est = idx.effective_row_log_est(tbl);
        let idx_sz = idx.effective_sz_idx_row(tbl);
        let tab_sz = tbl.effective_sz_tab_row().max(1);

        // If `unordered` flag is set in `sqlite_stat1`, this index cannot be used for range scans,
        // full index scans, or partial prefix scans; only full-key equality seeks are allowed?
        // Actually in C SQLite (`where.c`: `IsUnordered(pProbe)`), an `unordered` stat1 tag means
        // the index is completely ignored for ALL index scans/seeks EXCEPT when forced or not at all!
        // Let's check: in `where.c:3668` (`whereLoopAddBtree`), if `pProbe->bUnordered`, it cannot be used
        // for range or ORDER BY, and in `analyze9.test` / `analyzeC.test`, `unordered` disables index scan!
        if idx.is_unordered() && forced_idx_name.is_none() {
            continue;
        }

        let mut prefix_exprs: Vec<Expr> = Vec::new();
        let mut prefix_in_lists: Vec<(usize, Vec<Expr>)> = Vec::new();
        let mut range_col_idx: Option<usize> = None;
        let mut lower: Option<RangeBound> = None;
        let mut upper: Option<RangeBound> = None;

        for (col_pos, ic) in idx.columns.iter().enumerate() {
            // Try equality match (`col = expr` or `expr = val` for expression index, or `col IS NULL`)
            let eq_match = conjuncts
                .iter()
                .find_map(|conj| match_index_col_eq(conj, ic, tbl, schema_name, alias));
            if let Some(rhs_expr) = eq_match {
                if prefix_in_lists.is_empty() {
                    prefix_exprs.push(rhs_expr);
                } else {
                    prefix_in_lists.push((col_pos, vec![rhs_expr]));
                }
                continue;
            }

            // Try `col IN (e1, e2, ...)` or `col IN <table_name>`
            let in_match = conjuncts
                .iter()
                .find_map(|conj| match_index_col_in_list(conj, ic, tbl, schema_name, alias))
                .or_else(|| {
                    conjuncts.iter().find_map(|conj| {
                        match_index_col_in_table(conj, ic, tbl, schema_name, alias, schema)
                    })
                });
            if let Some(list) = in_match {
                let in_est = estimate_in_expr_list_log(&list, schema);
                let col_gain = idx_est
                    .get(col_pos)
                    .copied()
                    .unwrap_or(0)
                    .saturating_sub(idx_est.get(col_pos + 1).copied().unwrap_or(0));
                if col_pos == 0
                    || !idx.stat1.as_ref().is_some_and(|s| s.has_stat1)
                    || in_est <= col_gain
                {
                    prefix_in_lists.push((col_pos, list));
                    continue;
                }
            }

            // Try range bounds (`>`, `>=`, `<`, `<=`, `BETWEEN`) on this next column `col_pos`
            if !idx.is_unordered() {
                for conj in &conjuncts {
                    if let Some((op, rhs)) =
                        match_index_col_range(conj, ic, tbl, schema_name, alias)
                    {
                        match op {
                            BinaryOp::Gt => {
                                if lower.is_none() {
                                    lower = Some(RangeBound {
                                        expr: rhs,
                                        inclusive: false,
                                    });
                                    range_col_idx = Some(col_pos);
                                }
                            }
                            BinaryOp::Ge => {
                                if lower.is_none() {
                                    lower = Some(RangeBound {
                                        expr: rhs,
                                        inclusive: true,
                                    });
                                    range_col_idx = Some(col_pos);
                                }
                            }
                            BinaryOp::Lt if upper.is_none() => {
                                upper = Some(RangeBound {
                                    expr: rhs,
                                    inclusive: false,
                                });
                                range_col_idx = Some(col_pos);
                            }
                            BinaryOp::Le if upper.is_none() => {
                                upper = Some(RangeBound {
                                    expr: rhs,
                                    inclusive: true,
                                });
                                range_col_idx = Some(col_pos);
                            }
                            _ => {}
                        }
                    }
                    if let Some((low_e, high_e)) =
                        match_index_col_between(conj, ic, tbl, schema_name, alias)
                    {
                        if lower.is_none() {
                            lower = Some(RangeBound {
                                expr: low_e,
                                inclusive: true,
                            });
                            range_col_idx = Some(col_pos);
                        }
                        if upper.is_none() {
                            upper = Some(RangeBound {
                                expr: high_e,
                                inclusive: true,
                            });
                            range_col_idx = Some(col_pos);
                        }
                    }
                }
            }
            break;
        }

        // Skip-scan check (`whereLoopAddBtreeIndex` in `where.c`):
        // When `prefix_exprs` and `prefix_in_lists` and `range_col_idx` are empty on column 0,
        // check if skipping the first `k >= 1` columns (each having `aiRowLogEst[i] - aiRowLogEst[i+1] >= 42`,
        // i.e. < ~18 distinct values per prefix, and `!idx.is_no_skip_scan()`) allows matching equality/range
        // on column `k`!
        let mut skip_scan_cols: usize = 0;
        if prefix_exprs.is_empty()
            && prefix_in_lists.is_empty()
            && range_col_idx.is_none()
            && !idx.is_no_skip_scan()
            && !idx.is_unordered()
            && idx.stat1.as_ref().is_some_and(|s| s.has_stat1)
            && idx.columns.len() >= 2
        {
            let mut k = 0;
            while k + 1 < idx.columns.len() {
                // `where.c:3258`: skip-scan requires `pProbe->aiRowLogEst[nEq] >= 42`
                // where `aiRowLogEst[i]` is log2(est rows per distinct prefix of length i+1).
                let est_per_val = idx_est.get(k + 1).copied().unwrap_or(0);
                if est_per_val < 42 {
                    break;
                }
                k += 1;
                let ic = &idx.columns[k];
                if let Some(rhs_expr) = conjuncts
                    .iter()
                    .find_map(|conj| match_index_col_eq(conj, ic, tbl, schema_name, alias))
                {
                    skip_scan_cols = k;
                    prefix_exprs.push(rhs_expr);
                    // Also check subsequent columns after `k`!
                    for next_ic in idx.columns.iter().skip(k + 1) {
                        if let Some(next_rhs) = conjuncts.iter().find_map(|conj| {
                            match_index_col_eq(conj, next_ic, tbl, schema_name, alias)
                        }) {
                            prefix_exprs.push(next_rhs);
                        } else {
                            break;
                        }
                    }
                    break;
                }
                let mut skip_low = None;
                let mut skip_high = None;
                for conj in &conjuncts {
                    if let Some((op, rhs)) =
                        match_index_col_range(conj, ic, tbl, schema_name, alias)
                        && !ic.sort_order.desc
                    {
                        match op {
                            BinaryOp::Gt if skip_low.is_none() => {
                                skip_low = Some(RangeBound {
                                    expr: rhs,
                                    inclusive: false,
                                });
                            }
                            BinaryOp::Ge if skip_low.is_none() => {
                                skip_low = Some(RangeBound {
                                    expr: rhs,
                                    inclusive: true,
                                });
                            }
                            BinaryOp::Lt if skip_high.is_none() => {
                                skip_high = Some(RangeBound {
                                    expr: rhs,
                                    inclusive: false,
                                });
                            }
                            BinaryOp::Le if skip_high.is_none() => {
                                skip_high = Some(RangeBound {
                                    expr: rhs,
                                    inclusive: true,
                                });
                            }
                            _ => {}
                        }
                    }
                }
                if skip_low.is_some() || skip_high.is_some() {
                    skip_scan_cols = k;
                    range_col_idx = Some(k);
                    lower = skip_low;
                    upper = skip_high;
                    break;
                }
            }
        }

        let n_eq = skip_scan_cols + prefix_exprs.len() + prefix_in_lists.len();
        let has_search = n_eq > 0 || range_col_idx.is_some();

        if has_search {
            // Compute search cost (`where.c`: `aiRowLogEst[nEq]` + IN multiplier + skip-scan multiplier + range discount + table lookup cost)
            let mut r_size = idx_est
                .get(n_eq.min(idx_est.len().saturating_sub(1)))
                .copied()
                .unwrap_or(0);
            if range_col_idx.is_some() {
                if lower.is_some() {
                    r_size = (r_size - 10).max(0);
                }
                if upper.is_some() {
                    r_size = (r_size - 10).max(0);
                }
            }
            let mut n_seeks_log: i16 = 0;
            let mut has_in_table = false;
            for (_, list) in &prefix_in_lists {
                if list.len() == 1 && matches!(list[0], Expr::InTable { .. }) {
                    has_in_table = true;
                }
                n_seeks_log = n_seeks_log.saturating_add(estimate_in_expr_list_log(list, schema));
            }
            if skip_scan_cols > 0 {
                // Number of distinct prefixes of length `skip_scan_cols` is `idx_est[0] - idx_est[skip_scan_cols]`
                let n_distinct_skip =
                    (idx_est[0] - idx_est.get(skip_scan_cols).copied().unwrap_or(0)).max(10);
                n_seeks_log = n_seeks_log.saturating_add(n_distinct_skip);
            }
            let total_rows_out = r_size.saturating_add(n_seeks_log);
            // Seek overhead (~10 per seek) + scanning `total_rows_out` index entries
            let mut cost = sqlite_log_est_add(n_seeks_log + 10, total_rows_out);
            if !is_covering {
                // Table lookup per index hit (`where.c`: `rRun = sqlite3LogEstAdd(rRun, rSize + 16)`)
                cost = sqlite_log_est_add(cost, total_rows_out + 15);
            }
            if idx.where_clause.is_some() {
                // Slight bonus for usable partial index when costs are close
                cost = cost.saturating_sub(2);
            }

            let is_uniq = idx.unique
                && n_eq == idx.columns.len()
                && prefix_in_lists.is_empty()
                && skip_scan_cols == 0;
            let better = if cost != best_cost {
                cost < best_cost
            } else if is_covering && idx_sz != best_sz {
                idx_sz < best_sz
            } else if has_in_table {
                true
            } else {
                (is_uniq && !best_is_uniq) || (is_uniq == best_is_uniq && n_eq > best_eq_len)
            };

            if better {
                best_cost = cost;
                best_sz = idx_sz;
                best_is_uniq = is_uniq;
                best_eq_len = n_eq;
                if prefix_in_lists.is_empty() && range_col_idx.is_none() && skip_scan_cols == 0 {
                    best_plan = AccessPlan::IndexSeek {
                        index: idx,
                        prefix_exprs,
                        is_covering,
                    };
                } else {
                    best_plan = AccessPlan::IndexRangeScan {
                        index: idx,
                        prefix_exprs,
                        prefix_in_lists,
                        range_col_idx,
                        lower,
                        upper,
                        is_covering,
                        skip_scan_cols,
                    };
                }
            }
        } else {
            // Full index scan candidate (`where.c:4235-4254, 5823-5832`):
            // Eligible when:
            //   1. Forced by `INDEXED BY`, OR
            //   2. `is_covering && idx_sz < tab_sz`, OR
            //   3. Usable partial index (`idx.where_clause.is_some()`), OR
            //   4. Satisfies `ORDER BY`
            if is_primary_without_rowid {
                continue;
            }
            let satisfies_ob = !ctx.order_by.is_empty()
                && index_satisfies_order_by(&idx, tbl, schema_name, alias, selection, ctx.order_by);
            let eligible_full_scan = forced_idx_name.is_some()
                // (where.c: "... && sqlite3GlobalConfig.bUseCis && OptimizationEnabled(pWInfo->pParse->db, SQLITE_CoverIdxScan)")
                || (is_covering
                    && idx_sz < tab_sz
                    && crate::global_covering_index_scan()
                    && optimization_enabled(sqliters_codegen::consts::SQLITE_CoverIdxScan))
                || idx.where_clause.is_some()
                || satisfies_ob;
            if eligible_full_scan {
                let r_size = idx_est.first().copied().unwrap_or(tbl_row_est);
                let mut cost = full_index_scan_cost(r_size, idx_sz, tab_sz, is_covering);
                if satisfies_ob {
                    // Saves an external sorter pass (~ 3 * r_size)
                    cost = cost.saturating_sub(16);
                }
                if idx.where_clause.is_some() && !idx.stat1.as_ref().is_some_and(|s| s.has_stat1) {
                    cost = cost.saturating_sub(4);
                }
                let better = if cost != best_cost {
                    cost < best_cost
                } else if idx_sz != best_sz {
                    idx_sz < best_sz
                } else if let AccessPlan::IndexFullScan {
                    index: ref best_idx,
                    ..
                } = best_plan
                {
                    // Equal cost: C keeps the WhereLoop it built first, and it builds them in
                    // `pTab->pIndex` order (newest index first).
                    let order = crate::engine::dml_ordered_indexes(
                        tbl,
                        &schema.indexes_for_table(&tbl.name),
                    );
                    let pos = |name: &str| order.iter().position(|i| i.name == name);
                    match (pos(&idx.name), pos(&best_idx.name)) {
                        (Some(a), Some(b)) => a < b,
                        _ => false,
                    }
                } else {
                    false
                };
                if better {
                    best_cost = cost;
                    best_sz = idx_sz;
                    best_is_uniq = false;
                    best_eq_len = 0;
                    best_plan = AccessPlan::IndexFullScan {
                        index: idx,
                        is_covering,
                    };
                }
            }
        }
    }

    best_plan
}

pub(crate) fn choose_plain_table_plan(
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
    selection: Option<&Expr>,
    schema: &Schema,
    ctx: QueryPlanContext<'_>,
    allow_wr_autoindex_covering: bool,
) -> AccessPlan {
    let plan = choose_access_plan_with_context(tbl, schema_name, alias, selection, schema, ctx);
    if allow_wr_autoindex_covering
        && tbl.without_rowid
        && selection.is_none()
        && ctx.indexed_by.is_none()
        && ctx.order_by.is_empty()
        && ctx.group_by.is_empty()
        && ctx.having.is_none()
        && ctx.projection.is_some_and(crate::engine::is_simple_covering_projection)
    {
        let covering_index = match &plan {
            AccessPlan::IndexFullScan { index, is_covering: true } => Some(index),
            _ => None,
        };
        if tbl.stat1.has_stat1 || covering_index.is_some() {
            return choose_unordered_without_rowid_scan(
                tbl, schema_name, alias, schema, &ctx, covering_index, true,
            ).unwrap_or(plan);
        }
    }
    plan
}

/// With no competing secondary loop, price a fully covering explicit index
/// against the WITHOUT ROWID primary-key scan as SQLite does for DELETE.
pub(crate) fn choose_wr_delete_covering_scan(
    tbl: &TableSchema,
    schema_name: &str,
    schema: &Schema,
) -> Option<AccessPlan> {
    if !tbl.without_rowid
        || tbl.columns.len() > 63
        || tbl.columns.iter().any(|column| {
            column.generated.is_some()
                || column.collation != Collation::Binary
                || column.custom_collation.is_some()
        })
    {
        return None;
    }
    let indexes = schema.indexes_for_table(&tbl.name);
    let [index] = indexes.as_slice() else {
        return None;
    };
    if index.is_autoindex
        || index.unique
        || index.where_clause.is_some()
        || index.columns.len() != 1
        || index.columns.len() + index.trailing_pk_cols.len() != tbl.columns.len()
        || index
            .columns
            .iter()
            .chain(&index.trailing_pk_cols)
            .any(|key| {
                key.col_idx.is_none()
                    || key.sort_order.collation != Collation::Binary
                    || key.sort_order.custom_collation.is_some()
            })
    {
        return None;
    }

    // In sqlite3CreateIndex an explicit index isCovering only if it stores
    // every table column. For this DELETE full-scan candidate model that
    // check with the existing covering projection and scan cost comparison.
    let ctx = QueryPlanContext {
        projection: Some(&[ResultColumn::Star]),
        ..Default::default()
    };
    choose_unordered_without_rowid_scan(tbl, schema_name, None, schema, &ctx, None, false)
        .filter(|plan| matches!(plan, AccessPlan::IndexFullScan { is_covering: true, .. }))
}

/// Compare full scans of the primary and secondary B-trees when there is
/// no predicate or ordering requirement to price.
fn choose_unordered_without_rowid_scan(
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
    schema: &Schema,
    ctx: &QueryPlanContext<'_>,
    covering_index: Option<&IndexSchema>,
    is_select: bool,
) -> Option<AccessPlan> {
    let indexes = schema.indexes_for_table(&tbl.name);
    let index_is_covering = |idx: &IndexSchema| {
        if is_select && idx.is_autoindex && idx.origin == "u" {
            // build.c fills colNotIdxed before convertToWithoutRowidTable
            // appends the PRIMARY KEY trailer to an automatic UNIQUE index.
            let mut mask = idx.clone();
            mask.trailing_pk_cols.clear();
            index_is_covering_for_query(&mask, tbl, schema_name, alias, None, ctx)
        } else {
            index_is_covering_for_query(idx, tbl, schema_name, alias, None, ctx)
        }
    };
    if is_select
        && (!tbl.without_rowid
            || tbl.columns.len() > 63
            || tbl.columns.iter().any(|col| {
                col.generated.is_some() || col.custom_collation.is_some()
            })
            || indexes.iter().any(|idx| {
                idx.columns.iter().any(|key| {
                    key.col_idx.is_none() || key.sort_order.custom_collation.is_some()
                })
            }))
    {
        return None;
    }
    if is_select && !tbl.stat1.has_stat1 {
        let index = covering_index?;
        if !index.is_autoindex
            || index.origin != "u"
            || index.trailing_pk_cols.is_empty()
            || index_is_covering(index)
        {
            return None;
        }
    }
    let has_statistics = tbl.stat1.has_stat1
        || tbl.without_rowid_pk_stat1.is_some()
        || indexes.iter().any(|idx| idx.stat1.is_some());
    if has_statistics
        && (!is_select
            || schema.stat1_rows.iter().any(|(table, _, stats)| {
                table.eq_ignore_ascii_case(&tbl.name)
                    && stats.split_ascii_whitespace().any(|value| {
                        !value.bytes().all(|byte| byte.is_ascii_digit())
                    })
            }))
    {
        return None;
    }
    // build.c estimateTableWidth adds one unit with iPKey < 0, including
    // WITHOUT ROWID. The PRIMARY KEY index contains only stored columns.
    let mut table_width = 1;
    let mut primary_width = 0;
    for col in &tbl.columns {
        let width = u64::from(col.estimated_width());
        table_width += width;
        if !col.generated.as_ref().is_some_and(|(_, stored)| !stored) {
            primary_width += width;
        }
    }
    let table_size = sqlite_log_est(table_width * 4).max(1);
    let primary_size = sqlite_log_est(primary_width * 4);
    let mut best_plan = AccessPlan::FullScan;
    let mut best_cost = i16::MAX;
    // C keeps the first equal-cost loop with the same estimated output
    // count. Use the pTable->pIndex order, including the PRIMARY KEY.
    for idx in crate::engine::ordered_table_indexes(tbl, &indexes) {
        if idx.where_clause.is_some() || idx.is_unordered() {
            continue;
        }
        let is_primary = idx.origin == "pk" && idx.root_pgno == tbl.root_pgno;
        let is_covering = is_primary || index_is_covering(&idx);
        let index_size = if is_primary {
            primary_size
        } else {
            idx.default_sz_idx_row(tbl)
        };
        let row_estimate = idx
            .stat1
            .as_ref()
            .and_then(|stat| stat.row_log_est.first().copied())
            // sqlite3DefaultRowEst floors the estimate at 1000 rows when
            // the index lacks its own ANALYZE statistics.
            .unwrap_or(tbl.stat1.n_row_log_est.max(sqlite_log_est(1000)));
        let cost = full_index_scan_cost(row_estimate, index_size, table_size, is_covering);
        if cost < best_cost {
            best_cost = cost;
            best_plan = if is_primary {
                AccessPlan::FullScan
            } else {
                AccessPlan::IndexFullScan {
                    index: idx,
                    is_covering,
                }
            };
        }
    }
    Some(best_plan)
}

fn full_index_scan_cost(r_size: i16, index_size: i16, table_size: i16, is_covering: bool) -> i16 {
    let cost = r_size + 1 + (15 * index_size) / table_size;
    if is_covering {
        cost
    } else {
        sqlite_log_est_add(cost, r_size + 16)
    }
}

fn is_rowid_or_ipk_name(tbl: &TableSchema, col_name: &str) -> bool {
    tbl.is_implicit_rowid_name(col_name)
        || tbl
            .rowid_alias_col
            .is_some_and(|ipk| tbl.columns[ipk].name.eq_ignore_ascii_case(col_name))
}

fn collect_and_conjuncts<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    if let Expr::Binary {
        left,
        op: BinaryOp::And,
        right,
    } = expr
    {
        collect_and_conjuncts(left, out);
        collect_and_conjuncts(right, out);
    } else {
        out.push(expr);
    }
}

fn collect_and_conjuncts_with_between(expr: &Expr, out: &mut Vec<Expr>) {
    if let Expr::Binary {
        left,
        op: BinaryOp::And,
        right,
    } = expr
    {
        collect_and_conjuncts_with_between(left, out);
        collect_and_conjuncts_with_between(right, out);
    } else if let Expr::Between {
        expr: target,
        low,
        high,
        negated: false,
    } = expr
    {
        out.push(Expr::Binary {
            left: target.clone(),
            op: BinaryOp::Ge,
            right: low.clone(),
        });
        out.push(Expr::Binary {
            left: target.clone(),
            op: BinaryOp::Le,
            right: high.clone(),
        });
        out.push(expr.clone());
    } else if let Expr::Binary {
        left: d1,
        op: BinaryOp::Or,
        right: d2,
    } = expr
    {
        if !matches!(
            d1.as_ref(),
            Expr::Binary {
                op: BinaryOp::Or,
                ..
            }
        ) && !matches!(
            d2.as_ref(),
            Expr::Binary {
                op: BinaryOp::Or,
                ..
            }
        ) {
            let mut sub1 = Vec::new();
            let mut sub2 = Vec::new();
            collect_and_conjuncts(d1, &mut sub1);
            collect_and_conjuncts(d2, &mut sub2);
            for &e1 in &sub1 {
                for &e2 in &sub2 {
                    if let (
                        Expr::Binary {
                            left: l1,
                            op: op1,
                            right: r1,
                        },
                        Expr::Binary {
                            left: l2,
                            op: op2,
                            right: r2,
                        },
                    ) = (e1, e2)
                        && l1 == l2
                        && r1 == r2
                    {
                        if matches!(op1, BinaryOp::Eq | BinaryOp::Lt | BinaryOp::Le)
                            && matches!(op2, BinaryOp::Eq | BinaryOp::Lt | BinaryOp::Le)
                        {
                            let combined = if op1 == op2 { *op1 } else { BinaryOp::Le };
                            out.push(Expr::Binary {
                                left: l1.clone(),
                                op: combined,
                                right: r1.clone(),
                            });
                        } else if matches!(op1, BinaryOp::Eq | BinaryOp::Gt | BinaryOp::Ge)
                            && matches!(op2, BinaryOp::Eq | BinaryOp::Gt | BinaryOp::Ge)
                        {
                            let combined = if op1 == op2 { *op1 } else { BinaryOp::Ge };
                            out.push(Expr::Binary {
                                left: l1.clone(),
                                op: combined,
                                right: r1.clone(),
                            });
                        }
                    }
                }
            }
        }
        out.push(expr.clone());
    } else {
        out.push(expr.clone());
    }
}

fn extract_table_col_eq(
    expr: &Expr,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> Option<(String, Expr)> {
    let Expr::Binary {
        left,
        op: BinaryOp::Eq,
        right,
    } = expr
    else {
        return None;
    };

    if let Some(cname) = match_single_table_col(left, tbl, schema_name, alias)
        && !matches!(right.as_ref(), Expr::Collate { .. })
        && expr_is_table_independent(right)
    {
        return Some((cname, (**right).clone()));
    }
    if let Some(cname) = match_single_table_col(right, tbl, schema_name, alias)
        && !matches!(left.as_ref(), Expr::Collate { .. })
        && expr_is_table_independent(left)
    {
        return Some((cname, (**left).clone()));
    }
    None
}

fn extract_table_col_in_list(
    expr: &Expr,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> Option<(String, Vec<Expr>)> {
    let Expr::InList {
        expr: lhs,
        list,
        negated: false,
    } = expr
    else {
        return None;
    };
    let cname = match_single_table_col(lhs, tbl, schema_name, alias)?;
    if list.iter().all(expr_is_table_independent) {
        Some((cname, list.clone()))
    } else {
        None
    }
}

fn extract_table_col_range(
    expr: &Expr,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> Option<(String, BinaryOp, Expr)> {
    let Expr::Binary { left, op, right } = expr else {
        return None;
    };
    match op {
        BinaryOp::Gt | BinaryOp::Ge | BinaryOp::Lt | BinaryOp::Le => {}
        _ => return None,
    }
    if let Some(cname) = match_single_table_col(left, tbl, schema_name, alias)
        && !matches!(right.as_ref(), Expr::Collate { .. })
        && expr_is_table_independent(right)
    {
        return Some((cname, *op, (**right).clone()));
    }
    if let Some(cname) = match_single_table_col(right, tbl, schema_name, alias)
        && !matches!(left.as_ref(), Expr::Collate { .. })
        && expr_is_table_independent(left)
    {
        let flipped = match op {
            BinaryOp::Gt => BinaryOp::Lt,
            BinaryOp::Ge => BinaryOp::Le,
            BinaryOp::Lt => BinaryOp::Gt,
            BinaryOp::Le => BinaryOp::Ge,
            _ => return None,
        };
        return Some((cname, flipped, (**left).clone()));
    }
    None
}

fn extract_table_col_between(
    expr: &Expr,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> Option<(String, Expr, Expr)> {
    let Expr::Between {
        expr: target,
        low,
        high,
        negated: false,
    } = expr
    else {
        return None;
    };
    let cname = match_single_table_col(target, tbl, schema_name, alias)?;
    if expr_is_table_independent(low) && expr_is_table_independent(high) {
        Some((cname, (**low).clone(), (**high).clone()))
    } else {
        None
    }
}

pub(crate) fn match_index_col_target(
    candidate: &Expr,
    ic: &IndexedColSchema,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> Option<(TypeAffinity, Collation)> {
    let (candidate_inner, explicit_coll_name) = match candidate {
        Expr::Collate { expr, collation } => (expr.as_ref(), Some(collation.as_str())),
        other => (other, None),
    };
    if let Some(ci) = ic.col_idx {
        let cname = match_single_table_col(candidate_inner, tbl, schema_name, alias)?;
        if !cname.eq_ignore_ascii_case(&ic.name) {
            return None;
        }
        let col_coll_name = explicit_coll_name.unwrap_or_else(|| tbl.columns[ci].collation_name());
        if !ic
            .sort_order
            .collation_name()
            .eq_ignore_ascii_case(col_coll_name)
        {
            return None;
        }
        Some((tbl.columns[ci].affinity, ic.sort_order.collation))
    } else if let Some(ref idx_expr) = ic.expr {
        // Expression index column or rowid index column!
        if expr_ast_equiv_for_table(candidate_inner, idx_expr, tbl, schema_name, alias) {
            let expr_coll_name =
                explicit_coll_name.unwrap_or_else(|| infer_expr_collation_name(idx_expr, tbl));
            if !ic
                .sort_order
                .collation_name()
                .eq_ignore_ascii_case(expr_coll_name)
            {
                return None;
            }
            let aff = compiler_expr_affinity(idx_expr, Some((tbl, schema_name)), None)
                .unwrap_or(TypeAffinity::Blob);
            Some((aff, ic.sort_order.collation))
        } else {
            None
        }
    } else {
        None
    }
}

pub(crate) fn stock_extremum_arg<'e>(expr: &'e Expr, functions: &FunctionRegistry) -> Option<(bool, &'e Expr)> {
    let Expr::FunctionCall {
        name, distinct: false, args: FunctionArgs::Exprs(args), filter: None, over: None,
    } = expr else {
        return None;
    };
    let is_max = name.eq_ignore_ascii_case("max");
    if (!is_max && !name.eq_ignore_ascii_case("min"))
        || functions.scalar_mask_matches(name, Some(1))
        || functions.find_scalar(name, 1).is_some()
        || functions.find_aggregate(name, 1).is_some()
    {
        return None;
    }
    let [arg] = args.as_slice() else { return None };
    Some((is_max, arg))
}

pub(crate) fn ordinary_extremum_index(
    index: &IndexSchema,
    collations: &CollationRegistry,
    partial_where_proven: bool,
) -> bool {
    (index.where_clause.is_none() || partial_where_proven)
        && ordinary_extremum_index_shape(index, collations)
}

pub(crate) fn ordinary_extremum_index_shape(index: &IndexSchema, collations: &CollationRegistry) -> bool {
    !index.is_unordered()
        && !index.stat1.as_ref().is_some_and(|stats| stats.has_stat1)
        && index.columns.iter().all(|column| {
            column.col_idx.is_some()
                && column.sort_order.custom_collation.is_none()
                && collations.get_custom(column.sort_order.collation_name()).is_none()
        })
}

fn extremum_equality_prefix(
    selection: &Expr,
    prefix: &IndexedColSchema,
    table: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> Option<Expr> {
    let value = match_index_col_eq(selection, prefix, table, schema_name, alias).or_else(|| {
        let Expr::Binary { left, op: BinaryOp::Eq, right } = selection else {
            return None;
        };
        [(left.as_ref(), right.as_ref()), (right.as_ref(), left.as_ref())]
            .into_iter()
            .find_map(|(target, value)| {
                let (Expr::Column(_), Expr::Collate { expr, collation }) = (target, value) else {
                    return None;
                };
                // A COLLATE on the literal selects the same comparison as this index key.
                if !prefix.sort_order.collation_name().eq_ignore_ascii_case(collation) {
                    return None;
                }
                match_index_col_target(target, prefix, table, schema_name, alias)?;
                let literal = expr.as_ref();
                matches!(literal, Expr::Integer(_) | Expr::Float(_) | Expr::String(_))
                    .then(|| literal.clone())
            })
    })?;
    matches!(value, Expr::Integer(_) | Expr::Float(_) | Expr::String(_) | Expr::Bind(BindParam::Numbered(1)))
        .then_some(value)
}

/// An ordered scan for a lone stock MIN or MAX on an ordinary rowid index.
#[allow(clippy::too_many_arguments)]
pub(crate) fn ordered_extremum_index_scan(
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
    selection: Option<&Expr>,
    projection: &[ResultColumn],
    schema: &Schema,
    functions: &FunctionRegistry,
    collations: &CollationRegistry,
) -> Option<(AccessPlan, bool)> {
    let [ResultColumn::Expr { expr, .. }] = projection else { return None };
    let (is_max, arg) = stock_extremum_arg(expr, functions)?;
    if tbl.without_rowid || tbl.stat1.has_stat1 {
        return None;
    }
    let inner = match arg {
        Expr::Collate { expr, .. } => expr.as_ref(),
        _ => arg,
    };
    if !matches!(inner, Expr::Column(_)) {
        return None;
    }
    let mut ordered = schema.indexes_for_table(&tbl.name).into_iter().filter_map(|index| {
        if !ordinary_extremum_index(&index, collations, false) {
            return None;
        }
        let (key, equality) = match (selection, index.columns.as_slice()) {
            (None, [key]) => (key, None),
            (Some(selection), [prefix, key]) => {
                let value = extremum_equality_prefix(selection, prefix, tbl, schema_name, alias)?;
                (key, Some(value))
            }
            _ => return None,
        };
        match_index_col_target(arg, key, tbl, schema_name, alias)?;
        let reverse = key.sort_order.desc != is_max;
        let plan = if let Some(value) = equality {
            AccessPlan::IndexSeek {
                index,
                prefix_exprs: vec![value],
                is_covering: true,
            }
        } else {
            AccessPlan::IndexFullScan { index, is_covering: true }
        };
        Some((plan, reverse))
    });
    let selected = ordered.next()?;
    ordered.next().is_none().then_some(selected)
}

/// An indexed extremum whose equality prefix can use bound-value selectivity.
pub(crate) fn small_int_bound_extremum_index(
    stmt: Option<&Stmt>,
    db_set: &DatabaseSet,
    functions: &FunctionRegistry,
    collations: &CollationRegistry,
) -> bool {
    let Some(Stmt::Select(select)) = stmt else { return false };
    let SelectCore::Select {
        distinct: false, projection, from: Some(from), selection: Some(selection), group_by,
        having: None, windows,
    } = &select.body.head else { return false };
    if !select.ctes.is_empty() || !select.body.compounds.is_empty() || !select.order_by.is_empty()
        || select.limit.is_some() || !from.joins.is_empty() || !group_by.is_empty() || !windows.is_empty()
    {
        return false;
    }
    let TableOrSubquery::Table { name, alias: None, indexed_by: None, table_args: None, .. } = &from.head
    else { return false };
    let Expr::Binary { left, op: BinaryOp::Eq, right } = selection else { return false };
    if !matches!(left.as_ref(), Expr::Column(_)) || !matches!(right.as_ref(), Expr::Bind(BindParam::Numbered(1))) {
        return false;
    }
    let Ok((DatabaseId::MAIN, table, schema_name)) = crate::engine::resolve_table_for_query_in_set(db_set, name)
    else { return false };
    let Some(slot) = db_set.slot(DatabaseId::MAIN) else { return false };
    let Some((AccessPlan::IndexSeek { index, .. }, _)) = ordered_extremum_index_scan(
        &table, &schema_name, None, Some(selection), projection, &slot.schema, functions, collations,
    ) else { return false };
    index.columns[0].col_idx.is_some_and(|column| {
        matches!(table.columns[column].affinity, TypeAffinity::Integer | TypeAffinity::Text)
    })
}

/// C walks equal-cost ordinary covering indexes in catalog order. A paired RTRIM
/// extremum keeps the input representation chosen by that order.
pub(crate) fn rtrim_extremum_pair_index(
    select: &SelectStmt,
    db_set: &DatabaseSet,
    functions: &FunctionRegistry,
    collations: &CollationRegistry,
) -> Option<String> {
    let SelectCore::Select {
        distinct: false, projection, from: Some(from), selection, group_by, having: None, windows,
    } = &select.body.head else {
        return None;
    };
    let TableOrSubquery::Table { name, alias: None, indexed_by: None, table_args: None, .. } = &from.head else {
        return None;
    };
    if !from.joins.is_empty() || !windows.is_empty() || !select.ctes.is_empty()
        || !select.body.compounds.is_empty() || select.limit.is_some()
        || name.schema.is_some() || collations.get_custom("RTRIM").is_some()
        || db_set.c_flags_toggled() & sqliters_codegen::consts::SQLITE_ReverseOrder != 0
    {
        return None;
    }
    let (id, table, schema_name) = crate::engine::resolve_table_for_query_in_set(db_set, name).ok()?;
    if id != DatabaseId::MAIN || table.without_rowid || table.stat1.has_stat1 {
        return None;
    }
    let (group, pair) = match (group_by.as_slice(), projection.as_slice()) {
        ([], [_, _]) if select.order_by.is_empty() => {
            let (name, value) = extract_table_col_eq(selection.as_ref()?, &table, &schema_name, None)?;
            if !matches!(value, Expr::Integer(_)) {
                return None;
            }
            (name, projection.as_slice())
        }
        ([group @ Expr::Column(_)], [ResultColumn::Expr { expr, .. }, pair @ ..])
            if expr == group && pair.len() == 2
                && matches!(select.order_by.as_slice(), [term]
                    if term.expr == *group && term.nulls_last.is_none()) =>
        {
            let name = match_single_table_col(group, &table, &schema_name, None)?;
            if let Some(predicate) = selection {
                let (filtered, _, bound) = extract_table_col_range(predicate, &table, &schema_name, None)?;
                if !filtered.eq_ignore_ascii_case(&name) || !matches!(bound, Expr::Integer(_)) {
                    return None;
                }
            }
            (name, pair)
        }
        _ => return None,
    };
    let [ResultColumn::Expr { expr: min, .. }, ResultColumn::Expr { expr: max, .. }] = pair else {
        return None;
    };
    let (false, min_arg) = stock_extremum_arg(min, functions)? else { return None };
    let (true, max_arg) = stock_extremum_arg(max, functions)? else { return None };
    let Expr::Collate { expr, collation } = min_arg else { return None };
    if min_arg != max_arg || !collation.eq_ignore_ascii_case("RTRIM") {
        return None;
    }
    let group_column = table.columns.iter().find(|column| column.name.eq_ignore_ascii_case(&group))?;
    if group_column.affinity != TypeAffinity::Integer
        || !group_column.collation_name().eq_ignore_ascii_case("BINARY")
    {
        return None;
    }
    let arg = match_single_table_col(expr, &table, &schema_name, None)?;
    let schema = &db_set.slot(id)?.schema;
    let indexes = crate::engine::ordered_table_indexes(&table, &schema.indexes_for_table(&table.name));
    let mut candidates = indexes.into_iter().filter(|index| {
        ordinary_extremum_index(index, collations, false)
            && matches!(index.columns.as_slice(), [prefix, key]
                if prefix.name.eq_ignore_ascii_case(&group) && key.name.eq_ignore_ascii_case(&arg)
                    && prefix.sort_order.collation == Collation::Binary && !prefix.sort_order.desc
                    && key.sort_order.desc)
    });
    let index = candidates.next()?;
    candidates.next().map(|_| index.name)
}

fn match_index_col_eq(
    conj: &Expr,
    ic: &IndexedColSchema,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> Option<Expr> {
    let Expr::Binary { left, op, right } = conj else {
        return None;
    };
    if *op != BinaryOp::Eq {
        return None;
    }
    if let Some((idx_aff, _)) = match_index_col_target(left, ic, tbl, schema_name, alias)
        && !matches!(right.as_ref(), Expr::Collate { .. })
        && expr_is_table_independent(right)
    {
        let rhs_aff = compiler_expr_affinity(right, Some((tbl, schema_name)), alias);
        let comp_aff = sqlite_compare_affinity(Some(idx_aff), rhs_aff);
        if index_affinity_ok(comp_aff, idx_aff) {
            return Some((**right).clone());
        }
    }
    if let Some((idx_aff, _)) = match_index_col_target(right, ic, tbl, schema_name, alias)
        && !matches!(left.as_ref(), Expr::Collate { .. })
        && expr_is_table_independent(left)
    {
        let rhs_aff = compiler_expr_affinity(left, Some((tbl, schema_name)), alias);
        let comp_aff = sqlite_compare_affinity(Some(idx_aff), rhs_aff);
        if index_affinity_ok(comp_aff, idx_aff) {
            return Some((**left).clone());
        }
    }
    None
}

fn match_index_col_in_list(
    conj: &Expr,
    ic: &IndexedColSchema,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> Option<Vec<Expr>> {
    let Expr::InList {
        expr: lhs,
        list,
        negated: false,
    } = conj
    else {
        return None;
    };
    let _ = match_index_col_target(lhs, ic, tbl, schema_name, alias)?;
    if list.iter().all(expr_is_table_independent) {
        Some(list.clone())
    } else {
        None
    }
}

fn match_index_col_in_table(
    conj: &Expr,
    ic: &IndexedColSchema,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
    schema: &Schema,
) -> Option<Vec<Expr>> {
    let Expr::InTable {
        expr: lhs,
        table,
        negated: false,
    } = conj
    else {
        return None;
    };
    let _ = match_index_col_target(lhs, ic, tbl, schema_name, alias)?;
    let rhs_tbl = schema.find_table(&table.name)?;
    if rhs_tbl.columns.len() == 1 {
        Some(vec![Expr::InTable {
            expr: Box::new(Expr::Null),
            table: table.clone(),
            negated: false,
        }])
    } else {
        None
    }
}

fn estimate_in_expr_list_log(list: &[Expr], schema: &Schema) -> i16 {
    if list.len() == 1
        && let Expr::InTable { table, .. } = &list[0]
    {
        return schema
            .find_table(&table.name)
            .map(|t| t.stat1.n_row_log_est)
            .unwrap_or(100);
    }
    sqlite_log_est((list.len().max(1)) as u64)
}

fn match_index_col_range(
    conj: &Expr,
    ic: &IndexedColSchema,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> Option<(BinaryOp, Expr)> {
    let Expr::Binary { left, op, right } = conj else {
        return None;
    };
    match op {
        BinaryOp::Gt | BinaryOp::Ge | BinaryOp::Lt | BinaryOp::Le => {}
        _ => return None,
    }
    if let Some((idx_aff, _)) = match_index_col_target(left, ic, tbl, schema_name, alias)
        && !matches!(right.as_ref(), Expr::Collate { .. })
        && expr_is_table_independent(right)
    {
        let rhs_aff = compiler_expr_affinity(right, Some((tbl, schema_name)), alias);
        let comp_aff = sqlite_compare_affinity(Some(idx_aff), rhs_aff);
        if index_affinity_ok(comp_aff, idx_aff) {
            return Some((*op, (**right).clone()));
        }
    }
    if let Some((idx_aff, _)) = match_index_col_target(right, ic, tbl, schema_name, alias)
        && !matches!(left.as_ref(), Expr::Collate { .. })
        && expr_is_table_independent(left)
    {
        let rhs_aff = compiler_expr_affinity(left, Some((tbl, schema_name)), alias);
        let comp_aff = sqlite_compare_affinity(Some(idx_aff), rhs_aff);
        if index_affinity_ok(comp_aff, idx_aff) {
            let flipped = match op {
                BinaryOp::Gt => BinaryOp::Lt,
                BinaryOp::Ge => BinaryOp::Le,
                BinaryOp::Lt => BinaryOp::Gt,
                BinaryOp::Le => BinaryOp::Ge,
                _ => return None,
            };
            return Some((flipped, (**left).clone()));
        }
    }
    None
}

fn match_index_col_between(
    conj: &Expr,
    ic: &IndexedColSchema,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> Option<(Expr, Expr)> {
    let Expr::Between {
        expr: target,
        low,
        high,
        negated: false,
    } = conj
    else {
        return None;
    };
    let (idx_aff, _) = match_index_col_target(target, ic, tbl, schema_name, alias)?;
    if !expr_is_table_independent(low) || !expr_is_table_independent(high) {
        return None;
    }
    let low_aff = sqlite_compare_affinity(
        Some(idx_aff),
        compiler_expr_affinity(low, Some((tbl, schema_name)), alias),
    );
    let high_aff = sqlite_compare_affinity(
        Some(idx_aff),
        compiler_expr_affinity(high, Some((tbl, schema_name)), alias),
    );
    if index_affinity_ok(low_aff, idx_aff) && index_affinity_ok(high_aff, idx_aff) {
        Some(((**low).clone(), (**high).clone()))
    } else {
        None
    }
}

/// Checks whether a query `WHERE` expression provably implies a partial index `WHERE` predicate
/// (`whereUsablePartialIndex` / `sqlite3ExprImpliesExpr` / `sqlite3ExprImpliesNonNullRow` in `whereexpr.c` & `expr.c`).
pub fn expr_implies_partial_where(
    query_where: &Expr,
    partial_where: &Expr,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> bool {
    let mut part_conjuncts = Vec::new();
    collect_and_conjuncts(partial_where, &mut part_conjuncts);
    let mut query_conjuncts = Vec::new();
    collect_and_conjuncts(query_where, &mut query_conjuncts);

    part_conjuncts.into_iter().all(|p_conj| {
        // If `p_conj` is `col IS NOT NULL`, check if the entire `query_where` is null-rejecting for `col`
        if let Expr::IsNull {
            expr: inner,
            negated: true,
        } = p_conj
            && let Some(cname) = match_single_table_col(inner, tbl, schema_name, alias)
            && expr_implies_non_null_col(query_where, &cname, tbl, schema_name, alias)
        {
            return true;
        }
        query_conjuncts
            .iter()
            .any(|q_conj| single_conjunct_implies(q_conj, p_conj, tbl, schema_name, alias))
    })
}

fn single_conjunct_implies(
    q: &Expr,
    p: &Expr,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> bool {
    if expr_ast_equiv_for_table(q, p, tbl, schema_name, alias) {
        return true;
    }
    // `OR` in `q`: `(A OR B)` implies `P` if both `A` implies `P` and `B` implies `P`
    if let Expr::Binary {
        left,
        op: BinaryOp::Or,
        right,
    } = q
    {
        return single_conjunct_implies(left, p, tbl, schema_name, alias)
            && single_conjunct_implies(right, p, tbl, schema_name, alias);
    }
    // `OR` in `p`: `Q` implies `(P1 OR P2)` if `Q` is syntactically equivalent to `P1` or `P2`
    // (`sqlite3ExprImpliesExpr` in `sqlite/src/expr.c`).
    if let Expr::Binary {
        left,
        op: BinaryOp::Or,
        right,
    } = p
    {
        return expr_ast_equiv_for_table(q, left, tbl, schema_name, alias)
            || expr_ast_equiv_for_table(q, right, tbl, schema_name, alias);
    }

    // If `p` is `X IS NOT NULL`, any null-rejecting comparison on `X` implies `p`
    if let Expr::IsNull {
        expr: p_inner,
        negated: true,
    } = p
        && expr_rejects_null_of_target(q, p_inner, tbl, schema_name, alias)
    {
        return true;
    }

    // `sqlite3ExprImpliesExpr`: compare `(X op_q C_q)` against `(X op_p C_p)` for constant literals
    if let Some((q_lhs, q_op, q_val)) = extract_expr_op_const(q)
        && let Some((p_lhs, p_op, p_val)) = extract_expr_op_const(p)
        && expr_ast_equiv_for_table(q_lhs, p_lhs, tbl, schema_name, alias)
        && let Some(ord) = compare_const_literals(&q_val, &p_val)
    {
        use std::cmp::Ordering;
        return match (q_op, p_op) {
            (BinaryOp::Eq, BinaryOp::Eq) => ord == Ordering::Equal,
            (BinaryOp::Eq, BinaryOp::Ne) => ord != Ordering::Equal,
            (BinaryOp::Eq, BinaryOp::Gt) => ord == Ordering::Greater,
            (BinaryOp::Eq, BinaryOp::Ge) => ord == Ordering::Greater || ord == Ordering::Equal,
            (BinaryOp::Eq, BinaryOp::Lt) => ord == Ordering::Less,
            (BinaryOp::Eq, BinaryOp::Le) => ord == Ordering::Less || ord == Ordering::Equal,
            (BinaryOp::Gt, BinaryOp::Gt | BinaryOp::Ge | BinaryOp::Ne) => {
                ord == Ordering::Greater || ord == Ordering::Equal
            }
            (BinaryOp::Ge, BinaryOp::Ge) => ord == Ordering::Greater || ord == Ordering::Equal,
            (BinaryOp::Ge, BinaryOp::Gt | BinaryOp::Ne) => ord == Ordering::Greater,
            (BinaryOp::Lt, BinaryOp::Lt | BinaryOp::Le | BinaryOp::Ne) => {
                ord == Ordering::Less || ord == Ordering::Equal
            }
            (BinaryOp::Le, BinaryOp::Le) => ord == Ordering::Less || ord == Ordering::Equal,
            (BinaryOp::Le, BinaryOp::Lt | BinaryOp::Ne) => ord == Ordering::Less,
            _ => false,
        };
    }

    // `X BETWEEN low AND high` implies `X >= low` and `X <= high`
    if let Expr::Between {
        expr: b_target,
        low,
        high,
        negated: false,
    } = q
    {
        let ge_e = Expr::Binary {
            left: b_target.clone(),
            op: BinaryOp::Ge,
            right: low.clone(),
        };
        let le_e = Expr::Binary {
            left: b_target.clone(),
            op: BinaryOp::Le,
            right: high.clone(),
        };
        if single_conjunct_implies(&ge_e, p, tbl, schema_name, alias)
            || single_conjunct_implies(&le_e, p, tbl, schema_name, alias)
        {
            return true;
        }
    }

    // `X IN (c1, c2, ...)` implies `p` if every `X = ci` implies `p`
    if let Expr::InList {
        expr: in_lhs,
        list,
        negated: false,
    } = q
        && !list.is_empty()
    {
        return list.iter().all(|item| {
            let eq = Expr::Binary {
                left: in_lhs.clone(),
                op: BinaryOp::Eq,
                right: Box::new(item.clone()),
            };
            single_conjunct_implies(&eq, p, tbl, schema_name, alias)
        });
    }

    false
}

fn extract_expr_op_const(expr: &Expr) -> Option<(&Expr, BinaryOp, Value)> {
    let Expr::Binary { left, op, right } = expr else {
        return None;
    };
    match op {
        BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Gt | BinaryOp::Ge | BinaryOp::Lt | BinaryOp::Le => {
        }
        _ => return None,
    }
    if let Some(v) = eval_const_literal_for_implication(right) {
        return Some((left.as_ref(), *op, v));
    }
    if let Some(v) = eval_const_literal_for_implication(left) {
        let flipped = match op {
            BinaryOp::Eq => BinaryOp::Eq,
            BinaryOp::Ne => BinaryOp::Ne,
            BinaryOp::Gt => BinaryOp::Lt,
            BinaryOp::Ge => BinaryOp::Le,
            BinaryOp::Lt => BinaryOp::Gt,
            BinaryOp::Le => BinaryOp::Ge,
            _ => return None,
        };
        return Some((right.as_ref(), flipped, v));
    }
    None
}

fn eval_const_literal_for_implication(expr: &Expr) -> Option<Value> {
    match expr {
        Expr::Integer(i) => Some(Value::Integer(*i)),
        Expr::Float(f) => Some(Value::Real(*f)),
        // (a literal above SQLITE_LIMIT_LENGTH is left to OP_String8, which fails)
        Expr::String(s) if s.len() as i64 > i64::from(sqliters_types::limits::current_length_limit()) => None,
        Expr::String(s) => Some(Value::Text(s.clone())),
        Expr::Bool(b) => Some(Value::Integer(i64::from(*b))),
        Expr::Unary {
            op: UnaryOp::Negate,
            expr: inner,
        } => match inner.as_ref() {
            Expr::Integer(i) => i.checked_neg().map(Value::Integer),
            Expr::Float(f) => Some(Value::Real(-*f)),
            _ => None,
        },
        Expr::Unary {
            op: UnaryOp::Plus,
            expr: inner,
        } => eval_const_literal_for_implication(inner),
        _ => None,
    }
}

fn compare_const_literals(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (Value::Integer(x), Value::Integer(y)) => Some(x.cmp(y)),
        (Value::Real(x), Value::Real(y)) => x.partial_cmp(y),
        (Value::Integer(x), Value::Real(y)) => (*x as f64).partial_cmp(y),
        (Value::Real(x), Value::Integer(y)) => x.partial_cmp(&(*y as f64)),
        (Value::Text(x), Value::Text(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

fn expr_rejects_null_of_target(
    q: &Expr,
    target: &Expr,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> bool {
    match q {
        Expr::IsNull {
            expr: inner,
            negated: true,
        } => expr_ast_equiv_for_table(inner, target, tbl, schema_name, alias),
        Expr::Binary { left, op, right } => match op {
            BinaryOp::And => {
                expr_rejects_null_of_target(left, target, tbl, schema_name, alias)
                    || expr_rejects_null_of_target(right, target, tbl, schema_name, alias)
            }
            BinaryOp::Or => {
                expr_rejects_null_of_target(left, target, tbl, schema_name, alias)
                    && expr_rejects_null_of_target(right, target, tbl, schema_name, alias)
            }
            BinaryOp::Eq
            | BinaryOp::Ne
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge => {
                (expr_ast_equiv_for_table(left, target, tbl, schema_name, alias)
                    && !matches!(right.as_ref(), Expr::Null))
                    || (expr_ast_equiv_for_table(right, target, tbl, schema_name, alias)
                        && !matches!(left.as_ref(), Expr::Null))
            }
            _ => false,
        },
        Expr::Between {
            expr: b_e,
            negated: false,
            ..
        } => expr_ast_equiv_for_table(b_e, target, tbl, schema_name, alias),
        Expr::InList {
            expr: in_e,
            list,
            negated: false,
        } => !list.is_empty() && expr_ast_equiv_for_table(in_e, target, tbl, schema_name, alias),
        Expr::Like {
            expr: l_e,
            negated: false,
            ..
        } => expr_ast_equiv_for_table(l_e, target, tbl, schema_name, alias),
        _ => false,
    }
}

fn expr_implies_non_null_col(
    expr: &Expr,
    col_name: &str,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> bool {
    let target = Expr::Column(ColumnRef::unqualified(col_name.to_owned()));
    expr_rejects_null_of_target(expr, &target, tbl, schema_name, alias)
}

pub fn expr_ast_equiv_for_table(
    a: &Expr,
    b: &Expr,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> bool {
    match (a, b) {
        (Expr::Null, Expr::Null) => true,
        (Expr::Bool(x), Expr::Bool(y)) => x == y,
        (Expr::Integer(x), Expr::Integer(y)) => x == y,
        (Expr::Float(x), Expr::Float(y)) => x.to_bits() == y.to_bits(),
        (Expr::String(x), Expr::String(y)) => x == y,
        (Expr::Blob(x), Expr::Blob(y)) => x == y,
        (Expr::Column(ca), Expr::Column(cb)) => {
            if !cref_matches_single_table(ca, tbl, schema_name, alias)
                || !cref_matches_single_table(cb, tbl, schema_name, alias)
            {
                return false;
            }
            if is_rowid_or_ipk_name(tbl, &ca.column) && is_rowid_or_ipk_name(tbl, &cb.column) {
                return true;
            }
            ca.column.eq_ignore_ascii_case(&cb.column)
        }
        (Expr::Unary { op: op_a, expr: ea }, Expr::Unary { op: op_b, expr: eb }) => {
            op_a == op_b && expr_ast_equiv_for_table(ea, eb, tbl, schema_name, alias)
        }
        (
            Expr::Binary {
                left: la,
                op: op_a,
                right: ra,
            },
            Expr::Binary {
                left: lb,
                op: op_b,
                right: rb,
            },
        ) => {
            if op_a == op_b
                && expr_ast_equiv_for_table(la, lb, tbl, schema_name, alias)
                && expr_ast_equiv_for_table(ra, rb, tbl, schema_name, alias)
            {
                return true;
            }
            // Commutative operators (`=`, `!=`, `+`, `*`, `AND`, `OR`)
            if matches!(
                op_a,
                BinaryOp::Eq
                    | BinaryOp::Ne
                    | BinaryOp::Add
                    | BinaryOp::Multiply
                    | BinaryOp::And
                    | BinaryOp::Or
            ) && op_a == op_b
                && expr_ast_equiv_for_table(la, rb, tbl, schema_name, alias)
                && expr_ast_equiv_for_table(ra, lb, tbl, schema_name, alias)
            {
                return true;
            }
            false
        }
        (
            Expr::Collate {
                expr: ea,
                collation: ca,
            },
            Expr::Collate {
                expr: eb,
                collation: cb,
            },
        ) => {
            ca.eq_ignore_ascii_case(cb) && expr_ast_equiv_for_table(ea, eb, tbl, schema_name, alias)
        }
        (
            Expr::IsNull {
                expr: ea,
                negated: na,
            },
            Expr::IsNull {
                expr: eb,
                negated: nb,
            },
        ) => na == nb && expr_ast_equiv_for_table(ea, eb, tbl, schema_name, alias),
        (
            Expr::Cast {
                expr: ea,
                type_name: ta,
            },
            Expr::Cast {
                expr: eb,
                type_name: tb,
            },
        ) => {
            ta.eq_ignore_ascii_case(tb) && expr_ast_equiv_for_table(ea, eb, tbl, schema_name, alias)
        }
        (
            Expr::FunctionCall {
                name: na,
                distinct: da,
                args: aa,
                filter: fa,
                over: None,
            },
            Expr::FunctionCall {
                name: nb,
                distinct: db,
                args: ab,
                filter: fb,
                over: None,
            },
        ) => {
            if !na.eq_ignore_ascii_case(nb) || da != db {
                return false;
            }
            let args_eq = match (aa, ab) {
                (FunctionArgs::Star, FunctionArgs::Star) => true,
                (FunctionArgs::Exprs(esa), FunctionArgs::Exprs(esb)) => {
                    esa.len() == esb.len()
                        && esa
                            .iter()
                            .zip(esb.iter())
                            .all(|(x, y)| expr_ast_equiv_for_table(x, y, tbl, schema_name, alias))
                }
                _ => false,
            };
            let filter_eq = match (fa, fb) {
                (None, None) => true,
                (Some(fx), Some(fy)) => expr_ast_equiv_for_table(fx, fy, tbl, schema_name, alias),
                _ => false,
            };
            args_eq && filter_eq
        }
        (
            Expr::Between {
                expr: ea,
                low: la,
                high: ha,
                negated: na,
            },
            Expr::Between {
                expr: eb,
                low: lb,
                high: hb,
                negated: nb,
            },
        ) => {
            na == nb
                && expr_ast_equiv_for_table(ea, eb, tbl, schema_name, alias)
                && expr_ast_equiv_for_table(la, lb, tbl, schema_name, alias)
                && expr_ast_equiv_for_table(ha, hb, tbl, schema_name, alias)
        }
        (
            Expr::InList {
                expr: ea,
                list: la,
                negated: na,
            },
            Expr::InList {
                expr: eb,
                list: lb,
                negated: nb,
            },
        ) => {
            na == nb
                && la.len() == lb.len()
                && expr_ast_equiv_for_table(ea, eb, tbl, schema_name, alias)
                && la
                    .iter()
                    .zip(lb.iter())
                    .all(|(x, y)| expr_ast_equiv_for_table(x, y, tbl, schema_name, alias))
        }
        (
            Expr::Like {
                expr: ea,
                pattern: pa,
                escape: esca,
                op: opa,
                negated: na,
            },
            Expr::Like {
                expr: eb,
                pattern: pb,
                escape: escb,
                op: opb,
                negated: nb,
            },
        ) => {
            opa == opb
                && na == nb
                && expr_ast_equiv_for_table(ea, eb, tbl, schema_name, alias)
                && expr_ast_equiv_for_table(pa, pb, tbl, schema_name, alias)
                && match (esca, escb) {
                    (None, None) => true,
                    (Some(x), Some(y)) => expr_ast_equiv_for_table(x, y, tbl, schema_name, alias),
                    _ => false,
                }
        }
        _ => false,
    }
}

/// Checks if `idx` covers all columns/expressions of `tbl` referenced anywhere in the query
/// (`SELECT` projection, `WHERE` selection, `GROUP BY`, `HAVING`, `ORDER BY`).
pub(crate) fn index_is_covering_for_query(
    idx: &IndexSchema,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
    selection: Option<&Expr>,
    ctx: &QueryPlanContext<'_>,
) -> bool {
    let Some(proj) = ctx.projection else {
        // DML (`UPDATE` / `DELETE`) or unknown projection requires full table access
        return false;
    };

    let Some(require_direct) =
        generated_index_coverage(idx, tbl, schema_name, alias, selection, ctx, proj)
    else {
        return false;
    };
    let column_covered = |ci| index_query_column_covered(idx, tbl, ci, require_direct);
    let expr_covered = |expr| {
        expr_covered_by_index_with_mode(expr, idx, tbl, schema_name, alias, require_direct)
    };

    for rc in proj {
        match rc {
            ResultColumn::Star => {
                for (ci, _) in tbl.columns.iter().enumerate() {
                    if !column_covered(ci) {
                        return false;
                    }
                }
            }
            ResultColumn::TableStar { table, .. } => {
                let effective_table = alias.unwrap_or(&tbl.name);
                if table.eq_ignore_ascii_case(effective_table)
                    || table.eq_ignore_ascii_case(&tbl.name)
                {
                    for (ci, _) in tbl.columns.iter().enumerate() {
                        if !column_covered(ci) {
                            return false;
                        }
                    }
                }
            }
            ResultColumn::Expr { expr, .. } => {
                if !expr_covered(expr) {
                    return false;
                }
            }
        }
    }
    if let Some(w) = selection
        && !expr_covered(w)
    {
        return false;
    }
    for g in ctx.group_by {
        if !expr_covered(g) {
            return false;
        }
    }
    if let Some(h) = ctx.having
        && !expr_covered(h)
    {
        return false;
    }
    for ob in ctx.order_by {
        if !expr_covered(&ob.expr) {
            return false;
        }
    }
    true
}

/// With a generated column reference C marks every table column as used.
/// Return whether the fallback covering walker must require a direct index
/// slot for each column, or None when C cannot claim an index-only scan.
fn generated_index_coverage(
    idx: &IndexSchema,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
    selection: Option<&Expr>,
    ctx: &QueryPlanContext<'_>,
    projection: &[ResultColumn],
) -> Option<bool> {
    use crate::dml_c::{Walk, walk_expr};

    if !tbl.columns.iter().any(|col| col.generated.is_some()) {
        return Some(false);
    }
    let references_generated = |expr: &Expr| {
        let mut found = false;
        walk_expr(expr, &mut |node| {
            if let Expr::Column(reference) = node
                && cref_matches_single_table(reference, tbl, schema_name, alias)
                && tbl
                    .find_column(&reference.column)
                    .is_some_and(|(_, col)| col.generated.is_some())
            {
                found = true;
            }
            Walk::Shallow
        });
        found
    };
    let projected = projection.iter().any(|result| match result {
        ResultColumn::Star => true,
        ResultColumn::TableStar { table, .. } => {
            table.eq_ignore_ascii_case(alias.unwrap_or(&tbl.name))
                || table.eq_ignore_ascii_case(&tbl.name)
        }
        ResultColumn::Expr { expr, .. } => references_generated(expr),
    });
    if !projected
        && !selection
            .into_iter()
            .chain(ctx.group_by)
            .chain(ctx.having)
            .chain(ctx.order_by.iter().map(|term| &term.expr))
            .any(references_generated)
    {
        return Some(false);
    }

    // build.c marks an explicit index that contains the whole table covering
    // before considering the generated-column mask.
    if !idx.is_autoindex
        && tbl.columns.iter().enumerate().all(|(ci, _)| {
            tbl.rowid_alias_col == Some(ci) || index_slot_for_table_col(idx, tbl, ci).is_some()
        })
    {
        return Some(false);
    }

    const TOPBIT: u64 = 1 << 63;
    let used = u64::MAX >> (64 - tbl.columns.len().min(64));
    let mut covered = 0;
    let mut indexes_virtual = false;
    let mut indexes_high_column = false;
    for col in idx.columns.iter().chain(&idx.trailing_pk_cols) {
        if let Some(ci) = col.col_idx {
            let is_virtual = tbl.columns[ci]
                .generated
                .as_ref()
                .is_some_and(|(_, stored)| !stored);
            indexes_virtual |= is_virtual;
            indexes_high_column |= ci >= 63;
            if !is_virtual && ci < 63 {
                covered |= 1 << ci;
            }
        }
    }
    let missing = used & !covered;
    if missing == 0 {
        return Some(false);
    }

    // The walker checks complete indexed expressions before their children.
    // For TOPBIT without expression terms, C requires an indexed high column
    // before trying a walk.
    let has_expression = idx.columns.iter().any(|col| col.expr.is_some());
    let can_walk = (missing == TOPBIT
        && (indexes_high_column || has_expression || indexes_virtual))
        || (has_expression && !indexes_virtual);
    can_walk.then_some(true)
}

fn index_query_column_covered(
    idx: &IndexSchema,
    tbl: &TableSchema,
    ci: usize,
    require_direct: bool,
) -> bool {
    if require_direct {
        (!tbl.without_rowid && tbl.rowid_alias_col == Some(ci))
            || index_slot_for_table_col(idx, tbl, ci).is_some()
    } else {
        index_provides_table_col(idx, tbl, ci)
    }
}

pub fn index_provides_table_col(idx: &IndexSchema, tbl: &TableSchema, col_idx: usize) -> bool {
    if !tbl.without_rowid && tbl.rowid_alias_col == Some(col_idx) {
        return true;
    }
    if idx.columns.iter().any(|ic| ic.col_idx == Some(col_idx)) {
        return true;
    }
    if idx
        .trailing_pk_cols
        .iter()
        .any(|ic| ic.col_idx == Some(col_idx))
    {
        return true;
    }
    if let Some((ref gen_expr, _)) = tbl.columns[col_idx].generated {
        // A generated column is covered if either its expression is directly indexed or all columns
        // referenced by its generator expression are covered by the index!
        return expr_covered_by_index(gen_expr, idx, tbl, "main", None);
    }
    false
}

pub fn index_slot_for_table_col(
    idx: &IndexSchema,
    tbl: &TableSchema,
    col_idx: usize,
) -> Option<usize> {
    if let Some(pos) = idx
        .columns
        .iter()
        .position(|ic| ic.col_idx == Some(col_idx))
    {
        return Some(pos);
    }
    if tbl.without_rowid
        && let Some(pos) = idx
            .trailing_pk_cols
            .iter()
            .position(|ic| ic.col_idx == Some(col_idx))
    {
        return Some(idx.columns.len() + pos);
    }
    None
}

pub fn index_slot_for_expr(
    idx: &IndexSchema,
    expr: &Expr,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> Option<usize> {
    idx.columns.iter().position(|ic| {
        ic.expr
            .as_ref()
            .is_some_and(|ie| expr_ast_equiv_for_table(expr, ie, tbl, schema_name, alias))
    })
}

fn expr_covered_by_index(
    expr: &Expr,
    idx: &IndexSchema,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> bool {
    expr_covered_by_index_with_mode(expr, idx, tbl, schema_name, alias, false)
}

fn expr_covered_by_index_with_mode(
    expr: &Expr,
    idx: &IndexSchema,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
    require_direct: bool,
) -> bool {
    expr_covered_by_index_subt(expr, idx, tbl, schema_name, alias, require_direct, false)
}

/// The SQLITE_RESULT_SUBTYPE / SQLITE_SUBTYPE flags of a built-in function (`None` for one the
/// table does not have).
fn builtin_function_flags(name: &str, n_arg: usize) -> Option<u32> {
    sqliters_codegen::builtin_funcs::BUILTIN_FUNCS
        .iter()
        .filter(|f| f.0.eq_ignore_ascii_case(name))
        .find(|f| f.1 < 0 || f.1 as usize == n_arg)
        .map(|f| f.2)
}

/// sqlite3ExprCanReturnSubtype(): a function with SQLITE_RESULT_SUBTYPE somewhere under
/// functions, CASE, unary +, COLLATE and CAST.
fn expr_can_return_subtype(expr: &Expr) -> bool {
    match expr {
        Expr::FunctionCall { name, args, .. } => {
            builtin_function_flags(name, args.all_exprs().count())
                .is_some_and(|f| f & sqliters_codegen::consts::SQLITE_RESULT_SUBTYPE as u32 != 0)
                || args.all_exprs().any(expr_can_return_subtype)
        }
        Expr::Case { operand, branches, else_expr } => {
            operand.as_deref().is_some_and(expr_can_return_subtype)
                || branches.iter().any(|(w, t)| expr_can_return_subtype(w) || expr_can_return_subtype(t))
                || else_expr.as_deref().is_some_and(expr_can_return_subtype)
        }
        Expr::Unary { op: UnaryOp::Plus, expr } | Expr::Collate { expr, .. } | Expr::Cast { expr, .. } => {
            expr_can_return_subtype(expr)
        }
        _ => false,
    }
}

/// [`expr_covered_by_index_with_mode`] with `subt_arg`: the expression is an argument of a
/// function that may read subtypes (EP_SubtArg), so an index value of it is not used when it
/// can return a subtype (sqlite3IndexedExprLookup): its operands must be covered instead.
fn expr_covered_by_index_subt(
    expr: &Expr,
    idx: &IndexSchema,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
    require_direct: bool,
    subt_arg: bool,
) -> bool {
    if index_slot_for_expr(idx, expr, tbl, schema_name, alias).is_some()
        && !(subt_arg && expr_can_return_subtype(expr))
    {
        return true;
    }
    let covered = |subexpr| {
        expr_covered_by_index_subt(subexpr, idx, tbl, schema_name, alias, require_direct, false)
    };
    // (resolveSetExprSubtypeArg: the arguments of a SQLITE_SUBTYPE function, or of a function
    // that is itself such an argument, through unary + too)
    let covered_arg = |subexpr, parent_subt: bool| {
        expr_covered_by_index_subt(subexpr, idx, tbl, schema_name, alias, require_direct, parent_subt)
    };
    match expr {
        Expr::Null
        | Expr::Bool(_)
        | Expr::Integer(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::OversizedHex(_)
        | Expr::CurrentTimeKw(_)
        | Expr::Bind(_)
        | Expr::Raise { .. } => true,
        Expr::Column(cref) => {
            if !cref_matches_single_table(cref, tbl, schema_name, alias) {
                return true;
            }
            if let Some((ci, _)) = tbl.find_column(&cref.column) {
                index_query_column_covered(idx, tbl, ci, require_direct)
            } else if tbl.is_implicit_rowid_name(&cref.column) {
                !tbl.without_rowid
            } else {
                false
            }
        }
        Expr::Unary { op: UnaryOp::Plus, expr: inner } => covered_arg(inner, subt_arg),
        Expr::Unary { expr: inner, .. }
        | Expr::Collate { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::Cast { expr: inner, .. } => {
            covered(inner)
        }
        Expr::Binary { left, right, .. } => {
            covered(left)
                && covered(right)
        }
        Expr::Between {
            expr: e, low, high, ..
        } => {
            covered(e)
                && covered(low)
                && covered(high)
        }
        Expr::InList { expr: e, list, .. } => {
            covered(e)
                && list
                    .iter()
                    .all(|item| covered(item))
        }
        Expr::Like {
            expr: e,
            pattern,
            escape,
            ..
        } => {
            covered(e)
                && covered(pattern)
                && escape
                    .as_deref()
                    .is_none_or(|esc| covered(esc))
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand
                .as_deref()
                .is_none_or(|op| covered(op))
                && branches.iter().all(|(w, t)| {
                    covered(w)
                        && covered(t)
                })
                && else_expr
                    .as_deref()
                    .is_none_or(|el| covered(el))
        }
        Expr::RowValue(elems) => elems
            .iter()
            .all(|e| covered(e)),
        Expr::FunctionCall {
            name, args, filter, over, ..
        } => {
            let subt_args = subt_arg
                || builtin_function_flags(name, args.all_exprs().count())
                    .is_some_and(|f| f & sqliters_codegen::consts::SQLITE_SUBTYPE as u32 != 0);
            let over_ok = match over {
                None => true,
                Some(WindowRef::Name(_)) => false,
                Some(WindowRef::Spec(ws)) => {
                    ws.base_window.is_none()
                        && ws
                            .partition_by
                            .iter()
                            .all(|e| covered(e))
                        && ws
                            .order_by
                            .iter()
                            .all(|ob| covered(&ob.expr))
                }
            };
            if !over_ok {
                return false;
            }
            let args_ok = args.all_exprs().all(|e| covered_arg(e, subt_args));
            let filter_ok = filter
                .as_deref()
                .is_none_or(|f| covered(f));
            args_ok && filter_ok
        }
        Expr::InTable { expr: e, .. } => covered(e),
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => false,
    }
}

/// `X IS [NOT] TRUE` / `FALSE` (resolveExprStep: TK_IS with a TK_TRUEFALSE right operand is
/// TK_TRUTH): the keyword on the right, `None` for any other IS.
pub(crate) fn truth_test_rhs(right: &Expr) -> Option<bool> {
    let mut e = right;
    while let Expr::Collate { expr, .. } = e {
        e = expr;
    }
    match e {
        Expr::Bool(b) => Some(*b),
        _ => None,
    }
}

/// The TK_TRUTH test `left IS [NOT] <keyword>` as an IS comparison with 1 of the left operand
/// made boolean by NOT (NULL stays NULL, so IS gives 0 and IS NOT gives 1 for it).
pub(crate) fn lowered_truth_test(left: &Expr, is_not: bool, keyword: bool) -> Expr {
    let not = |e: Expr| Expr::Unary { op: UnaryOp::Not, expr: Box::new(e) };
    let inner = not(left.clone());
    Expr::Binary {
        left: Box::new(if keyword { not(inner) } else { inner }),
        op: if is_not { BinaryOp::IsNot } else { BinaryOp::Is },
        right: Box::new(Expr::Integer(1)),
    }
}

pub fn index_satisfies_order_by(
    idx: &IndexSchema,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
    selection: Option<&Expr>,
    order_by: &[OrderByTerm],
) -> bool {
    index_order_by_direction(idx, tbl, schema_name, alias, selection, order_by, false).is_some()
}

/// Returns whether all terms can use the index and whether the cursor runs
/// backwards. Explicit WITHOUT ROWID secondary indexes can also use the
/// physical PRIMARY KEY trailer. The existing planner uses only declared keys.
pub(crate) fn index_order_by_direction(
    idx: &IndexSchema,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
    selection: Option<&Expr>,
    order_by: &[OrderByTerm],
    include_trailing_pk: bool,
) -> Option<bool> {
    if order_by.is_empty() {
        return Some(false);
    }
    let mut conjuncts = Vec::new();
    if let Some(w) = selection {
        collect_and_conjuncts(w, &mut conjuncts);
    }

    // Filter out ORDER BY terms that are already constrained to a constant by `WHERE col = const`
    let remaining_ob: Vec<&OrderByTerm> = order_by
        .iter()
        .filter(|ob| {
            !conjuncts.iter().any(|conj| {
                if let Some((cname, _)) = extract_table_col_eq(conj, tbl, schema_name, alias)
                    && let Some(ob_cname) =
                        match_single_table_col(&ob.expr, tbl, schema_name, alias)
                {
                    cname.eq_ignore_ascii_case(&ob_cname)
                } else {
                    false
                }
            })
        })
        .collect();
    if remaining_ob.is_empty() {
        return Some(false);
    }

    // Skip leading index columns that are constrained by equality (`col = const`) in `WHERE`
    let mut first_non_eq = 0usize;
    while first_non_eq < idx.columns.len() {
        let ic = &idx.columns[first_non_eq];
        let has_eq = conjuncts
            .iter()
            .any(|conj| match_index_col_eq(conj, ic, tbl, schema_name, alias).is_some());
        if has_eq {
            first_non_eq += 1;
        } else {
            break;
        }
    }

    let remaining_keys = &idx.columns[first_non_eq..];
    let key_trailer = if include_trailing_pk && idx.table_without_rowid && !idx.is_autoindex {
        idx.trailing_pk_cols.as_slice()
    } else {
        &[]
    };
    if remaining_ob.len() > remaining_keys.len() + key_trailer.len() {
        return None;
    }

    // Check forward or reverse scan direction
    for &reverse in &[false, true] {
        let mut ok = true;
        for (ob, ic) in remaining_ob.iter().zip(remaining_keys.iter().chain(key_trailer)) {
            let ob_desc = ob.desc;
            let ob_nulls_last = ob.nulls_last.unwrap_or(ob_desc);
            let idx_desc = if reverse {
                !ic.sort_order.desc
            } else {
                ic.sort_order.desc
            };
            let idx_nulls_last = if reverse {
                !ic.sort_order.nulls_last
            } else {
                ic.sort_order.nulls_last
            };
            if ob_desc != idx_desc || ob_nulls_last != idx_nulls_last {
                ok = false;
                break;
            }
            if match_index_col_target(&ob.expr, ic, tbl, schema_name, alias).is_none() {
                ok = false;
                break;
            }
        }
        if ok {
            return Some(reverse);
        }
    }
    None
}

fn cref_matches_single_table(
    cref: &ColumnRef,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> bool {
    if let Some(s) = &cref.schema
        && !s.eq_ignore_ascii_case(schema_name)
    {
        return false;
    }
    let effective_table = alias.unwrap_or(&tbl.name);
    if let Some(qual) = &cref.table
        && !qual.eq_ignore_ascii_case(effective_table)
    {
        return false;
    }
    true
}

fn match_single_table_col(
    expr: &Expr,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> Option<String> {
    let Expr::Column(cref) = expr else {
        return None;
    };
    if !cref_matches_single_table(cref, tbl, schema_name, alias) {
        return None;
    }
    if tbl.find_column(&cref.column).is_some() || tbl.is_implicit_rowid_name(&cref.column) {
        Some(cref.column.clone())
    } else {
        None
    }
}

pub fn expr_is_table_independent(expr: &Expr) -> bool {
    match expr {
        Expr::Null
        | Expr::Bool(_)
        | Expr::Integer(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::CurrentTimeKw(_)
        | Expr::Bind(_) => true,
        Expr::Column(_)
        | Expr::OversizedHex(_)
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::InTable { .. }
        | Expr::Raise { .. } => false,
        Expr::Unary { expr, .. }
        | Expr::Collate { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. } => expr_is_table_independent(expr),
        Expr::Binary { left, right, .. } => {
            expr_is_table_independent(left) && expr_is_table_independent(right)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_is_table_independent(expr)
                && expr_is_table_independent(low)
                && expr_is_table_independent(high)
        }
        Expr::InList { expr, list, .. } => {
            expr_is_table_independent(expr) && list.iter().all(expr_is_table_independent)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            expr_is_table_independent(expr)
                && expr_is_table_independent(pattern)
                && escape.as_deref().is_none_or(expr_is_table_independent)
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_none_or(expr_is_table_independent)
                && branches
                    .iter()
                    .all(|(w, t)| expr_is_table_independent(w) && expr_is_table_independent(t))
                && else_expr.as_deref().is_none_or(expr_is_table_independent)
        }
        Expr::RowValue(elems) => elems.iter().all(expr_is_table_independent),
        Expr::FunctionCall {
            name,
            args,
            filter,
            over,
            ..
        } => {
            if over.is_some() || expr_contains_aggregate(expr) || filter.is_some() {
                return false;
            }
            let _ = name;
            args.all_exprs().all(expr_is_table_independent)
        }
    }
}

pub fn expr_contains_aggregate(expr: &Expr) -> bool {
    expr_contains_aggregate_with_functions(expr, &FunctionRegistry::default())
}

pub(crate) fn is_aggregate_function_call(
    name: &str,
    args: &FunctionArgs,
    functions: &FunctionRegistry,
) -> bool {
    match args {
        FunctionArgs::Star => {
            functions.find_aggregate(name, 0).is_some()
                || functions.has_aggregate_name(name)
                || AggregateKind::from_name(name, true).is_some()
        }
        FunctionArgs::Exprs(es) | FunctionArgs::Ordered { exprs: es, .. } => {
            if functions.find_scalar(name, es.len()).is_some() {
                false
            } else if functions.find_aggregate(name, es.len()).is_some()
                || functions.has_aggregate_name(name)
            {
                true
            } else {
                let upper = name.to_ascii_uppercase();
                if (upper == "MIN" || upper == "MAX") && es.len() != 1 {
                    false
                } else if upper == "COUNT" && es.is_empty() {
                    true
                } else {
                    AggregateKind::from_name(name, false).is_some()
                }
            }
        }
    }
}

pub fn expr_contains_aggregate_with_functions(expr: &Expr, functions: &FunctionRegistry) -> bool {
    match expr {
        Expr::FunctionCall {
            name,
            args,
            filter,
            over,
            ..
        } => {
            if let Some(wref) = over {
                let in_args = args.all_exprs().any(|e| expr_contains_aggregate_with_functions(e, functions));
                let in_over = match wref {
                    WindowRef::Name(_) => false,
                    WindowRef::Spec(ws) => {
                        ws.partition_by
                            .iter()
                            .any(|e| expr_contains_aggregate_with_functions(e, functions))
                            || ws.order_by.iter().any(|ob| {
                                expr_contains_aggregate_with_functions(&ob.expr, functions)
                            })
                    }
                };
                return in_args
                    || filter
                        .as_deref()
                        .is_some_and(|e| expr_contains_aggregate_with_functions(e, functions))
                    || in_over;
            }
            if is_aggregate_function_call(name, args, functions) {
                return true;
            }
            filter
                .as_deref()
                .is_some_and(|e| expr_contains_aggregate_with_functions(e, functions))
                || args.all_exprs().any(|e| expr_contains_aggregate_with_functions(e, functions))
        }
        Expr::Unary { expr, .. }
        | Expr::Collate { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. } => expr_contains_aggregate_with_functions(expr, functions),
        Expr::Binary { left, right, .. } => {
            expr_contains_aggregate_with_functions(left, functions)
                || expr_contains_aggregate_with_functions(right, functions)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_contains_aggregate_with_functions(expr, functions)
                || expr_contains_aggregate_with_functions(low, functions)
                || expr_contains_aggregate_with_functions(high, functions)
        }
        Expr::InList { expr, list, .. } => {
            expr_contains_aggregate_with_functions(expr, functions)
                || list
                    .iter()
                    .any(|e| expr_contains_aggregate_with_functions(e, functions))
        }
        Expr::InTable { expr, .. } | Expr::InSubquery { expr, .. } => {
            expr_contains_aggregate_with_functions(expr, functions)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            expr_contains_aggregate_with_functions(expr, functions)
                || expr_contains_aggregate_with_functions(pattern, functions)
                || escape
                    .as_deref()
                    .is_some_and(|e| expr_contains_aggregate_with_functions(e, functions))
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand
                .as_deref()
                .is_some_and(|e| expr_contains_aggregate_with_functions(e, functions))
                || branches.iter().any(|(w, t)| {
                    expr_contains_aggregate_with_functions(w, functions)
                        || expr_contains_aggregate_with_functions(t, functions)
                })
                || else_expr
                    .as_deref()
                    .is_some_and(|e| expr_contains_aggregate_with_functions(e, functions))
        }
        Expr::RowValue(elems) => elems
            .iter()
            .any(|e| expr_contains_aggregate_with_functions(e, functions)),
        _ => false,
    }
}

pub fn expr_contains_subquery(expr: &Expr) -> bool {
    match expr {
        Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::InTable { .. }
        | Expr::Raise { .. } => true,
        Expr::RowValue(_) => true, // Force relational engine evaluation for row-value tuples
        Expr::Unary { expr, .. }
        | Expr::Collate { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. } => expr_contains_subquery(expr),
        Expr::Binary { left, right, .. } => {
            expr_contains_subquery(left) || expr_contains_subquery(right)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_contains_subquery(expr)
                || expr_contains_subquery(low)
                || expr_contains_subquery(high)
        }
        Expr::InList { expr, list, .. } => {
            expr_contains_subquery(expr) || list.iter().any(expr_contains_subquery)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            expr_contains_subquery(expr)
                || expr_contains_subquery(pattern)
                || escape.as_deref().is_some_and(expr_contains_subquery)
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            let vector = matches!(operand.as_deref(), Some(Expr::RowValue(_)))
                && branches.iter().all(|(when, _)| matches!(when, Expr::RowValue(_)));
            let contains_nested = |expr: &Expr| {
                if vector && let Expr::RowValue(members) = expr {
                    members.iter().any(expr_contains_subquery)
                } else {
                    expr_contains_subquery(expr)
                }
            };
            operand.as_deref().is_some_and(contains_nested)
                || branches.iter().any(|(when, then)| {
                    contains_nested(when) || expr_contains_subquery(then)
                })
                || else_expr.as_deref().is_some_and(expr_contains_subquery)
        }
        Expr::FunctionCall {
            name,
            args,
            filter,
            over,
            ..
        } => {
            name.eq_ignore_ascii_case("rtreecheck")
                || name.eq_ignore_ascii_case("sqlite_rename_column")
                || name.eq_ignore_ascii_case("sqlite_rename_quotefix")
                || over.is_some()
                || filter.as_deref().is_some_and(expr_contains_subquery)
                || args.all_exprs().any(expr_contains_subquery)
        }
        _ => false,
    }
}

pub fn expr_column_label(expr: &Expr) -> String {
    match expr {
        Expr::Column(cref) => cref.column.clone(),
        Expr::Null => "NULL".to_owned(),
        Expr::Bool(b) => if *b { "true" } else { "false" }.to_owned(),
        Expr::Integer(i) => i.to_string(),
        Expr::Float(f) => f.to_string(),
        Expr::String(s) => format!("'{s}'"),
        Expr::Blob(_) => "x''".to_owned(),
        Expr::CurrentTimeKw(CurrentTimeKind::Date) => "CURRENT_DATE".to_owned(),
        Expr::CurrentTimeKw(CurrentTimeKind::Time) => "CURRENT_TIME".to_owned(),
        Expr::CurrentTimeKw(CurrentTimeKind::Timestamp) => "CURRENT_TIMESTAMP".to_owned(),
        Expr::Bind(BindParam::Anonymous(_)) => "?".to_owned(),
        Expr::Bind(BindParam::Numbered(n)) => format!("?{n}"),
        Expr::Bind(BindParam::Named(s, _)) => s.clone(),
        Expr::FunctionCall { name, args, .. } => match args {
            FunctionArgs::Star => format!("{name}(*)"),
            FunctionArgs::Exprs(es) => {
                let inner: Vec<String> = es.iter().map(expr_column_label).collect();
                format!("{name}({})", inner.join(","))
            }
            FunctionArgs::Ordered { exprs, order_by } => {
                let inner: Vec<_> = exprs.iter().map(expr_column_label).collect();
                let ordering: Vec<_> = order_by.iter().map(|term| {
                    let mut label = expr_column_label(&term.expr);
                    if term.desc { label.push_str(" DESC"); }
                    match term.nulls_last {
                        Some(true) => label.push_str(" NULLS LAST"),
                        Some(false) => label.push_str(" NULLS FIRST"),
                        None => {}
                    }
                    label
                }).collect();
                format!("{name}({} ORDER BY {})", inner.join(","), ordering.join(","))
            }
        },
        Expr::Cast { expr, type_name } => {
            format!("CAST({} AS {type_name})", expr_column_label(expr))
        }
        Expr::Unary { op, expr } => {
            let sym = match op {
                UnaryOp::Plus => "+",
                UnaryOp::Negate => "-",
                UnaryOp::BitNot => "~",
                UnaryOp::Not => "NOT ",
            };
            format!("{sym}{}", expr_column_label(expr))
        }
        Expr::Binary { left, op, right } => {
            let sym = match op {
                BinaryOp::Concat => "||",
                BinaryOp::JsonExtract => "->",
                BinaryOp::JsonExtractText => "->>",
                BinaryOp::Multiply => "*",
                BinaryOp::Divide => "/",
                BinaryOp::Remainder => "%",
                BinaryOp::Add => "+",
                BinaryOp::Subtract => "-",
                BinaryOp::ShiftLeft => "<<",
                BinaryOp::ShiftRight => ">>",
                BinaryOp::BitAnd => "&",
                BinaryOp::BitOr => "|",
                BinaryOp::Lt => "<",
                BinaryOp::Le => "<=",
                BinaryOp::Gt => ">",
                BinaryOp::Ge => ">=",
                BinaryOp::Eq => "=",
                BinaryOp::Ne => "!=",
                BinaryOp::Is => "IS",
                BinaryOp::IsNot => "IS NOT",
                BinaryOp::And => "AND",
                BinaryOp::Or => "OR",
            };
            format!(
                "{} {sym} {}",
                expr_column_label(left),
                expr_column_label(right)
            )
        }
        _ => "?column?".to_owned(),
    }
}

// ============================================================================
// Single-Table & Tableless SELECT -> VDBE Compiler
// ============================================================================

struct TableBinding<'a> {
    tbl: &'a TableSchema,
    schema_name: &'a str,
    alias: Option<&'a str>,
    cursor: i32,
    covering_index: Option<(&'a IndexSchema, i32)>,
}

fn resolve_main_table_for_compiler(
    name: &QualifiedName,
    schema: &Schema,
) -> Result<Option<TableSchema>> {
    if let Some(s) = &name.schema {
        if s.eq_ignore_ascii_case("temp") {
            if Schema::is_schema_table_name(&name.name) {
                return Ok(None);
            }
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("no such table: {}", name.display_name()),
            ));
        }
        if !s.eq_ignore_ascii_case("main") {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("no such table: {}", name.display_name()),
            ));
        }
        if Schema::is_temp_schema_table_name(&name.name) {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("no such table: {}", name.display_name()),
            ));
        }
    } else if Schema::is_temp_schema_table_name(&name.name) {
        return Ok(None);
    }

    if schema.find_view(&name.name).is_some() && schema.find_user_table(&name.name).is_none() {
        return Ok(None);
    }
    if schema.find_virtual_table(&name.name).is_some()
        || name.name.eq_ignore_ascii_case("generate_series")
        || name.name.eq_ignore_ascii_case("dbstat")
        || crate::vtab::PragmaVTabModule::try_for_module_name(&name.name).is_some()
    {
        return Ok(None);
    }
    let Some(tbl) = schema.find_table(&name.name) else {
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("no such table: {}", name.display_name()),
        ));
    };
    Ok(Some(tbl))
}

fn resolve_db_set_table_for_compiler<'a>(
    name: &QualifiedName,
    db_set: &'a DatabaseSet,
) -> Result<Option<(DatabaseId, &'a str, &'a Schema, TableSchema)>> {
    let Some((db_id, rel)) = db_set.find_relation_in_set(name)? else {
        if db_set.find_virtual_table_in_set(name).is_some()
            || db_set
                .vtab_registry()
                .get_module(&name.name)
                .is_some_and(|m| m.is_eponymous())
            || crate::vtab::PragmaVTabModule::try_for_module_name(&name.name).is_some()
        {
            return Ok(None);
        }
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("no such table: {}", name.display_name()),
        ));
    };
    let tbl = match rel {
        ResolvedRelation::Table(t) => *t,
        ResolvedRelation::View(_) => return Ok(None),
    };
    if tbl.root_pgno == 0 {
        return Ok(None);
    }
    let Some(slot) = db_set.slot(db_id) else {
        return Ok(None);
    };
    if slot.btree.is_none() {
        return Ok(None);
    }
    Ok(Some((db_id, slot.name.as_str(), &slot.schema, tbl)))
}

/// Attempts to compile `stmt` into a pure [`VdbeProgram`] for direct step-by-step execution
/// on [`sqliters_vdbe::VdbeVm`]. Returns `Ok(None)` if the query uses multi-table joins, CTEs,
/// compound set operations, aggregates/`GROUP BY`, `DISTINCT`, or subqueries (handled by `engine`).
pub fn try_compile_select(stmt: &SelectStmt, schema: &Schema) -> Result<Option<VdbeProgram>> {
    try_compile_select_with_functions(stmt, schema, &FunctionRegistry::default())
}

/// Attempts to compile `stmt` into a [`VdbeProgram`] using connection-registered `functions`.
pub fn try_compile_select_with_functions(
    stmt: &SelectStmt,
    schema: &Schema,
    functions: &FunctionRegistry,
) -> Result<Option<VdbeProgram>> {
    try_compile_select_core(stmt, functions, None, false, |name| {
        let Some(tbl) = resolve_main_table_for_compiler(name, schema)? else {
            return Ok(None);
        };
        Ok(Some((DatabaseId::MAIN, "main", schema, tbl)))
    })
}

/// Multi-database variant of [`try_compile_select_with_functions`] resolving unqualified tables via
/// `temp -> main -> attached` and stamping resolved [`DatabaseId`] slots on all B-tree/transaction
/// instructions.
pub fn try_compile_select_in_db_set(
    stmt: &SelectStmt,
    db_set: &DatabaseSet,
    functions: &FunctionRegistry,
) -> Result<Option<VdbeProgram>> {
    try_compile_select_in_db_set_with_collations(stmt, db_set, functions, None)
}

pub(crate) fn try_compile_select_in_db_set_with_collations(
    stmt: &SelectStmt,
    db_set: &DatabaseSet,
    functions: &FunctionRegistry,
    collations: Option<&CollationRegistry>,
) -> Result<Option<VdbeProgram>> {
    let reverse_unordered_selects =
        db_set.c_flags_toggled() & sqliters_codegen::consts::SQLITE_ReverseOrder != 0;
    let res = try_compile_select_core(stmt, functions, collations, reverse_unordered_selects, |name| {
        resolve_db_set_table_for_compiler(name, db_set)
    })?;
    if let Some(ref prog) = res
        && prog.column_names.len() > db_set.column_limit()
    {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "too many columns in result set",
        ));
    }
    Ok(res)
}

/// Compiles simple `INSERT INTO <table> VALUES (...)` statements into a [`VdbeProgram`].
/// Returns `Ok(None)` whenever `ins` specifies `UPSERT` (`ON CONFLICT ...`), non-`ABORT` conflict
/// resolution, `RETURNING`, CTEs, `SELECT`/`DEFAULT VALUES` sources, active triggers, foreign keys,
/// `CHECK` constraints, `STRICT` tables, `WITHOUT ROWID`, `AUTOINCREMENT`, generated columns, or
/// expressions requiring full interpreter execution in `engine.rs`.
pub fn try_compile_insert(ins: &InsertStmt, schema: &Schema) -> Result<Option<VdbeProgram>> {
    if !ins.upsert_clauses.is_empty() {
        return Ok(None);
    }
    let Some(tbl) = resolve_main_table_for_compiler(&ins.table, schema)? else {
        return Ok(None);
    };
    if schema.triggers.iter().any(|tr| {
        tr.is_active()
            && tr.tbl_name.eq_ignore_ascii_case(&tbl.name)
            && tr.matches_event_and_columns(TriggerEventKind::Insert, None)
    }) {
        return Ok(None);
    }
    try_compile_insert_core(
        ins,
        DatabaseId::MAIN,
        schema,
        &tbl,
        &FunctionRegistry::default(),
    )
}

/// Multi-database variant of [`try_compile_insert`]; delegates to `engine.rs` (`Ok(None)`) whenever
/// `UPSERT` is present, active triggers exist on the target relation (in `target_db_id` or `TEMP`),
/// or foreign keys / interpreter features apply.
pub fn try_compile_insert_in_db_set(
    ins: &InsertStmt,
    db_set: &DatabaseSet,
    functions: &FunctionRegistry,
) -> Result<Option<VdbeProgram>> {
    if !ins.upsert_clauses.is_empty() {
        return Ok(None);
    }
    let Some((target_db_id, _slot_name, slot_schema, tbl)) =
        resolve_db_set_table_for_compiler(&ins.table, db_set)?
    else {
        return Ok(None);
    };
    if db_set.has_active_triggers_for_event(target_db_id, &tbl.name, TriggerEventKind::Insert, None)
    {
        return Ok(None);
    }
    let Some(mut prog) = try_compile_insert_core(ins, target_db_id, slot_schema, &tbl, functions)?
    else {
        return Ok(None);
    };
    // The statement journal is C's decision (`isMultiWrite && mayAbort`). The program checks
    // and writes one index after the other: with two or more UNIQUE indexes a row can fail
    // after an index entry was written, which only a statement savepoint undoes.
    // (A one-row VALUES insert without OR REPLACE into a table whose rowid is not declared ON
    // CONFLICT REPLACE never sets `isMultiWrite` — insert.c:1012 with `pSelect == 0` and no
    // trigger, and none of the REPLACE sites — so the full analysis is only run otherwise.)
    let one_row_plain = matches!(&ins.source, InsertSource::Values(rows) if rows.len() == 1)
        && ins.or_conflict != Some(ConflictAction::Replace)
        && tbl.rowid_pk_conflict != ConflictAction::Replace;
    let uses_journal = !one_row_plain
        && crate::dml_c::compiled_dml_flags(db_set, crate::dml_c::CompiledDml::Insert(ins))
            .uses_stmt_journal();
    debug_assert!(
        !one_row_plain
            || !crate::dml_c::compiled_dml_flags(db_set, crate::dml_c::CompiledDml::Insert(ins))
                .uses_stmt_journal()
    );
    // Without a statement journal the program must fail before its first write. It checks
    // and writes one index after the other in `pTab->pIndex` order (newest index first), so
    // that holds only when no UNIQUE index comes after another index: the one UNIQUE check
    // is then the program's first index operation.
    let tbl_indexes: Vec<IndexSchema> = slot_schema
        .indexes
        .iter()
        .filter(|i| i.table_name.eq_ignore_ascii_case(&tbl.name))
        .cloned()
        .collect();
    let unique_after_another = crate::engine::dml_ordered_indexes(&tbl, &tbl_indexes)
        .iter()
        .skip(1)
        .any(|i| i.unique);
    prog.set_needs_stmt_subsavepoint(uses_journal);
    prog.set_abort_safe_without_stmt_journal(!unique_after_another);
    Ok(Some(prog))
}

#[derive(Clone, Copy)]
enum InsertTargetSlot {
    Rowid,
    Col(usize),
}

fn is_vtab_shadow_table(tbl_name: &str, schema: &Schema) -> bool {
    const SHADOW_SUFFIXES: [&str; 8] = [
        "_data", "_idx", "_content", "_docsize", "_config", "_node", "_rowid", "_parent",
    ];
    if schema.virtual_tables.is_empty() {
        return false;
    }
    for vt in &schema.virtual_tables {
        if tbl_name.len() > vt.name.len()
            && tbl_name.is_char_boundary(vt.name.len())
            && tbl_name[..vt.name.len()].eq_ignore_ascii_case(&vt.name)
        {
            let tail = &tbl_name[vt.name.len()..];
            if SHADOW_SUFFIXES.iter().any(|s| tail.eq_ignore_ascii_case(s)) {
                return true;
            }
        }
    }
    false
}

fn expr_can_compile_in_insert(expr: &Expr, functions: &FunctionRegistry) -> bool {
    match expr {
        Expr::Null
        | Expr::Bool(_)
        | Expr::Integer(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::CurrentTimeKw(_)
        | Expr::Bind(_) => true,
        Expr::Unary { expr: inner, .. }
        | Expr::Collate { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::Cast { expr: inner, .. } => expr_can_compile_in_insert(inner, functions),
        Expr::Binary { left, right, .. } => {
            expr_can_compile_in_insert(left, functions)
                && expr_can_compile_in_insert(right, functions)
        }
        Expr::Between {
            expr: v, low, high, ..
        } => {
            expr_can_compile_in_insert(v, functions)
                && expr_can_compile_in_insert(low, functions)
                && expr_can_compile_in_insert(high, functions)
        }
        Expr::InList { expr: v, list, .. } => {
            expr_can_compile_in_insert(v, functions)
                && list
                    .iter()
                    .all(|e| expr_can_compile_in_insert(e, functions))
        }
        Expr::Like {
            expr: v,
            pattern,
            escape,
            ..
        } => {
            expr_can_compile_in_insert(v, functions)
                && expr_can_compile_in_insert(pattern, functions)
                && escape
                    .as_deref()
                    .is_none_or(|e| expr_can_compile_in_insert(e, functions))
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand
                .as_deref()
                .is_none_or(|e| expr_can_compile_in_insert(e, functions))
                && branches.iter().all(|(w, t)| {
                    expr_can_compile_in_insert(w, functions)
                        && expr_can_compile_in_insert(t, functions)
                })
                && else_expr
                    .as_deref()
                    .is_none_or(|e| expr_can_compile_in_insert(e, functions))
        }
        Expr::FunctionCall {
            name,
            distinct: false,
            args: FunctionArgs::Exprs(es),
            filter: None,
            over: None,
        } => {
            if name.eq_ignore_ascii_case("changes")
                || name.eq_ignore_ascii_case("total_changes")
                || name.eq_ignore_ascii_case("last_insert_rowid")
                || name.eq_ignore_ascii_case("rtreecheck")
                || name.eq_ignore_ascii_case("sqlite_rename_column")
                || name.eq_ignore_ascii_case("sqlite_rename_quotefix")
                || name.eq_ignore_ascii_case("bm25")
                || name.eq_ignore_ascii_case("highlight")
                || name.eq_ignore_ascii_case("snippet")
                || expr_contains_aggregate_with_functions(expr, functions)
            {
                return false;
            }
            es.iter().all(|e| expr_can_compile_in_insert(e, functions))
        }
        _ => false,
    }
}

fn try_compile_insert_core(
    ins: &InsertStmt,
    db_id: DatabaseId,
    slot_schema: &Schema,
    tbl: &TableSchema,
    functions: &FunctionRegistry,
) -> Result<Option<VdbeProgram>> {
    if !ins.ctes.is_empty()
        || !matches!(ins.or_conflict, None | Some(ConflictAction::Abort))
        || !ins.upsert_clauses.is_empty()
        || !ins.returning.is_empty()
    {
        return Ok(None);
    }
    let InsertSource::Values(ref rows) = ins.source else {
        return Ok(None);
    };
    if rows.is_empty() || rows.len() > 64 {
        return Ok(None);
    }
    if db_id.index() >= 2
        || Schema::is_schema_table_name(&tbl.name)
        || tbl
            .name
            .as_bytes()
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"sqlite_"))
        || slot_schema.find_virtual_table(&tbl.name).is_some()
        || is_vtab_shadow_table(&tbl.name, slot_schema)
        || tbl.without_rowid
        || tbl.root_pgno == 0
        || tbl.autoincrement
        || tbl.strict
        || !tbl.checks.is_empty()
        || !tbl.foreign_keys.is_empty()
        || tbl.rowid_pk_conflict != ConflictAction::Abort
        || tbl.columns.is_empty()
    {
        return Ok(None);
    }
    for c in &tbl.columns {
        if c.generated.is_some()
            || c.not_null.is_some_and(|act| act != ConflictAction::Abort)
            || c.default_expr
                .as_ref()
                .is_some_and(|de| !expr_can_compile_in_insert(de, functions))
        {
            return Ok(None);
        }
    }

    let mut indexes = slot_schema.indexes_for_table(&tbl.name);
    for idx in &indexes {
        if idx.root_pgno == 0
            || idx.where_clause.is_some()
            || (idx.unique && idx.conflict != ConflictAction::Abort)
            || idx.columns.iter().any(|ic| {
                ic.expr.is_some()
                    || ic.col_idx.is_none()
                    || ic.sort_order.custom_collation.is_some()
            })
        {
            return Ok(None);
        }
    }
    // `pTab->pIndex` order: the order in which C checks the UNIQUE constraints and writes or
    // deletes the index entries (newest index first, `ON CONFLICT REPLACE` ones last).
    indexes = crate::engine::dml_ordered_indexes(tbl, &indexes);
    let has_indexes = !indexes.is_empty();

    let n_cols = tbl.columns.len();
    let mut seen_col = vec![false; n_cols];
    let mut seen_rowid = false;
    let mut targets = Vec::new();
    if let Some(ref cnames) = ins.columns {
        targets.reserve(cnames.len());
        for cname in cnames {
            if let Some((ci, _)) = tbl.find_column(cname) {
                if seen_col[ci] {
                    return Ok(None);
                }
                seen_col[ci] = true;
                if tbl.rowid_alias_col == Some(ci) {
                    if seen_rowid {
                        return Ok(None);
                    }
                    seen_rowid = true;
                    targets.push(InsertTargetSlot::Rowid);
                } else {
                    targets.push(InsertTargetSlot::Col(ci));
                }
            } else if tbl.is_implicit_rowid_name(cname) {
                if seen_rowid {
                    return Ok(None);
                }
                seen_rowid = true;
                targets.push(InsertTargetSlot::Rowid);
            } else {
                return Ok(None);
            }
        }
    } else {
        targets.reserve(n_cols);
        for (ci, seen) in seen_col.iter_mut().enumerate() {
            *seen = true;
            if tbl.rowid_alias_col == Some(ci) {
                seen_rowid = true;
                targets.push(InsertTargetSlot::Rowid);
            } else {
                targets.push(InsertTargetSlot::Col(ci));
            }
        }
    }

    for row in rows {
        if row.len() != targets.len()
            || row
                .iter()
                .any(|e| !expr_can_compile_in_insert(e, functions))
        {
            return Ok(None);
        }
    }

    // Storage form of integral values in REAL-affinity columns for this statement.
    if tbl.strict && tbl.has_real_col() && !indexes.is_empty() {
        return Ok(None);
    }
    let real_as_int = crate::engine::real_cols_stored_as_int_on_insert(tbl, !indexes.is_empty());
    sqliters_types::dtrace!(
        "TR|real|stmt|kind=insert tbl={} o={}",
        tbl.name,
        if !tbl.has_real_col() {
            "no-real-column"
        } else if real_as_int {
            "int-form"
        } else {
            "float-form"
        }
    );

    let mut prog = VdbeProgram::new();
    prog.read_only = false;
    let init_addr = prog.emit(Instruction::new(Opcode::Init, 0, 1, 0));
    let body_start = prog.current_addr();
    prog.emit(Instruction::new(Opcode::Transaction, db_id.index() as i32, 1, 0).with_db(db_id));

    let tcur = prog.alloc_cursor();
    prog.emit(
        Instruction::new(Opcode::OpenWrite, tcur, tbl.root_pgno as i32, n_cols as i32)
            .with_db(db_id)
            .with_comment(tbl.name.clone()),
    );
    let mut icurs = Vec::with_capacity(indexes.len());
    for idx in &indexes {
        let ic = prog.alloc_cursor();
        let u_msg = if idx.unique {
            let cols_str = idx
                .columns
                .iter()
                .map(|c| format!("{}.{}", tbl.name, c.name))
                .collect::<Vec<_>>()
                .join(", ");
            Some(format!("UNIQUE constraint failed: {cols_str}"))
        } else {
            None
        };
        prog.emit(
            Instruction::new(Opcode::OpenWriteIndex, ic, idx.root_pgno as i32, 0)
                .with_db(db_id)
                .with_p4(P4::key_info(idx.key_sort_orders()))
                .with_comment(idx.name.clone()),
        );
        icurs.push((ic, idx, u_msg));
    }

    let rid_reg = prog.alloc_register();
    let col_base = prog.alloc_registers(n_cols);
    let rec_reg = prog.alloc_register();
    let max_idx_width = indexes
        .iter()
        .map(|i| i.columns.len() + 1)
        .max()
        .unwrap_or(0);
    let idx_key_base = if max_idx_width > 0 {
        prog.alloc_registers(max_idx_width)
    } else {
        0
    };
    let idx_rec_reg = if !indexes.is_empty() {
        prog.alloc_register()
    } else {
        0
    };

    let affs: Vec<TypeAffinity> = tbl
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            if tbl.rowid_alias_col == Some(i) {
                TypeAffinity::Blob
            } else {
                c.affinity
            }
        })
        .collect();
    let any_affinity = affs.iter().any(|&a| a != TypeAffinity::Blob);

    let (dup_ext_code, dup_msg) = match tbl.rowid_alias_col {
        Some(ipk) => (
            sqliters_types::extended::SQLITE_CONSTRAINT_PRIMARYKEY,
            format!(
                "UNIQUE constraint failed: {}.{}",
                tbl.name, tbl.columns[ipk].name
            ),
        ),
        None => (
            sqliters_types::extended::SQLITE_CONSTRAINT_ROWID,
            format!("UNIQUE constraint failed: {}.rowid", tbl.name),
        ),
    };

    let mut notnull_jumps: Vec<(usize, usize)> = Vec::new();

    for row in rows {
        // 1. Populate defaults / NULLs for omitted columns and NULL for physical IPK slot.
        for (ci, col) in tbl.columns.iter().enumerate() {
            if !seen_col[ci] {
                if tbl.rowid_alias_col == Some(ci) {
                    prog.emit(Instruction::new(Opcode::Null, 0, col_base + ci as i32, 0));
                } else if let Some(ref de) = col.default_expr {
                    if compile_expr(&mut prog, de, None, functions, col_base + ci as i32).is_err() {
                        return Ok(None);
                    }
                } else {
                    prog.emit(Instruction::new(Opcode::Null, 0, col_base + ci as i32, 0));
                }
            } else if tbl.rowid_alias_col == Some(ci) {
                prog.emit(Instruction::new(Opcode::Null, 0, col_base + ci as i32, 0));
            }
        }

        // 2. Evaluate supplied expressions in SQL target order.
        for (slot, expr) in targets.iter().zip(row.iter()) {
            let dst = match *slot {
                InsertTargetSlot::Rowid => rid_reg,
                InsertTargetSlot::Col(ci) => col_base + ci as i32,
            };
            if compile_expr(&mut prog, expr, None, functions, dst).is_err() {
                return Ok(None);
            }
        }

        // 3. Coerce explicit rowid (`OP_MustBeInt`) before `NOT NULL` checks.
        if seen_rowid {
            let j_skip_mbi = prog.emit(Instruction::new(Opcode::IsNull, rid_reg, 0, 0));
            prog.emit(Instruction::new(Opcode::MustBeInt, rid_reg, 0, 0));
            let after_mbi = prog.current_addr();
            prog.patch_p2(j_skip_mbi, after_mbi);
        }

        // 4. Apply column affinities.
        if any_affinity {
            prog.emit(
                Instruction::new(Opcode::Affinity, col_base, n_cols as i32, 0)
                    .with_p4(P4::Affinity(affs.clone())),
            );
        }

        // 5. Check `NOT NULL` constraints on non-IPK columns.
        for (ci, col) in tbl.columns.iter().enumerate() {
            if col.not_null.is_some() && tbl.rowid_alias_col != Some(ci) {
                let j_nn = prog.emit(Instruction::new(Opcode::IsNull, col_base + ci as i32, 0, 0));
                notnull_jumps.push((j_nn, ci));
            }
        }

        // 6. Finalize rowid (`SeekRowid` PK check if explicit with indexes, single-pass `Insert` unique check if no indexes, or `NewRowid` if NULL/omitted).
        let defer_dup_check_to_insert = seen_rowid && icurs.is_empty();
        if defer_dup_check_to_insert {
            let j_ready = prog.emit(Instruction::new(Opcode::NotNull, rid_reg, 0, 0));
            prog.emit(Instruction::new(Opcode::NewRowid, tcur, rid_reg, 0));
            let ready_addr = prog.current_addr();
            prog.patch_p2(j_ready, ready_addr);
        } else if seen_rowid {
            let j_alloc = prog.emit(Instruction::new(Opcode::IsNull, rid_reg, 0, 0));
            let j_seek_miss = prog.emit(Instruction::new(Opcode::SeekRowid, tcur, 0, rid_reg));
            prog.emit(
                Instruction::new(Opcode::Halt, dup_ext_code, 0, 0)
                    .with_p4(P4::Str(dup_msg.clone())),
            );
            let alloc_addr = prog.current_addr();
            prog.patch_p2(j_alloc, alloc_addr);
            prog.emit(Instruction::new(Opcode::NewRowid, tcur, rid_reg, 0));
            let ready_addr = prog.current_addr();
            prog.patch_p2(j_seek_miss, ready_addr);
        } else {
            prog.emit(Instruction::new(Opcode::NewRowid, tcur, rid_reg, 0));
        }

        // 7. Check & insert secondary indexes (`UNIQUE` indexes ordered before non-unique).
        for (ic, idx, u_msg) in &icurs {
            for (k, ic_col) in idx.columns.iter().enumerate() {
                let ci = ic_col.col_idx.expect("validated col_idx");
                let src_reg = if tbl.rowid_alias_col == Some(ci) {
                    rid_reg
                } else {
                    col_base + ci as i32
                };
                prog.emit(Instruction::new(
                    Opcode::Copy,
                    src_reg,
                    idx_key_base + k as i32,
                    0,
                ));
            }
            prog.emit(Instruction::new(
                Opcode::Copy,
                rid_reg,
                idx_key_base + idx.columns.len() as i32,
                0,
            ));
            prog.emit(Instruction::new(
                Opcode::MakeRecord,
                idx_key_base,
                (idx.columns.len() + 1) as i32,
                idx_rec_reg,
            ));
            let p5 = if !idx.unique {
                0
            } else if idx.origin == "pk" {
                2
            } else {
                1
            };
            let mut idx_ins = Instruction::new(Opcode::IdxInsert, *ic, idx_rec_reg, 0).with_p5(p5);
            if let Some(msg) = u_msg {
                idx_ins = idx_ins.with_p4(P4::Str(msg.clone()));
            }
            prog.emit(idx_ins);
        }

        // 8. Encode & insert physical table record.
        if real_as_int {
            // C: `OP_MakeRecord` carrying the table's affinity string (no `OP_Affinity` ran).
            prog.emit(
                Instruction::new(Opcode::MakeRecordAff, col_base, n_cols as i32, rec_reg).with_p4(
                    P4::Affinity(tbl.columns.iter().map(|c| c.affinity).collect()),
                ),
            );
        } else {
            prog.emit(Instruction::new(
                Opcode::MakeRecord,
                col_base,
                n_cols as i32,
                rec_reg,
            ));
        }
        if defer_dup_check_to_insert {
            let pk_flag = if dup_ext_code == sqliters_types::extended::SQLITE_CONSTRAINT_PRIMARYKEY
            {
                0x08
            } else {
                0x00
            };
            prog.emit(
                Instruction::new(Opcode::Insert, tcur, rec_reg, rid_reg)
                    .with_p5(0x03 | 0x04 | pk_flag)
                    .with_p4(P4::Str(dup_msg.clone())),
            );
        } else {
            prog.emit(Instruction::new(Opcode::Insert, tcur, rec_reg, rid_reg).with_p5(0x03));
        }
    }

    let can_elide_stmt_sp = rows.len() == 1 && icurs.iter().all(|(_, idx, _)| !idx.unique);
    let can_build_single_row_plan = rows.len() == 1
        && n_cols <= 16
        && icurs.iter().all(|(_, idx, _)| idx.columns.len() <= 16);
    let plan_indexes: Vec<SingleRowInsertIndex> = if can_build_single_row_plan {
        icurs
            .iter()
            .map(|(_, idx, u_msg)| SingleRowInsertIndex {
                root_pgno: idx.root_pgno,
                orders: idx.key_sort_orders(),
                unique: u_msg.as_ref().map(|m| {
                    (
                        if idx.origin == "pk" {
                            sqliters_types::extended::SQLITE_CONSTRAINT_PRIMARYKEY
                        } else {
                            sqliters_types::extended::SQLITE_CONSTRAINT_UNIQUE
                        },
                        m.clone(),
                    )
                }),
                col_slots: idx
                    .columns
                    .iter()
                    .map(|ic| {
                        let ci = ic.col_idx.expect("validated col_idx");
                        if tbl.rowid_alias_col == Some(ci) {
                            None
                        } else {
                            Some(ci)
                        }
                    })
                    .collect(),
            })
            .collect()
    } else {
        Vec::new()
    };
    for (ic, _, _) in icurs {
        prog.emit(Instruction::new(Opcode::Close, ic, 0, 0));
    }
    prog.emit(Instruction::new(Opcode::Close, tcur, 0, 0));
    prog.emit(Instruction::new(Opcode::Halt, 0, 0, 0));

    for (j_addr, ci) in notnull_jumps {
        let halt_addr = prog.current_addr();
        prog.patch_p2(j_addr, halt_addr);
        let msg = format!(
            "NOT NULL constraint failed: {}.{}",
            tbl.name, tbl.columns[ci].name
        );
        prog.emit(
            Instruction::new(
                Opcode::Halt,
                sqliters_types::extended::SQLITE_CONSTRAINT_NOTNULL,
                0,
                0,
            )
            .with_p4(P4::Str(msg)),
        );
    }

    prog.patch_p2(init_addr, body_start);
    if can_elide_stmt_sp {
        prog.set_needs_stmt_subsavepoint(false);
    }
    if can_build_single_row_plan {
        let allow_builtin_jsonb = !functions.has_user_functions();
        let mut has_builtin_jsonb = false;
        let row = &rows[0];
        let mut ok = true;
        let mut rowid_src: Option<InsertValSource> = None;
        let mut col_srcs: Vec<InsertValSource> = vec![InsertValSource::Null; n_cols];
        for (ci, col) in tbl.columns.iter().enumerate() {
            if !seen_col[ci] && tbl.rowid_alias_col != Some(ci) {
                if let Some(ref de) = col.default_expr {
                    if let Some(s) =
                        expr_to_insert_val_source(de, allow_builtin_jsonb, &mut has_builtin_jsonb)
                    {
                        col_srcs[ci] = s;
                    } else {
                        ok = false;
                        break;
                    }
                }
            }
        }
        if ok {
            for (slot, expr) in targets.iter().zip(row.iter()) {
                let allow_jb = allow_builtin_jsonb && matches!(*slot, InsertTargetSlot::Col(_));
                let Some(s) = expr_to_insert_val_source(expr, allow_jb, &mut has_builtin_jsonb)
                else {
                    ok = false;
                    break;
                };
                match *slot {
                    InsertTargetSlot::Rowid => rowid_src = Some(s),
                    InsertTargetSlot::Col(ci) => col_srcs[ci] = s,
                }
            }
        }
        if ok {
            let cols = tbl
                .columns
                .iter()
                .enumerate()
                .zip(col_srcs)
                .map(|((ci, col), src)| SingleRowInsertCol {
                    src,
                    affinity: affs[ci],
                    notnull_msg: (col.not_null.is_some() && tbl.rowid_alias_col != Some(ci))
                        .then(|| format!("NOT NULL constraint failed: {}.{}", tbl.name, col.name)),
                })
                .collect();
            prog.set_single_row_insert(Some(SingleRowInsertPlan {
                db: db_id,
                root_pgno: tbl.root_pgno,
                rowid_src,
                cols,
                indexes: plan_indexes,
                has_builtin_jsonb,
                real_as_int,
                dup_ext_code,
                dup_msg,
            }));
        }
    }
    // C checks every constraint of a row before its first write
    // (`sqlite3GenerateConstraintChecks`, then `sqlite3CompleteInsertion`) and moves its
    // cursors accordingly; this program checks and writes one index after the other. With
    // indexes it is therefore only used through the one-row plan (no UNIQUE index, one
    // row), whose page references are C's; everything else goes to the general executor.
    if has_indexes && prog.single_row_insert().is_none() {
        return Ok(None);
    }
    Ok(Some(prog))
}

fn expr_to_insert_val_source(
    expr: &Expr,
    allow_builtin_jsonb: bool,
    has_builtin_jsonb: &mut bool,
) -> Option<InsertValSource> {
    match expr {
        Expr::Null => Some(InsertValSource::Null),
        Expr::Bool(b) => Some(InsertValSource::Const(Value::Integer(i64::from(*b)))),
        Expr::Integer(i) => Some(InsertValSource::Const(Value::Integer(*i))),
        Expr::Float(f) => Some(InsertValSource::Const(Value::real(*f))),
        Expr::String(s) if s.len() as i64 > i64::from(sqliters_types::limits::current_length_limit()) => None,
        Expr::String(s) => Some(InsertValSource::Const(Value::Text(s.clone()))),
        Expr::Blob(b) => Some(InsertValSource::Const(Value::Blob(b.clone()))),
        Expr::Bind(bp) => {
            let idx = match bp {
                BindParam::Anonymous(i) | BindParam::Numbered(i) | BindParam::Named(_, i) => *i,
            };
            u32::try_from(idx)
                .ok()
                .filter(|&p| p >= 1)
                .map(InsertValSource::Param1Based)
        }
        Expr::FunctionCall {
            name,
            distinct: false,
            args: FunctionArgs::Exprs(es),
            filter: None,
            over: None,
        } if allow_builtin_jsonb && es.len() == 1 && name.eq_ignore_ascii_case("jsonb") => {
            if let Expr::Bind(bp) = &es[0] {
                let idx = match bp {
                    BindParam::Anonymous(i) | BindParam::Numbered(i) | BindParam::Named(_, i) => *i,
                };
                if let Ok(p) = u32::try_from(idx)
                    && p >= 1
                {
                    *has_builtin_jsonb = true;
                    return Some(InsertValSource::JsonbParam1Based(p));
                }
            }
            None
        }
        Expr::Unary {
            op: UnaryOp::Negate,
            expr: inner,
        } => match inner.as_ref() {
            Expr::Integer(i) => Some(InsertValSource::Const(
                i.checked_neg()
                    .map_or_else(|| Value::real(-(*i as f64)), Value::Integer),
            )),
            Expr::Float(f) => Some(InsertValSource::Const(Value::real(-*f))),
            _ => None,
        },
        Expr::Unary {
            op: UnaryOp::Plus,
            expr: inner,
        } => match inner.as_ref() {
            Expr::Integer(i) => Some(InsertValSource::Const(Value::Integer(*i))),
            Expr::Float(f) => Some(InsertValSource::Const(Value::real(*f))),
            _ => None,
        },
        _ => None,
    }
}

fn db_set_has_any_foreign_keys(db_set: &DatabaseSet) -> bool {
    db_set
        .slots()
        .iter()
        .any(|s| s.schema.tables.iter().any(|t| !t.foreign_keys.is_empty()))
}

fn table_and_indexes_can_compile_dml(
    db_id: DatabaseId,
    slot_schema: &Schema,
    tbl: &TableSchema,
) -> Option<Vec<IndexSchema>> {
    if db_id.index() >= 2
        || Schema::is_schema_table_name(&tbl.name)
        || tbl
            .name
            .as_bytes()
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"sqlite_"))
        || slot_schema.find_virtual_table(&tbl.name).is_some()
        || is_vtab_shadow_table(&tbl.name, slot_schema)
        || tbl.without_rowid
        || tbl.root_pgno == 0
        || tbl.strict
        || !tbl.checks.is_empty()
        || !tbl.foreign_keys.is_empty()
        || tbl.columns.is_empty()
    {
        return None;
    }
    for c in &tbl.columns {
        if c.generated.is_some()
            || c.default_expr.is_some()
            || c.not_null.is_some_and(|act| act != ConflictAction::Abort)
        {
            return None;
        }
    }
    let mut indexes = slot_schema.indexes_for_table(&tbl.name);
    for idx in &indexes {
        if idx.root_pgno == 0
            || idx.where_clause.is_some()
            || (idx.unique && idx.conflict != ConflictAction::Abort)
            || idx.columns.iter().any(|ic| {
                ic.expr.is_some()
                    || ic.col_idx.is_none()
                    || ic.sort_order.custom_collation.is_some()
            })
        {
            return None;
        }
    }
    // `pTab->pIndex` order: the order in which C checks the UNIQUE constraints and writes or
    // deletes the index entries (newest index first, `ON CONFLICT REPLACE` ones last).
    indexes = crate::engine::dml_ordered_indexes(tbl, &indexes);
    Some(indexes)
}

/// Compiles single-row `DELETE FROM <table> WHERE <rowid/ipk> = <expr>` into a zero-allocation
/// VDBE write program when no triggers, foreign keys, `RETURNING`, or virtual tables apply.
pub fn try_compile_delete_in_db_set(
    del: &DeleteStmt,
    db_set: &DatabaseSet,
    functions: &FunctionRegistry,
) -> Result<Option<VdbeProgram>> {
    if !del.ctes.is_empty()
        || del.indexed_by.is_some()
        || !del.returning.is_empty()
        || db_set_has_any_foreign_keys(db_set)
    {
        return Ok(None);
    }
    let Some(ref where_expr) = del.selection else {
        return Ok(None);
    };
    let Some((db_id, slot_name, slot_schema, tbl)) =
        resolve_db_set_table_for_compiler(&del.table, db_set)?
    else {
        return Ok(None);
    };
    if db_set.has_active_triggers_for_event(db_id, &tbl.name, TriggerEventKind::Delete, None) {
        return Ok(None);
    }
    let Some(indexes) = table_and_indexes_can_compile_dml(db_id, slot_schema, &tbl) else {
        return Ok(None);
    };
    if expr_has_unresolved_double_quoted_col(where_expr, &tbl) {
        return Ok(None);
    }
    let alias = del.alias.as_deref();
    let AccessPlan::RowidSeek { key_expr } =
        choose_access_plan_with_schema_name(&tbl, slot_name, alias, Some(where_expr), slot_schema)
    else {
        return Ok(None);
    };
    if !expr_can_compile_in_insert(&key_expr, functions) {
        return Ok(None);
    }
    let is_pure_single_eq = extract_table_col_eq(where_expr, &tbl, slot_name, alias)
        .is_some_and(|(cname, _)| is_rowid_or_ipk_name(&tbl, &cname));

    let n_cols = tbl.columns.len();
    let mut prog = VdbeProgram::new();
    prog.read_only = false;
    let init_addr = prog.emit(Instruction::new(Opcode::Init, 0, 1, 0));
    let body_start = prog.current_addr();
    prog.emit(Instruction::new(Opcode::Transaction, db_id.index() as i32, 1, 0).with_db(db_id));

    let tcur = prog.alloc_cursor();
    prog.emit(
        Instruction::new(Opcode::OpenWrite, tcur, tbl.root_pgno as i32, n_cols as i32)
            .with_db(db_id)
            .with_comment(tbl.name.clone()),
    );
    let mut icurs = Vec::with_capacity(indexes.len());
    for idx in &indexes {
        let ic = prog.alloc_cursor();
        prog.emit(
            Instruction::new(Opcode::OpenWriteIndex, ic, idx.root_pgno as i32, 0)
                .with_db(db_id)
                .with_p4(P4::key_info(idx.key_sort_orders()))
                .with_comment(idx.name.clone()),
        );
        icurs.push((ic, idx));
    }

    let binding = TableBinding {
        tbl: &tbl,
        schema_name: slot_name,
        alias,
        cursor: tcur,
        covering_index: None,
    };

    let key_reg = prog.alloc_register();
    if compile_expr(&mut prog, &key_expr, None, functions, key_reg).is_err() {
        return Ok(None);
    }
    let mut done_jumps = Vec::with_capacity(2);
    done_jumps.push(prog.emit(Instruction::new(Opcode::SeekRowid, tcur, 0, key_reg)));

    if !is_pure_single_eq {
        let cond_reg = prog.alloc_register();
        if compile_expr(&mut prog, where_expr, Some(&binding), functions, cond_reg).is_err() {
            return Ok(None);
        }
        done_jumps.push(prog.emit(Instruction::new(Opcode::JumpIfFalse, cond_reg, 0, 1)));
    }

    let rid_reg = prog.alloc_register();
    prog.emit(Instruction::new(Opcode::Rowid, tcur, rid_reg, 0));

    let max_idx_width = indexes
        .iter()
        .map(|i| i.columns.len() + 1)
        .max()
        .unwrap_or(0);
    let idx_key_base = if max_idx_width > 0 {
        prog.alloc_registers(max_idx_width)
    } else {
        0
    };

    for (ic, idx) in &icurs {
        for (k, ic_col) in idx.columns.iter().enumerate() {
            let ci = ic_col.col_idx.expect("validated col_idx");
            let dst_reg = idx_key_base + k as i32;
            if tbl.rowid_alias_col == Some(ci) {
                prog.emit(Instruction::new(Opcode::Copy, rid_reg, dst_reg, 0));
            } else {
                prog.emit(Instruction::new(Opcode::Column, tcur, ci as i32, dst_reg));
            }
        }
        prog.emit(Instruction::new(
            Opcode::Copy,
            rid_reg,
            idx_key_base + idx.columns.len() as i32,
            0,
        ));
        prog.emit(Instruction::new(
            Opcode::IdxDelete,
            *ic,
            idx_key_base,
            (idx.columns.len() + 1) as i32,
        ));
    }

    prog.emit(Instruction::new(Opcode::Delete, tcur, rid_reg, 0).with_p5(0x02));

    let seek_addr = done_jumps[0];
    let done_addr = prog.current_addr();
    for j in done_jumps {
        prog.patch_p2(j, done_addr);
    }
    for (ic, _) in icurs {
        prog.emit(Instruction::new(Opcode::Close, ic, 0, 0));
    }
    prog.emit(Instruction::new(Opcode::Close, tcur, 0, 0));
    let halt_addr = prog.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
    prog.patch_p2(init_addr, body_start);
    // delete.c: `rowid = ?` is ONEPASS_SINGLE and the table has neither triggers nor foreign
    // keys, so `isMultiWrite` stays 0: C compiles this statement without a statement journal.
    // (No analysis needed: with these preconditions `isMultiWrite` is never set.)
    prog.set_needs_stmt_subsavepoint(false);
    debug_assert!(
        !crate::dml_c::compiled_dml_flags(db_set, crate::dml_c::CompiledDml::Delete(del))
            .uses_stmt_journal()
    );
    if is_pure_single_eq
        && db_id == DatabaseId::MAIN
        && n_cols <= POINT_DML_MAX_COLS
        && !prog.has_function_call()
        && let Some(key) = expr_to_point_dml_source(&key_expr)
        && let Some(plan_indexes) = point_dml_indexes(&tbl, indexes.iter())
    {
        let read_mask = plan_indexes
            .iter()
            .flat_map(|idx| idx.col_slots.iter().flatten())
            .fold(0u32, |mask, &ci| mask | (1u32 << ci));
        prog.set_rowid_point_delete(Some(RowidPointDeletePlan {
            root_pgno: tbl.root_pgno,
            n_cols,
            key,
            indexes: plan_indexes,
            read_mask,
            ticks_hit: (halt_addr + 1) as u64,
            ticks_miss: (seek_addr + 1 + (halt_addr - done_addr + 1)) as u64,
        }));
    }
    Ok(Some(prog))
}

/// Widest table / index key a direct point `UPDATE` / `DELETE` plan handles.
const POINT_DML_MAX_COLS: usize = 16;

/// A bind parameter or plain literal as a point-plan value source: exactly the expressions
/// whose compiled form is a single `Variable` / `Null` / `Integer` / `Int64` / `Real` /
/// `String8` / `Blob` instruction loading that same value.
fn expr_to_point_dml_source(expr: &Expr) -> Option<InsertValSource> {
    if !matches!(
        expr,
        Expr::Null
            | Expr::Bool(_)
            | Expr::Integer(_)
            | Expr::Float(_)
            | Expr::String(_)
            | Expr::Blob(_)
            | Expr::Bind(_)
    ) {
        return None;
    }
    let mut has_builtin_jsonb = false;
    expr_to_insert_val_source(expr, false, &mut has_builtin_jsonb)
}

/// Index descriptions for a point plan, or `None` when a key is too wide for it.
fn point_dml_indexes<'a>(
    tbl: &TableSchema,
    indexes: impl Iterator<Item = &'a IndexSchema>,
) -> Option<Vec<PointDmlIndex>> {
    let mut out = Vec::new();
    for idx in indexes {
        if idx.columns.len() >= POINT_DML_MAX_COLS {
            return None;
        }
        let mut col_slots = Vec::with_capacity(idx.columns.len());
        for ic in &idx.columns {
            let ci = ic.col_idx?;
            col_slots.push((tbl.rowid_alias_col != Some(ci)).then_some(ci));
        }
        out.push(PointDmlIndex {
            root_pgno: idx.root_pgno,
            orders: Arc::from(idx.key_sort_orders()),
            col_slots,
        });
    }
    Some(out)
}

/// Compiles single-row `UPDATE <table> SET col = <expr>, ... WHERE <rowid/ipk> = <expr>`
/// (when rowid itself is not reassigned) into a zero-allocation VDBE write program.
pub fn try_compile_update_in_db_set(
    upd: &UpdateStmt,
    db_set: &DatabaseSet,
    functions: &FunctionRegistry,
) -> Result<Option<VdbeProgram>> {
    if !upd.ctes.is_empty()
        || !matches!(upd.or_conflict, None | Some(ConflictAction::Abort))
        || upd.indexed_by.is_some()
        || upd.from.is_some()
        || !upd.returning.is_empty()
        || upd.assignments.is_empty()
        || db_set_has_any_foreign_keys(db_set)
    {
        return Ok(None);
    }
    let Some(ref where_expr) = upd.selection else {
        return Ok(None);
    };
    let Some((db_id, slot_name, slot_schema, tbl)) =
        resolve_db_set_table_for_compiler(&upd.table, db_set)?
    else {
        return Ok(None);
    };
    let Some(indexes) = table_and_indexes_can_compile_dml(db_id, slot_schema, &tbl) else {
        return Ok(None);
    };
    if expr_has_unresolved_double_quoted_col(where_expr, &tbl) {
        return Ok(None);
    }

    let n_cols = tbl.columns.len();
    let mut modified_col = vec![false; n_cols];
    let mut assigned_exprs: Vec<(usize, &Expr)> = Vec::with_capacity(upd.assignments.len());
    let mut mod_col_names: Vec<&str> = Vec::with_capacity(upd.assignments.len());
    for sa in &upd.assignments {
        if sa.row_value || sa.columns.len() != 1 {
            return Ok(None);
        }
        let cname = &sa.columns[0];
        if tbl.is_implicit_rowid_name(cname) {
            return Ok(None);
        }
        let Some((ci, col_def)) = tbl.find_column(cname) else {
            return Ok(None);
        };
        if tbl.rowid_alias_col == Some(ci) || modified_col[ci] {
            return Ok(None);
        }
        if expr_has_unresolved_double_quoted_col(&sa.expr, &tbl) {
            return Ok(None);
        }
        modified_col[ci] = true;
        mod_col_names.push(col_def.name.as_str());
        assigned_exprs.push((ci, &sa.expr));
    }

    if db_set.has_active_triggers_for_event(
        db_id,
        &tbl.name,
        TriggerEventKind::Update,
        Some(&mod_col_names),
    ) {
        return Ok(None);
    }

    let alias = upd.alias.as_deref();
    let AccessPlan::RowidSeek { key_expr } =
        choose_access_plan_with_schema_name(&tbl, slot_name, alias, Some(where_expr), slot_schema)
    else {
        return Ok(None);
    };
    if !expr_can_compile_in_insert(&key_expr, functions) {
        return Ok(None);
    }
    let is_pure_single_eq = extract_table_col_eq(where_expr, &tbl, slot_name, alias)
        .is_some_and(|(cname, _)| is_rowid_or_ipk_name(&tbl, &cname));

    // Storage form of integral values in REAL-affinity columns for this statement.
    if tbl.strict && tbl.has_real_col() && !indexes.is_empty() {
        return Ok(None);
    }
    let real_as_int = crate::engine::real_cols_stored_as_int_on_update(
        &tbl,
        &indexes,
        &modified_col,
        false,
        false,
    );
    sqliters_types::dtrace!(
        "TR|real|stmt|kind=update tbl={} o={}",
        tbl.name,
        if !tbl.has_real_col() {
            "no-real-column"
        } else if real_as_int {
            "int-form"
        } else {
            "float-form"
        }
    );

    // Only open and maintain secondary indexes that reference at least one modified column!
    let affected_indexes: Vec<IndexSchema> = indexes
        .into_iter()
        .filter(|idx| {
            idx.columns
                .iter()
                .any(|ic| ic.col_idx.is_some_and(|ci| modified_col[ci]))
        })
        .collect();

    let mut prog = VdbeProgram::new();
    prog.read_only = false;
    let init_addr = prog.emit(Instruction::new(Opcode::Init, 0, 1, 0));
    let body_start = prog.current_addr();
    prog.emit(Instruction::new(Opcode::Transaction, db_id.index() as i32, 1, 0).with_db(db_id));

    let tcur = prog.alloc_cursor();
    prog.emit(
        Instruction::new(Opcode::OpenWrite, tcur, tbl.root_pgno as i32, n_cols as i32)
            .with_db(db_id)
            .with_comment(tbl.name.clone()),
    );
    let mut icurs = Vec::with_capacity(affected_indexes.len());
    for idx in &affected_indexes {
        let ic = prog.alloc_cursor();
        let u_msg = if idx.unique {
            let cols_str = idx
                .columns
                .iter()
                .map(|c| format!("{}.{}", tbl.name, c.name))
                .collect::<Vec<_>>()
                .join(", ");
            Some(format!("UNIQUE constraint failed: {cols_str}"))
        } else {
            None
        };
        prog.emit(
            Instruction::new(Opcode::OpenWriteIndex, ic, idx.root_pgno as i32, 0)
                .with_db(db_id)
                .with_p4(P4::key_info(idx.key_sort_orders()))
                .with_comment(idx.name.clone()),
        );
        icurs.push((ic, idx, u_msg));
    }

    let binding = TableBinding {
        tbl: &tbl,
        schema_name: slot_name,
        alias,
        cursor: tcur,
        covering_index: None,
    };

    let key_reg = prog.alloc_register();
    if compile_expr(&mut prog, &key_expr, None, functions, key_reg).is_err() {
        return Ok(None);
    }
    let mut done_jumps = Vec::with_capacity(2);
    done_jumps.push(prog.emit(Instruction::new(Opcode::SeekRowid, tcur, 0, key_reg)));

    if !is_pure_single_eq {
        let cond_reg = prog.alloc_register();
        if compile_expr(&mut prog, where_expr, Some(&binding), functions, cond_reg).is_err() {
            return Ok(None);
        }
        done_jumps.push(prog.emit(Instruction::new(Opcode::JumpIfFalse, cond_reg, 0, 1)));
    }

    let rid_reg = prog.alloc_register();
    prog.emit(Instruction::new(Opcode::Rowid, tcur, rid_reg, 0));

    let new_col_base = prog.alloc_registers(n_cols);
    let mut old_mod_regs: Vec<Option<i32>> = vec![None; n_cols];
    for ci in 0..n_cols {
        if tbl.rowid_alias_col == Some(ci) {
            prog.emit(Instruction::new(
                Opcode::Null,
                0,
                new_col_base + ci as i32,
                0,
            ));
        } else if !modified_col[ci] {
            prog.emit(Instruction::new(
                Opcode::Column,
                tcur,
                ci as i32,
                new_col_base + ci as i32,
            ));
            if tbl.columns[ci].affinity == TypeAffinity::Real {
                prog.emit(Instruction::new(
                    Opcode::RealAffinity,
                    new_col_base + ci as i32,
                    0,
                    0,
                ));
            }
        } else if affected_indexes
            .iter()
            .any(|idx| idx.columns.iter().any(|ic| ic.col_idx == Some(ci)))
        {
            let old_r = prog.alloc_register();
            prog.emit(Instruction::new(Opcode::Column, tcur, ci as i32, old_r));
            old_mod_regs[ci] = Some(old_r);
        }
    }

    for &(ci, expr) in &assigned_exprs {
        if compile_expr(
            &mut prog,
            expr,
            Some(&binding),
            functions,
            new_col_base + ci as i32,
        )
        .is_err()
        {
            return Ok(None);
        }
    }

    let mut notnull_jumps: Vec<(usize, usize)> = Vec::new();
    for &(ci, _) in &assigned_exprs {
        let aff = tbl.columns[ci].affinity;
        if aff != TypeAffinity::Blob {
            prog.emit(
                Instruction::new(Opcode::Affinity, new_col_base + ci as i32, 1, 0)
                    .with_p4(P4::Affinity(vec![aff])),
            );
        }
        if tbl.columns[ci].not_null.is_some() {
            let j_nn = prog.emit(Instruction::new(
                Opcode::IsNull,
                new_col_base + ci as i32,
                0,
                0,
            ));
            notnull_jumps.push((j_nn, ci));
        }
    }

    if !icurs.is_empty() {
        let max_idx_width = affected_indexes
            .iter()
            .map(|i| i.columns.len() + 1)
            .max()
            .unwrap_or(0);
        let idx_key_base = prog.alloc_registers(max_idx_width);
        let idx_rec_reg = prog.alloc_register();

        // update.c: all old index entries are deleted first (`sqlite3GenerateRowIndexDelete`),
        // then the new entries are inserted (`sqlite3CompleteInsertion`), the table row last.
        for (ic, idx, _) in &icurs {
            // Delete old index entry
            for (k, ic_col) in idx.columns.iter().enumerate() {
                let ci = ic_col.col_idx.expect("validated col_idx");
                let src_reg = if tbl.rowid_alias_col == Some(ci) {
                    rid_reg
                } else if let Some(old_r) = old_mod_regs[ci] {
                    old_r
                } else {
                    new_col_base + ci as i32
                };
                prog.emit(Instruction::new(
                    Opcode::Copy,
                    src_reg,
                    idx_key_base + k as i32,
                    0,
                ));
            }
            prog.emit(Instruction::new(
                Opcode::Copy,
                rid_reg,
                idx_key_base + idx.columns.len() as i32,
                0,
            ));
            prog.emit(Instruction::new(
                Opcode::IdxDelete,
                *ic,
                idx_key_base,
                (idx.columns.len() + 1) as i32,
            ));
        }
        for (ic, idx, u_msg) in &icurs {
            // Insert new index entry
            for (k, ic_col) in idx.columns.iter().enumerate() {
                let ci = ic_col.col_idx.expect("validated col_idx");
                let src_reg = if tbl.rowid_alias_col == Some(ci) {
                    rid_reg
                } else {
                    new_col_base + ci as i32
                };
                prog.emit(Instruction::new(
                    Opcode::Copy,
                    src_reg,
                    idx_key_base + k as i32,
                    0,
                ));
            }
            prog.emit(Instruction::new(
                Opcode::Copy,
                rid_reg,
                idx_key_base + idx.columns.len() as i32,
                0,
            ));
            prog.emit(Instruction::new(
                Opcode::MakeRecord,
                idx_key_base,
                (idx.columns.len() + 1) as i32,
                idx_rec_reg,
            ));
            let p5 = if !idx.unique {
                0
            } else if idx.origin == "pk" {
                2
            } else {
                1
            };
            let mut idx_ins = Instruction::new(Opcode::IdxInsert, *ic, idx_rec_reg, 0).with_p5(p5);
            if let Some(msg) = u_msg {
                idx_ins = idx_ins.with_p4(P4::Str(msg.clone()));
            }
            prog.emit(idx_ins);
        }
    }

    let rec_reg = prog.alloc_register();
    if real_as_int {
        prog.emit(
            Instruction::new(Opcode::MakeRecordAff, new_col_base, n_cols as i32, rec_reg).with_p4(
                P4::Affinity(tbl.columns.iter().map(|c| c.affinity).collect()),
            ),
        );
    } else {
        prog.emit(Instruction::new(
            Opcode::MakeRecord,
            new_col_base,
            n_cols as i32,
            rec_reg,
        ));
    }
    prog.emit(Instruction::new(Opcode::Insert, tcur, rec_reg, rid_reg).with_p5(0x02));

    let seek_addr = done_jumps[0];
    let done_addr = prog.current_addr();
    for j in done_jumps {
        prog.patch_p2(j, done_addr);
    }
    let can_elide_stmt_sp = affected_indexes.iter().all(|i| !i.unique) && !prog.has_function_call();
    for (ic, _, _) in icurs {
        prog.emit(Instruction::new(Opcode::Close, ic, 0, 0));
    }
    prog.emit(Instruction::new(Opcode::Close, tcur, 0, 0));
    let halt_addr = prog.emit(Instruction::new(Opcode::Halt, 0, 0, 0));

    for (j_addr, ci) in notnull_jumps {
        let halt_addr = prog.current_addr();
        prog.patch_p2(j_addr, halt_addr);
        let msg = format!(
            "NOT NULL constraint failed: {}.{}",
            tbl.name, tbl.columns[ci].name
        );
        prog.emit(
            Instruction::new(
                Opcode::Halt,
                sqliters_types::extended::SQLITE_CONSTRAINT_NOTNULL,
                0,
                0,
            )
            .with_p4(P4::Str(msg)),
        );
    }

    prog.patch_p2(init_addr, body_start);
    // update.c: `rowid = ?` is ONEPASS_SINGLE (`isMultiWrite` stays 0 without triggers and
    // foreign keys): no statement journal in C. The program deletes the old index entries
    // before it checks the new ones, so with a rewritten UNIQUE index it is not abort-safe.
    // (The full analysis is only needed when the rowid is declared ON CONFLICT REPLACE: a
    // rowid change could then reach insert.c:2370.)
    prog.set_needs_stmt_subsavepoint(
        tbl.rowid_pk_conflict == ConflictAction::Replace
            && crate::dml_c::compiled_dml_flags(db_set, crate::dml_c::CompiledDml::Update(upd))
                .uses_stmt_journal(),
    );
    debug_assert!(
        tbl.rowid_pk_conflict == ConflictAction::Replace
            || !crate::dml_c::compiled_dml_flags(db_set, crate::dml_c::CompiledDml::Update(upd))
                .uses_stmt_journal()
    );
    prog.set_abort_safe_without_stmt_journal(affected_indexes.iter().all(|i| !i.unique));
    if is_pure_single_eq
        && can_elide_stmt_sp
        && db_id == DatabaseId::MAIN
        && n_cols <= POINT_DML_MAX_COLS
        && let Some(key) = expr_to_point_dml_source(&key_expr)
        && let Some(sets) = assigned_exprs
            .iter()
            .map(|&(ci, expr)| {
                expr_to_point_dml_source(expr).map(|src| PointUpdateSet {
                    col: ci,
                    src,
                    affinity: tbl.columns[ci].affinity,
                    not_null: tbl.columns[ci].not_null.is_some(),
                })
            })
            .collect::<Option<Vec<_>>>()
        && let Some(plan_indexes) = point_dml_indexes(&tbl, affected_indexes.iter())
    {
        let mut read_mask = 0u32;
        for (ci, &modified) in modified_col.iter().enumerate() {
            let in_affected_index = affected_indexes
                .iter()
                .any(|idx| idx.columns.iter().any(|ic| ic.col_idx == Some(ci)));
            if tbl.rowid_alias_col != Some(ci) && (!modified || in_affected_index) {
                read_mask |= 1u32 << ci;
            }
        }
        prog.set_rowid_point_update(Some(RowidPointUpdatePlan {
            root_pgno: tbl.root_pgno,
            n_cols,
            rowid_alias_col: tbl.rowid_alias_col,
            key,
            sets,
            indexes: plan_indexes,
            read_mask,
            real_cols: tbl
                .columns
                .iter()
                .enumerate()
                .filter(|(ci, c)| {
                    c.affinity == TypeAffinity::Real && tbl.rowid_alias_col != Some(*ci)
                })
                .map(|(ci, _)| ci)
                .collect(),
            real_as_int,
            ticks_hit: (halt_addr + 1) as u64,
            ticks_miss: (seek_addr + 1 + (halt_addr - done_addr + 1)) as u64,
        }));
    }
    // A rewritten UNIQUE index: C tests the new key (`OP_NoConflict`) before it deletes the
    // old entries; this program deletes first and tests while it inserts. The general
    // executor follows C's order.
    if prog.rowid_point_update().is_none() && affected_indexes.iter().any(|i| i.unique) {
        return Ok(None);
    }
    Ok(Some(prog))
}

fn try_compile_select_core<'a, F>(
    stmt: &SelectStmt,
    functions: &FunctionRegistry,
    collations: Option<&'a CollationRegistry>,
    reverse_unordered_selects: bool,
    resolve_table: F,
) -> Result<Option<VdbeProgram>>
where
    F: FnOnce(&QualifiedName) -> Result<Option<(DatabaseId, &'a str, &'a Schema, TableSchema)>>,
{
    if !stmt.ctes.is_empty() || !stmt.body.compounds.is_empty() {
        return Ok(None);
    }
    let SelectCore::Select {
        distinct,
        projection,
        from,
        selection,
        group_by,
        having,
        windows,
    } = &stmt.body.head
    else {
        return Ok(None);
    };

    if *distinct
        || !group_by.is_empty()
        || having.is_some()
        || !windows.is_empty()
        || core_has_window(&stmt.body.head, &stmt.order_by)
    {
        return Ok(None);
    }

    // Check for aggregates or subqueries in projection / selection / order_by / limit
    for rc in projection {
        if let ResultColumn::Expr { expr, .. } = rc
            && (expr_contains_aggregate_with_functions(expr, functions)
                || expr_contains_subquery(expr))
        {
            return Ok(None);
        }
    }
    if let Some(w) = selection
        && (expr_contains_aggregate_with_functions(w, functions) || expr_contains_subquery(w))
    {
        return Ok(None);
    }
    for ob in &stmt.order_by {
        if expr_contains_aggregate_with_functions(&ob.expr, functions)
            || expr_contains_subquery(&ob.expr)
        {
            return Ok(None);
        }
    }
    if let Some(lim) = &stmt.limit
        && (expr_contains_subquery(&lim.limit)
            || lim.offset.as_ref().is_some_and(expr_contains_subquery))
    {
        return Ok(None);
    }

    match from {
        None => {
            if !stmt.order_by.is_empty() {
                // Trivial 1-row tableless query; ORDER BY is a no-op if valid
            }
            compile_tableless_select(
                projection,
                selection.as_ref(),
                stmt.limit.as_ref(),
                functions,
            )
        }
        Some(FromClause { head, joins }) if joins.is_empty() => {
            let TableOrSubquery::Table {
                name,
                table_args: None,
                alias,
                indexed_by,
            } = head
            else {
                return Ok(None);
            };
            if matches!(indexed_by, Some(IndexHint::IndexedBy(_))) {
                return Ok(None);
            }
            let Some((db_id, slot_name, slot_schema, tbl)) = resolve_table(name)? else {
                return Ok(None);
            };
            if tbl.columns.iter().any(|c| c.generated.is_some()) {
                return Ok(None);
            }
            compile_single_table_select(
                SingleTableSource {
                    db_id,
                    schema_name: slot_name,
                    tbl: &tbl,
                    alias: alias.as_deref(),
                    indexed_by: indexed_by.as_ref(),
                    reverse_unordered_selects,
                    collations,
                },
                projection,
                selection.as_ref(),
                &stmt.order_by,
                stmt.limit.as_ref(),
                slot_schema,
                functions,
            )
        }
        Some(_) => Ok(None),
    }
}

fn compile_tableless_select(
    projection: &[ResultColumn],
    selection: Option<&Expr>,
    limit: Option<&LimitClause>,
    functions: &FunctionRegistry,
) -> Result<Option<VdbeProgram>> {
    let mut prog = VdbeProgram::new();
    let init_addr = prog.emit(Instruction::new(Opcode::Init, 0, 0, 0));

    let mut proj_exprs = Vec::with_capacity(projection.len());
    let mut col_names = Vec::with_capacity(projection.len());
    for rc in projection {
        match rc {
            ResultColumn::Star | ResultColumn::TableStar { .. } => {
                return Err(SqliteError::new(ErrorCode::Error, "no tables specified"));
            }
            ResultColumn::Expr {
                expr,
                alias,
                span_text,
            } => {
                let name = alias.clone().unwrap_or_else(|| match expr {
                    Expr::Column(cref) => cref.column.clone(),
                    _ => span_text.clone().unwrap_or_else(|| expr_column_label(expr)),
                });
                col_names.push(name);
                proj_exprs.push(expr.clone());
            }
        }
    }
    prog.column_names = col_names;

    let mut jumps_to_halt = Vec::new();

    if let Some(lim) = limit {
        let lim_reg = prog.alloc_register();
        if compile_expr(&mut prog, &lim.limit, None, functions, lim_reg).is_err() {
            return Ok(None);
        }
        prog.emit(Instruction::new(Opcode::MustBeInt, lim_reg, 0, 0));
        jumps_to_halt.push(prog.emit(Instruction::new(Opcode::JumpIfFalse, lim_reg, 0, 0)));

        if let Some(off_expr) = &lim.offset {
            let off_reg = prog.alloc_register();
            if compile_expr(&mut prog, off_expr, None, functions, off_reg).is_err() {
                return Ok(None);
            }
            prog.emit(Instruction::new(Opcode::MustBeInt, off_reg, 0, 0));
            let zero_reg = prog.alloc_register();
            prog.emit(Instruction::new(Opcode::Integer, 0, zero_reg, 0));
            let gt_reg = prog.alloc_register();
            prog.emit(Instruction::new(Opcode::Gt, off_reg, zero_reg, gt_reg));
            jumps_to_halt.push(prog.emit(Instruction::new(Opcode::JumpIfTrue, gt_reg, 0, 0)));
        }
    }

    if let Some(w) = selection {
        let cond_reg = prog.alloc_register();
        if compile_expr(&mut prog, w, None, functions, cond_reg).is_err() {
            return Ok(None);
        }
        jumps_to_halt.push(prog.emit(Instruction::new(Opcode::JumpIfFalse, cond_reg, 0, 1)));
    }

    let out_base = prog.alloc_registers(proj_exprs.len());
    for (i, e) in proj_exprs.iter().enumerate() {
        if compile_expr(&mut prog, e, None, functions, out_base + i as i32).is_err() {
            return Ok(None);
        }
    }
    prog.emit(Instruction::new(Opcode::ResultRow, out_base, proj_exprs.len() as i32, 0).with_p5(1));

    let halt_addr = prog.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
    for j in jumps_to_halt {
        prog.patch_p2(j, halt_addr);
    }
    prog.patch_p2(init_addr, 1);
    Ok(Some(prog))
}

struct SingleTableSource<'a> {
    db_id: DatabaseId,
    schema_name: &'a str,
    tbl: &'a TableSchema,
    alias: Option<&'a str>,
    indexed_by: Option<&'a IndexHint>,
    reverse_unordered_selects: bool,
    collations: Option<&'a CollationRegistry>,
}

fn step_clock_projection(expr: &Expr, functions: &FunctionRegistry) -> Option<bool> {
    match expr {
        Expr::Null
        | Expr::Bool(_)
        | Expr::Integer(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::Bind(_)
        | Expr::Column(_) => Some(false),
        Expr::Binary { left, right, .. } => Some(
            step_clock_projection(left, functions)? | step_clock_projection(right, functions)?,
        ),
        Expr::FunctionCall {
            name,
            args: FunctionArgs::Exprs(args),
            distinct: false,
            filter: None,
            over: None,
        } => {
            if [
                "strftime", "timediff", "current_date", "current_time", "current_timestamp",
            ]
            .iter()
            .any(|builtin| name.eq_ignore_ascii_case(builtin))
            {
                return None;
            }
            let date = step_clock_date_scalar(name);
            if date {
                let input = match args.as_slice() {
                    [input] => input,
                    [input, Expr::String(modifier)]
                        if modifier.eq_ignore_ascii_case("subsec")
                            || modifier.eq_ignore_ascii_case("subsecond") =>
                    {
                        input
                    }
                    _ => return None,
                };
                if expr_is_table_independent(input)
                    || functions.find_scalar(name, args.len()).is_some()
                {
                    return None;
                }
            }
            args.iter().try_fold(date, |has_date, arg| {
                Some(has_date | step_clock_projection(arg, functions)?)
            })
        }
        _ => None,
    }
}

fn compile_single_table_select(
    source: SingleTableSource<'_>,
    projection: &[ResultColumn],
    selection: Option<&Expr>,
    order_by: &[OrderByTerm],
    limit: Option<&LimitClause>,
    schema: &Schema,
    functions: &FunctionRegistry,
) -> Result<Option<VdbeProgram>> {
    let SingleTableSource {
        db_id,
        schema_name,
        tbl,
        alias,
        indexed_by,
        reverse_unordered_selects,
        collations,
    } = source;
    let mut prog = VdbeProgram::new();
    let init_addr = prog.emit(Instruction::new(Opcode::Init, 0, 0, 0));

    // Expand projection (`*`, `t.*`, `s.t.*`, expressions)
    let table_ref_name = alias.unwrap_or(&tbl.name);
    let mut expanded: Vec<(Expr, String, Option<String>)> = Vec::new();
    for rc in projection {
        match rc {
            ResultColumn::Star => {
                for c in &tbl.columns {
                    expanded.push((
                        Expr::Column(ColumnRef::unqualified(c.name.clone())),
                        c.name.clone(),
                        None,
                    ));
                }
            }
            ResultColumn::TableStar {
                schema: star_schema,
                table: tname,
            } => {
                let schema_ok = match star_schema.as_deref() {
                    Some(s) => s.eq_ignore_ascii_case(schema_name),
                    None => true,
                };
                if !schema_ok || !tname.eq_ignore_ascii_case(table_ref_name) {
                    let disp = match star_schema {
                        Some(s) => format!("{s}.{tname}"),
                        None => tname.clone(),
                    };
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        format!("no such table: {disp}"),
                    ));
                }
                for c in &tbl.columns {
                    expanded.push((
                        Expr::Column(ColumnRef {
                            schema: star_schema.clone(),
                            table: Some(tname.clone()),
                            column: c.name.clone(),
                            double_quoted: false,
                        }),
                        c.name.clone(),
                        None,
                    ));
                }
            }
            ResultColumn::Expr {
                expr,
                alias: al,
                span_text,
            } => {
                if expr_has_unresolved_double_quoted_col(expr, tbl) {
                    return Ok(None);
                }
                let label = al.clone().unwrap_or_else(|| match expr {
                    Expr::Column(cref) => {
                        if let Some((_, col)) = tbl.find_column(&cref.column) {
                            col.name.clone()
                        } else if tbl.is_implicit_rowid_name(&cref.column) {
                            tbl.rowid_alias_col
                                .map(|idx| tbl.columns[idx].name.clone())
                                .unwrap_or_else(|| "rowid".to_owned())
                        } else {
                            cref.column.clone()
                        }
                    }
                    _ => span_text.clone().unwrap_or_else(|| expr_column_label(expr)),
                });
                expanded.push((expr.clone(), label, al.clone()));
            }
        }
    }
    prog.column_names = expanded.iter().map(|(_, name, _)| name.clone()).collect();

    // Choose access plan first so covering index queries do NOT open or seek the table cursor!
    if matches!(indexed_by, Some(IndexHint::IndexedBy(_))) {
        return Ok(None);
    }
    let named_order = if !tbl.without_rowid
        && selection.is_none() && limit.is_none() && indexed_by.is_none()
    {
        let column_order = || {
            named_collation_column_order_term(tbl, schema_name, alias, projection, order_by)
        };
        let order = match db_id {
            DatabaseId::MAIN | DatabaseId::TEMP => {
                named_collation_alias_order_term(db_id, projection, order_by).or_else(column_order)
            }
            _ => None,
        };
        order.filter(|(_, name)| collations.is_some_and(|registry| registry.has_collation(name)))
    } else {
        None
    };
    let plan_order = named_order.as_ref().map_or(order_by, |(term, _)| std::slice::from_ref(term));
    // A quoted TEMP output alias has a resolved order expression even when the table
    // has no column of that name.
    let resolved_order = if db_id == DatabaseId::TEMP { plan_order } else { order_by };
    if selection.is_some_and(|w| expr_has_unresolved_double_quoted_col(w, tbl))
        || resolved_order.iter()
            .any(|ob| expr_has_unresolved_double_quoted_col(&ob.expr, tbl))
        || limit.as_ref().is_some_and(|lim| {
            expr_has_unresolved_double_quoted_col(&lim.limit, tbl)
                || lim
                    .offset
                    .as_ref()
                    .is_some_and(|o| expr_has_unresolved_double_quoted_col(o, tbl))
        })
    {
        return Ok(None);
    }
    let plan = choose_plain_table_plan(
        tbl,
        schema_name,
        alias,
        selection,
        schema,
        QueryPlanContext {
            projection: Some(projection),
            group_by: &[],
            having: None,
            order_by: plan_order,
            indexed_by,
            is_count_star_only: false,
        },
        !reverse_unordered_selects && db_id == DatabaseId::MAIN,
    );
    // A plain ascending rowid order can stream through the table, as C does.
    // A covering scan of an unrelated index would otherwise materialize a sorter.
    let plan = if !tbl.without_rowid && selection.is_none() && limit.is_none()
        && indexed_by.is_none()
        && let [term] = order_by
        && !term.desc && term.nulls_last.is_none()
        && let Some((_, resolved_order)) = resolve_order_by_source(&term.expr, &expanded, tbl)
        && is_table_rowid_column_expr(&resolved_order, tbl, schema_name, alias)
        && let AccessPlan::IndexFullScan { index, is_covering: true } = &plan
        && !index.columns.first().is_some_and(|key| {
            !key.sort_order.desc
                && match_index_col_target(&resolved_order, key, tbl, schema_name, alias).is_some()
        })
    {
        AccessPlan::FullScan
    } else {
        plan
    };

    // Delegate range scans, IN-list seeks, and MULTI-INDEX OR to the relational engine with B-Tree range seeks
    if matches!(
        plan,
        AccessPlan::RowidRange { .. }
            | AccessPlan::RowidIn { .. }
            | AccessPlan::IndexRangeScan { .. }
            | AccessPlan::MultiIndexOr { .. }
    ) {
        return Ok(None);
    }

    let covering_secondary_idx: Option<&IndexSchema> = match &plan {
        AccessPlan::IndexFullScan {
            index,
            is_covering: true,
        }
        | AccessPlan::IndexSeek {
            index,
            is_covering: true,
            ..
        } if !(tbl.without_rowid && index.origin == "pk" && index.root_pgno == tbl.root_pgno) => {
            Some(index)
        }
        _ => None,
    };

    // Begin read transaction & open table or covering index cursor
    let tbl_cursor = prog.alloc_cursor();
    let mut idx_cursor_opt = None;
    let body_start = prog.current_addr();
    prog.emit(Instruction::new(Opcode::Transaction, db_id.index() as i32, 0, 0).with_db(db_id));

    // LIMIT 0 skips OFFSET evaluation and the scan, including any sorter.
    let mut zero_limit_jump = None;
    let limit_regs = if let Some(lim) = limit {
        let rem_reg = prog.alloc_register();
        compile_expr(&mut prog, &lim.limit, None, functions, rem_reg)?;
        prog.emit(Instruction::new(Opcode::MustBeInt, rem_reg, 0, 0));
        zero_limit_jump = Some(prog.emit(Instruction::new(Opcode::JumpIfFalse, rem_reg, 0, 0)));
        let off_reg = if let Some(off_e) = &lim.offset {
            let r = prog.alloc_register();
            compile_expr(&mut prog, off_e, None, functions, r)?;
            prog.emit(Instruction::new(Opcode::MustBeInt, r, 0, 0));
            Some(r)
        } else {
            None
        };
        let one_reg = prog.alloc_register();
        prog.emit(Instruction::new(Opcode::Integer, 1, one_reg, 0));
        let zero_reg = prog.alloc_register();
        prog.emit(Instruction::new(Opcode::Integer, 0, zero_reg, 0));
        Some((rem_reg, off_reg, one_reg, zero_reg))
    } else {
        None
    };

    let covering_binding = if let Some(cov_idx) = covering_secondary_idx {
        let icur = prog.alloc_cursor();
        idx_cursor_opt = Some(icur);
        prog.emit(
            Instruction::new(Opcode::OpenReadIndex, icur, cov_idx.root_pgno as i32, 0)
                .with_db(db_id)
                .with_p4(P4::key_info(cov_idx.key_sort_orders()))
                .with_comment(cov_idx.name.clone()),
        );
        Some((cov_idx, icur))
    } else {
        if tbl.without_rowid {
            prog.emit(
                Instruction::new(Opcode::OpenReadIndex, tbl_cursor, tbl.root_pgno as i32, 0)
                    .with_db(db_id)
                    .with_p4(P4::key_info(tbl.without_rowid_pk_orders()))
                    .with_comment(tbl.name.clone()),
            );
        } else {
            prog.emit(
                Instruction::new(
                    Opcode::OpenRead,
                    tbl_cursor,
                    tbl.root_pgno as i32,
                    tbl.columns.len() as i32,
                )
                .with_db(db_id)
                .with_comment(tbl.name.clone()),
            );
        }
        None
    };

    let binding = TableBinding {
        tbl,
        schema_name,
        alias,
        cursor: tbl_cursor,
        covering_index: covering_binding,
    };

    // Match the named order to the physical scan direction before omitting the sorter.
    let named_index_direction = named_order.as_ref().and_then(|_| {
        covering_named_index_scan_direction(&plan, tbl, schema_name, alias, plan_order).filter(
            |&reverse| {
                !reverse || db_id == DatabaseId::TEMP
                    || matches!(projection, [ResultColumn::Expr { alias: None, .. }])
            },
        )
    });
    let reverse_named_index = named_index_direction == Some(true);
    // Optional Sorter setup for ORDER BY (elided when a natural ascending rowid scan,
    // `WITHOUT ROWID` primary B-Tree scan, or forward index scan already satisfies `ORDER BY`!)
    let sorter_setup = if !order_by.is_empty() && named_index_direction.is_none() {
        let mut sort_sources = Vec::with_capacity(order_by.len());
        let mut sort_orders = Vec::with_capacity(order_by.len());
        let mut resolved_exprs = Vec::with_capacity(order_by.len());
        for ob in order_by {
            let Some((src, coll_ref_expr)) = resolve_order_by_source(&ob.expr, &expanded, tbl)
            else {
                return Ok(None);
            };
            let coll_name = if let Expr::Collate { collation, .. } = &ob.expr {
                collation.as_str()
            } else {
                infer_expr_collation_name(skip_unary_plus_for_collation(&coll_ref_expr), tbl)
            };
            let Some(coll) = Collation::from_name(coll_name) else {
                return Ok(None);
            };
            let desc = ob.desc;
            let nulls_last = ob.nulls_last.unwrap_or(desc);
            resolved_exprs.push(coll_ref_expr);
            sort_sources.push(src);
            sort_orders.push(KeySortOrder {
                desc,
                nulls_last,
                collation: coll,
                custom_collation: None,
            });
        }

        let natural_rowid_order = order_by.len() == 1
            && !order_by[0].desc
            && matches!(plan, AccessPlan::FullScan | AccessPlan::RowidSeek { .. })
            && resolved_exprs
                .first()
                .is_some_and(|e| is_table_rowid_column_expr(e, tbl, schema_name, alias));

        let natural_without_rowid_order = tbl.without_rowid
            && matches!(plan, AccessPlan::FullScan)
            && order_by.len() <= tbl.without_rowid_pk_cols.len()
            && resolved_exprs
                .iter()
                .zip(sort_orders.iter())
                .zip(tbl.without_rowid_pk_cols.iter())
                .all(|((re, so), pk_ic)| {
                    *so == pk_ic.sort_order
                        && pk_ic.col_idx.is_some_and(|pk_ci| {
                            is_exact_table_column_expr(re, tbl, schema_name, alias, pk_ci)
                        })
                });

        let natural_index_order = match &plan {
            AccessPlan::IndexFullScan { index, .. } => {
                order_by.len() <= index.columns.len()
                    && resolved_exprs
                        .iter()
                        .zip(sort_orders.iter())
                        .zip(index.columns.iter())
                        .all(|((re, so), ic)| {
                            *so == ic.sort_order
                                && match_index_col_target(re, ic, tbl, schema_name, alias).is_some()
                        })
            }
            _ => false,
        };

        if natural_rowid_order || natural_without_rowid_order || natural_index_order {
            None
        } else {
            let s_cursor = prog.alloc_cursor();
            prog.emit(
                Instruction::new(
                    Opcode::SorterOpen,
                    s_cursor,
                    (sort_sources.len() + expanded.len()) as i32,
                    0,
                )
                .with_p4(P4::key_info(sort_orders)),
            );
            Some((s_cursor, sort_sources))
        }
    } else {
        None
    };

    let mut jumps_after_scan = Vec::new();
    let mut jumps_next_row = Vec::new();
    let mut seek_advance_cursor = None;

    if reverse_unordered_selects
        && db_id == DatabaseId::MAIN
        && tbl.schema_rowid > 0
        && !tbl.without_rowid
        && selection.is_none()
        && order_by.is_empty()
        && crate::engine::is_plain_reverse_projection(projection)
        && matches!(plan, AccessPlan::FullScan)
    {
        // The relational executor can traverse this rowid table backwards.
        return Ok(None);
    }
    let loop_top = match &plan {
        AccessPlan::FullScan => {
            let rewind = prog.emit(Instruction::new(Opcode::Rewind, tbl_cursor, 0, 0));
            jumps_after_scan.push(rewind);
            prog.current_addr()
        }
        AccessPlan::IndexFullScan { index, is_covering } => {
            let icur = if let Some((_, cov_cur)) = covering_binding {
                cov_cur
            } else {
                let c = prog.alloc_cursor();
                idx_cursor_opt = Some(c);
                prog.emit(
                    Instruction::new(Opcode::OpenReadIndex, c, index.root_pgno as i32, 0)
                        .with_db(db_id)
                        .with_p4(P4::key_info(index.key_sort_orders()))
                        .with_comment(index.name.clone()),
                );
                c
            };
            seek_advance_cursor = Some(icur);
            let start = if reverse_named_index { Opcode::Last } else { Opcode::Rewind };
            let scan_start = prog.emit(Instruction::new(start, icur, 0, 0));
            jumps_after_scan.push(scan_start);
            let top = prog.current_addr();
            if !*is_covering {
                if tbl.without_rowid {
                    let mut pk_slots_in_idx = Vec::new();
                    for pk_col in &tbl.without_rowid_pk_cols {
                        let Some(slot) = index.without_rowid_pk_slot_in_index(pk_col) else {
                            return Ok(None);
                        };
                        pk_slots_in_idx.push(slot);
                    }
                    let pk_base = prog.alloc_registers(pk_slots_in_idx.len());
                    for (k, &slot) in pk_slots_in_idx.iter().enumerate() {
                        prog.emit(Instruction::new(
                            Opcode::Column,
                            icur,
                            slot as i32,
                            pk_base + k as i32,
                        ));
                    }
                    let seek_tbl = prog.emit(
                        Instruction::new(Opcode::SeekIndexEqual, tbl_cursor, 0, pk_base)
                            .with_p5(pk_slots_in_idx.len() as u16),
                    );
                    jumps_next_row.push(seek_tbl);
                } else {
                    let rid_reg = prog.alloc_register();
                    prog.emit(Instruction::new(Opcode::Rowid, icur, rid_reg, 0));
                    let seek_tbl =
                        prog.emit(Instruction::new(Opcode::SeekRowid, tbl_cursor, 0, rid_reg));
                    jumps_next_row.push(seek_tbl);
                }
            }
            top
        }
        AccessPlan::RowidSeek { key_expr } => {
            let key_reg = prog.alloc_register();
            compile_expr(&mut prog, key_expr, None, functions, key_reg)?;
            let seek = prog.emit(Instruction::new(Opcode::SeekRowid, tbl_cursor, 0, key_reg));
            jumps_after_scan.push(seek);
            prog.current_addr()
        }
        AccessPlan::IndexSeek {
            index,
            prefix_exprs,
            is_covering,
        } => {
            let is_primary_without_rowid =
                tbl.without_rowid && index.origin == "pk" && index.root_pgno == tbl.root_pgno;

            if is_primary_without_rowid {
                let key_base = prog.alloc_registers(prefix_exprs.len());
                for (i, ke) in prefix_exprs.iter().enumerate() {
                    let r = key_base + i as i32;
                    compile_expr(&mut prog, ke, None, functions, r)?;
                    jumps_after_scan.push(prog.emit(Instruction::new(Opcode::JumpIfNull, r, 0, 0)));
                    let col_aff = index.columns[i]
                        .col_idx
                        .map_or(TypeAffinity::Blob, |ci| tbl.columns[ci].affinity);
                    prog.emit(
                        Instruction::new(Opcode::Affinity, r, 1, 0)
                            .with_p4(P4::Affinity(vec![col_aff])),
                    );
                }
                let seek_ge = prog.emit(
                    Instruction::new(Opcode::SeekIndexEqual, tbl_cursor, 0, key_base)
                        .with_p5(prefix_exprs.len() as u16),
                );
                jumps_after_scan.push(seek_ge);
                seek_advance_cursor = Some(tbl_cursor);
                prog.current_addr()
            } else {
                let mut pk_slots_in_idx = Vec::new();
                if tbl.without_rowid && !*is_covering {
                    for pk_col in &tbl.without_rowid_pk_cols {
                        let Some(slot) = index.without_rowid_pk_slot_in_index(pk_col) else {
                            return Ok(None);
                        };
                        pk_slots_in_idx.push(slot);
                    }
                }

                let icur = if let Some((_, cov_cur)) = covering_binding {
                    cov_cur
                } else {
                    let c = prog.alloc_cursor();
                    idx_cursor_opt = Some(c);
                    prog.emit(
                        Instruction::new(Opcode::OpenReadIndex, c, index.root_pgno as i32, 0)
                            .with_db(db_id)
                            .with_p4(P4::key_info(index.key_sort_orders()))
                            .with_comment(index.name.clone()),
                    );
                    c
                };
                seek_advance_cursor = Some(icur);
                let key_base = prog.alloc_registers(prefix_exprs.len());
                for (i, ke) in prefix_exprs.iter().enumerate() {
                    let r = key_base + i as i32;
                    compile_expr(&mut prog, ke, None, functions, r)?;
                    jumps_after_scan.push(prog.emit(Instruction::new(Opcode::JumpIfNull, r, 0, 0)));
                    let col_aff = index.columns[i]
                        .col_idx
                        .map_or(TypeAffinity::Blob, |ci| tbl.columns[ci].affinity);
                    prog.emit(
                        Instruction::new(Opcode::Affinity, r, 1, 0)
                            .with_p4(P4::Affinity(vec![col_aff])),
                    );
                }
                let seek_ge = prog.emit(
                    Instruction::new(Opcode::SeekIndexEqual, icur, 0, key_base)
                        .with_p5(prefix_exprs.len() as u16),
                );
                jumps_after_scan.push(seek_ge);

                let top = prog.current_addr();
                if !*is_covering {
                    if tbl.without_rowid {
                        let pk_base = prog.alloc_registers(pk_slots_in_idx.len());
                        for (k, &slot) in pk_slots_in_idx.iter().enumerate() {
                            prog.emit(Instruction::new(
                                Opcode::Column,
                                icur,
                                slot as i32,
                                pk_base + k as i32,
                            ));
                        }
                        let seek_tbl = prog.emit(
                            Instruction::new(Opcode::SeekIndexEqual, tbl_cursor, 0, pk_base)
                                .with_p5(pk_slots_in_idx.len() as u16),
                        );
                        jumps_next_row.push(seek_tbl);
                    } else {
                        let rid_reg = prog.alloc_register();
                        prog.emit(Instruction::new(Opcode::Rowid, icur, rid_reg, 0));
                        let seek_tbl =
                            prog.emit(Instruction::new(Opcode::SeekRowid, tbl_cursor, 0, rid_reg));
                        jumps_next_row.push(seek_tbl);
                    }
                }
                top
            }
        }
        AccessPlan::RowidRange { .. }
        | AccessPlan::RowidIn { .. }
        | AccessPlan::IndexRangeScan { .. }
        | AccessPlan::MultiIndexOr { .. } => unreachable!(),
    };

    // Evaluate full WHERE filter (also handles residual conjuncts after index/rowid seek!)
    let selection_consumed_by_rowid_seek = matches!(plan, AccessPlan::RowidSeek { .. })
        && selection.is_some_and(|w| {
            extract_table_col_eq(w, tbl, schema_name, alias)
                .is_some_and(|(cname, _)| is_rowid_or_ipk_name(tbl, &cname))
        });
    if let Some(w) = selection
        && !selection_consumed_by_rowid_seek
    {
        let cond_reg = prog.alloc_register();
        if compile_expr(&mut prog, w, Some(&binding), functions, cond_reg).is_err() {
            // If `WHERE` references a SELECT result-column alias, fall back to the relational engine
            return Ok(None);
        }
        jumps_next_row.push(prog.emit(Instruction::new(Opcode::JumpIfFalse, cond_reg, 0, 1)));
    }

    if let Some((s_cursor, ref sort_sources)) = sorter_setup {
        // Compute `proj_cols` first so `ORDER BY` terms matching result columns reuse them once!
        let total_cols = sort_sources.len() + expanded.len();
        let row_base = prog.alloc_registers(total_cols);
        for (j, (pe, _, _)) in expanded.iter().enumerate() {
            compile_expr(
                &mut prog,
                pe,
                Some(&binding),
                functions,
                row_base + (sort_sources.len() + j) as i32,
            )?;
        }
        for (i, src) in sort_sources.iter().enumerate() {
            match src {
                OrderBySource::ProjCol(pidx) => {
                    prog.emit(Instruction::new(
                        Opcode::Copy,
                        row_base + (sort_sources.len() + *pidx) as i32,
                        row_base + i as i32,
                        0,
                    ));
                }
                OrderBySource::Expr(se) => {
                    compile_expr(
                        &mut prog,
                        se,
                        Some(&binding),
                        functions,
                        row_base + i as i32,
                    )?;
                }
            }
        }
        prog.emit(Instruction::new(
            Opcode::SorterInsert,
            s_cursor,
            row_base,
            total_cols as i32,
        ));
    } else {
        // Only the natural row stream can give each projection its own step clock.
        // A constant date expression may have C's Once lifetime even in that stream.
        if db_id == DatabaseId::MAIN
            && !tbl.without_rowid
            && matches!(plan, AccessPlan::FullScan)
            && selection.is_none()
            && limit.is_none()
            && indexed_by.is_none()
            && tbl.columns.iter().all(|col| col.generated.is_none())
            && expanded.iter().try_fold(false, |has_date, (expr, _, _)| {
                Some(has_date | step_clock_projection(expr, functions)?)
            }) == Some(true)
        {
            prog.enable_step_clock();
        }
        // Streaming OFFSET / LIMIT check before ResultRow
        if let Some((rem_reg, off_reg_opt, one_reg, zero_reg)) = limit_regs {
            if let Some(off_reg) = off_reg_opt {
                let gt_r = prog.alloc_register();
                prog.emit(Instruction::new(Opcode::Gt, off_reg, zero_reg, gt_r));
                let skip_dec = prog.emit(Instruction::new(Opcode::JumpIfFalse, gt_r, 0, 1));
                prog.emit(Instruction::new(
                    Opcode::Subtract,
                    off_reg,
                    one_reg,
                    off_reg,
                ));
                jumps_next_row.push(prog.emit(goto_placeholder()));
                let after_off = prog.current_addr();
                prog.patch_p2(skip_dec, after_off);
            }
            // If rem_reg < 0, LIMIT is negative (= unlimited in SQLite!)
            let lt_r = prog.alloc_register();
            prog.emit(Instruction::new(Opcode::Lt, rem_reg, zero_reg, lt_r));
            let skip_lim = prog.emit(Instruction::new(Opcode::JumpIfTrue, lt_r, 0, 0));
            let le_r = prog.alloc_register();
            prog.emit(Instruction::new(Opcode::Le, rem_reg, zero_reg, le_r));
            jumps_after_scan.push(prog.emit(Instruction::new(Opcode::JumpIfTrue, le_r, 0, 0)));
            prog.emit(Instruction::new(
                Opcode::Subtract,
                rem_reg,
                one_reg,
                rem_reg,
            ));
            let after_lim = prog.current_addr();
            prog.patch_p2(skip_lim, after_lim);
        }

        let out_base = prog.alloc_registers(expanded.len());
        for (j, (pe, _, _)) in expanded.iter().enumerate() {
            compile_expr(
                &mut prog,
                pe,
                Some(&binding),
                functions,
                out_base + j as i32,
            )?;
        }
        prog.emit(
            Instruction::new(Opcode::ResultRow, out_base, expanded.len() as i32, 0).with_p5(1),
        );
    }

    // Advance loop (`Next` / `IndexMatchNext` / single-shot `RowidSeek`)
    let next_addr = prog.current_addr();
    for j in jumps_next_row {
        prog.patch_p2(j, next_addr);
    }

    match &plan {
        AccessPlan::FullScan => {
            prog.emit(Instruction::new(
                Opcode::Next,
                tbl_cursor,
                loop_top as i32,
                0,
            ));
        }
        AccessPlan::IndexFullScan { .. } => {
            let adv_cur = seek_advance_cursor.expect("index full scan cursor allocated");
            let step = if reverse_named_index { Opcode::Prev } else { Opcode::Next };
            prog.emit(Instruction::new(step, adv_cur, loop_top as i32, 0));
        }
        AccessPlan::RowidSeek { .. } => {
            // Single point lookup: falls straight through!
        }
        AccessPlan::IndexSeek { .. } => {
            // `WHERE_ONEROW` (every column of a UNIQUE index constrained by `==`): C's loop
            // has no OP_Next — the cursor stays on the one row it found.
            if !crate::dml_c::scan_info(&plan, &tbl, false).one_row {
                let adv_cur = seek_advance_cursor.expect("index seek cursor allocated");
                prog.emit(Instruction::new(
                    Opcode::IndexMatchNext,
                    adv_cur,
                    loop_top as i32,
                    0,
                ));
            }
        }
        AccessPlan::RowidRange { .. }
        | AccessPlan::RowidIn { .. }
        | AccessPlan::IndexRangeScan { .. }
        | AccessPlan::MultiIndexOr { .. } => unreachable!(),
    }

    let after_scan = prog.current_addr();
    for j in jumps_after_scan {
        prog.patch_p2(j, after_scan);
    }

    if let Some(icur) = idx_cursor_opt {
        prog.emit(Instruction::new(Opcode::Close, icur, 0, 0));
    }
    if covering_binding.is_none() {
        prog.emit(Instruction::new(Opcode::Close, tbl_cursor, 0, 0));
    }

    let can_attach_point_plan = !tbl.without_rowid
        && tbl.root_pgno > 0
        && covering_binding.is_none()
        && sorter_setup.is_none()
        && limit.is_none()
        && selection_consumed_by_rowid_seek
        && !prog.has_function_call();

    // Drain Sorter if ORDER BY was present
    if let Some((s_cursor, sort_exprs)) = sorter_setup {
        let mut jumps_done = Vec::new();
        let sort_ins = prog.emit(Instruction::new(Opcode::SorterSort, s_cursor, 0, 0));
        jumps_done.push(sort_ins);

        let drain_top = prog.current_addr();
        let mut jumps_sorter_next = Vec::new();

        if let Some((rem_reg, off_reg_opt, one_reg, zero_reg)) = limit_regs {
            if let Some(off_reg) = off_reg_opt {
                let gt_r = prog.alloc_register();
                prog.emit(Instruction::new(Opcode::Gt, off_reg, zero_reg, gt_r));
                let skip_dec = prog.emit(Instruction::new(Opcode::JumpIfFalse, gt_r, 0, 1));
                prog.emit(Instruction::new(
                    Opcode::Subtract,
                    off_reg,
                    one_reg,
                    off_reg,
                ));
                jumps_sorter_next.push(prog.emit(goto_placeholder()));
                let after_off = prog.current_addr();
                prog.patch_p2(skip_dec, after_off);
            }
            let lt_r = prog.alloc_register();
            prog.emit(Instruction::new(Opcode::Lt, rem_reg, zero_reg, lt_r));
            let skip_lim = prog.emit(Instruction::new(Opcode::JumpIfTrue, lt_r, 0, 0));
            let le_r = prog.alloc_register();
            prog.emit(Instruction::new(Opcode::Le, rem_reg, zero_reg, le_r));
            jumps_done.push(prog.emit(Instruction::new(Opcode::JumpIfTrue, le_r, 0, 0)));
            prog.emit(Instruction::new(
                Opcode::Subtract,
                rem_reg,
                one_reg,
                rem_reg,
            ));
            let after_lim = prog.current_addr();
            prog.patch_p2(skip_lim, after_lim);
        }

        let out_base = prog.alloc_registers(expanded.len());
        let key_cnt = sort_exprs.len();
        for j in 0..expanded.len() {
            prog.emit(Instruction::new(
                Opcode::SorterColumn,
                s_cursor,
                (key_cnt + j) as i32,
                out_base + j as i32,
            ));
        }
        prog.emit(
            Instruction::new(Opcode::ResultRow, out_base, expanded.len() as i32, 0).with_p5(1),
        );

        let s_next_addr = prog.current_addr();
        for j in jumps_sorter_next {
            prog.patch_p2(j, s_next_addr);
        }
        prog.emit(Instruction::new(
            Opcode::SorterNext,
            s_cursor,
            drain_top as i32,
            0,
        ));

        let done_addr = prog.current_addr();
        for j in jumps_done {
            prog.patch_p2(j, done_addr);
        }
        prog.emit(Instruction::new(Opcode::Close, s_cursor, 0, 0));
    }

    let halt_addr = prog.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
    if let Some(jump) = zero_limit_jump {
        prog.patch_p2(jump, halt_addr);
    }
    prog.patch_p2(init_addr, body_start);

    if can_attach_point_plan && let AccessPlan::RowidSeek { ref key_expr } = plan {
        let key_src = match key_expr {
            Expr::Bind(bp) => {
                let idx = match bp {
                    BindParam::Anonymous(i) | BindParam::Numbered(i) | BindParam::Named(_, i) => *i,
                };
                u16::try_from(idx)
                    .ok()
                    .filter(|&p| p >= 1)
                    .map(RowidKeySource::Param1Based)
            }
            Expr::Integer(v) => Some(RowidKeySource::ConstRowid(*v)),
            _ => None,
        };
        if let Some(key) = key_src {
            let mut proj_cols = Vec::with_capacity(expanded.len());
            let mut all_simple = true;
            for (pe, _, _) in &expanded {
                let Expr::Column(cref) = pe else {
                    all_simple = false;
                    break;
                };
                if !cref_matches_single_table(cref, tbl, schema_name, alias) {
                    all_simple = false;
                    break;
                }
                if let Some((col_idx, col_schema)) = tbl.find_column(&cref.column) {
                    if tbl.rowid_alias_col == Some(col_idx) {
                        proj_cols.push(PointProjCol::Rowid);
                    } else if col_schema.generated.is_some() {
                        all_simple = false;
                        break;
                    } else {
                        let phys_slot = tbl.physical_record_slot(col_idx);
                        let Ok(ci_u16) = u16::try_from(phys_slot) else {
                            all_simple = false;
                            break;
                        };
                        let default_val = match col_schema.default_p4_for_table(tbl.strict) {
                            P4::Int64(i) => Some(Value::Integer(i)),
                            P4::Real(r) => Some(Value::real(r)),
                            P4::Str(s) => Some(Value::Text(s)),
                            P4::Blob(b) => Some(Value::Blob(b)),
                            _ => None,
                        };
                        proj_cols.push(PointProjCol::Column {
                            col_idx: ci_u16,
                            default_val,
                        });
                    }
                } else if tbl.is_implicit_rowid_name(&cref.column) {
                    proj_cols.push(PointProjCol::Rowid);
                } else {
                    all_simple = false;
                    break;
                }
            }
            if all_simple {
                prog.set_rowid_point_select(Some(RowidPointSelectPlan {
                    db: db_id,
                    root_pgno: tbl.root_pgno,
                    key,
                    cols: proj_cols,
                }));
            }
        }
    }

    Ok(Some(prog))
}

fn goto_placeholder() -> Instruction {
    Instruction::new(Opcode::Goto, 0, 0, 0)
}

enum OrderBySource {
    ProjCol(usize),
    Expr(Expr),
}

fn is_table_rowid_column_expr(
    expr: &Expr,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
) -> bool {
    if tbl.without_rowid {
        return false;
    }
    let Expr::Column(cref) = expr else {
        return false;
    };
    if !cref_matches_single_table(cref, tbl, schema_name, alias) {
        return false;
    }
    tbl.is_implicit_rowid_name(&cref.column)
        || tbl
            .rowid_alias_col
            .is_some_and(|ipk| tbl.columns[ipk].name.eq_ignore_ascii_case(&cref.column))
}

fn is_exact_table_column_expr(
    expr: &Expr,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
    target_col_idx: usize,
) -> bool {
    let Expr::Column(cref) = expr else {
        return false;
    };
    if !cref_matches_single_table(cref, tbl, schema_name, alias) {
        return false;
    }
    tbl.columns
        .get(target_col_idx)
        .is_some_and(|c| c.name.eq_ignore_ascii_case(&cref.column))
}

fn resolve_order_by_source(
    ob_expr: &Expr,
    expanded: &[(Expr, String, Option<String>)],
    tbl: &TableSchema,
) -> Option<(OrderBySource, Expr)> {
    let mut inner = ob_expr;
    while let Expr::Collate { expr, .. } = inner {
        inner = expr;
    }
    // (sqlite3ExprIsInteger: a +N or -N term is a column number too; one out of range is the
    // engine's error to report)
    if let Some(ord) = crate::engine::strip_collate_and_unary_plus(inner) {
        if ord < 1 || (ord as usize) > expanded.len() {
            return None;
        }
        let idx = (ord as usize) - 1;
        return Some((OrderBySource::ProjCol(idx), expanded[idx].0.clone()));
    }
    if let Expr::Column(ColumnRef {
        schema: None,
        table: None,
        column,
        ..
    }) = inner
    {
        let in_tbl = tbl.find_column(column).is_some() || tbl.is_implicit_rowid_name(column);
        if let Some(idx) = crate::engine::order_by_result_column(ob_expr, expanded)
            && (expanded[idx].2.is_some() || !in_tbl)
        {
            return Some((OrderBySource::ProjCol(idx), expanded[idx].0.clone()));
        }
    }
    if let Some((idx, (proj_expr, _, _))) = expanded
        .iter()
        .enumerate()
        .find(|(_, (pe, _, _))| pe == inner)
    {
        return Some((OrderBySource::ProjCol(idx), proj_expr.clone()));
    }
    if expr_uses_select_alias(ob_expr, expanded, tbl) {
        return None;
    }
    Some((OrderBySource::Expr(ob_expr.clone()), ob_expr.clone()))
}

fn expr_has_unresolved_double_quoted_col(expr: &Expr, tbl: &TableSchema) -> bool {
    match expr {
        Expr::Column(cref) => {
            cref.double_quoted
                && cref.schema.is_none()
                && cref.table.is_none()
                && tbl.find_column(&cref.column).is_none()
                && !tbl.is_implicit_rowid_name(&cref.column)
        }
        Expr::Unary { expr: inner, .. }
        | Expr::Collate { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::Cast { expr: inner, .. } => expr_has_unresolved_double_quoted_col(inner, tbl),
        Expr::Binary { left, right, .. } => {
            expr_has_unresolved_double_quoted_col(left, tbl)
                || expr_has_unresolved_double_quoted_col(right, tbl)
        }
        Expr::Between {
            expr: e, low, high, ..
        } => {
            expr_has_unresolved_double_quoted_col(e, tbl)
                || expr_has_unresolved_double_quoted_col(low, tbl)
                || expr_has_unresolved_double_quoted_col(high, tbl)
        }
        Expr::InList { expr: e, list, .. } => {
            expr_has_unresolved_double_quoted_col(e, tbl)
                || list
                    .iter()
                    .any(|it| expr_has_unresolved_double_quoted_col(it, tbl))
        }
        Expr::Like {
            expr: e,
            pattern,
            escape,
            ..
        } => {
            expr_has_unresolved_double_quoted_col(e, tbl)
                || expr_has_unresolved_double_quoted_col(pattern, tbl)
                || escape
                    .as_deref()
                    .is_some_and(|esc| expr_has_unresolved_double_quoted_col(esc, tbl))
        }
        Expr::FunctionCall {
            args: FunctionArgs::Exprs(es),
            filter,
            ..
        } => {
            es.iter()
                .any(|a| expr_has_unresolved_double_quoted_col(a, tbl))
                || filter
                    .as_deref()
                    .is_some_and(|f| expr_has_unresolved_double_quoted_col(f, tbl))
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand
                .as_deref()
                .is_some_and(|op| expr_has_unresolved_double_quoted_col(op, tbl))
                || branches.iter().any(|(w, t)| {
                    expr_has_unresolved_double_quoted_col(w, tbl)
                        || expr_has_unresolved_double_quoted_col(t, tbl)
                })
                || else_expr
                    .as_deref()
                    .is_some_and(|el| expr_has_unresolved_double_quoted_col(el, tbl))
        }
        Expr::RowValue(elems) => elems
            .iter()
            .any(|el| expr_has_unresolved_double_quoted_col(el, tbl)),
        _ => false,
    }
}

fn expr_uses_select_alias(
    expr: &Expr,
    expanded: &[(Expr, String, Option<String>)],
    tbl: &TableSchema,
) -> bool {
    match expr {
        Expr::Column(ColumnRef {
            schema: None,
            table: None,
            column,
            ..
        }) => {
            let in_tbl = tbl.find_column(column).is_some() || tbl.is_implicit_rowid_name(column);
            !in_tbl
                && expanded.iter().any(|(_, label, alias)| {
                    alias
                        .as_ref()
                        .is_some_and(|a| a.eq_ignore_ascii_case(column))
                        || label.eq_ignore_ascii_case(column)
                })
        }
        Expr::Unary { expr: inner, .. }
        | Expr::Collate { expr: inner, .. }
        | Expr::Cast { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::InTable { expr: inner, .. } => expr_uses_select_alias(inner, expanded, tbl),
        Expr::Binary { left, right, .. } => {
            expr_uses_select_alias(left, expanded, tbl)
                || expr_uses_select_alias(right, expanded, tbl)
        }
        Expr::Between {
            expr: v, low, high, ..
        } => {
            expr_uses_select_alias(v, expanded, tbl)
                || expr_uses_select_alias(low, expanded, tbl)
                || expr_uses_select_alias(high, expanded, tbl)
        }
        Expr::InList { expr: v, list, .. } => {
            expr_uses_select_alias(v, expanded, tbl)
                || list
                    .iter()
                    .any(|e| expr_uses_select_alias(e, expanded, tbl))
        }
        Expr::Like {
            expr: v,
            pattern,
            escape,
            ..
        } => {
            expr_uses_select_alias(v, expanded, tbl)
                || expr_uses_select_alias(pattern, expanded, tbl)
                || escape
                    .as_ref()
                    .is_some_and(|e| expr_uses_select_alias(e, expanded, tbl))
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand
                .as_ref()
                .is_some_and(|e| expr_uses_select_alias(e, expanded, tbl))
                || branches.iter().any(|(w, t)| {
                    expr_uses_select_alias(w, expanded, tbl)
                        || expr_uses_select_alias(t, expanded, tbl)
                })
                || else_expr
                    .as_ref()
                    .is_some_and(|e| expr_uses_select_alias(e, expanded, tbl))
        }
        Expr::FunctionCall { args, filter, .. } => {
            let in_args = args.all_exprs().any(|e| expr_uses_select_alias(e, expanded, tbl));
            in_args
                || filter
                    .as_ref()
                    .is_some_and(|e| expr_uses_select_alias(e, expanded, tbl))
        }
        Expr::RowValue(elems) => elems
            .iter()
            .any(|e| expr_uses_select_alias(e, expanded, tbl)),
        _ => false,
    }
}

fn infer_expr_collation_name<'a>(expr: &'a Expr, tbl: &'a TableSchema) -> &'a str {
    match expr {
        Expr::Collate { collation, .. } => collation.as_str(),
        Expr::Column(cref) => tbl
            .find_column(&cref.column)
            .map_or("BINARY", |(_, c)| c.collation_name()),
        _ => "BINARY",
    }
}

// ============================================================================
// Expression -> VDBE Register Compiler (`sqlite3ExprCode`)
// ============================================================================

fn emit_case_equality(
    prog: &mut VdbeProgram,
    binding: Option<&TableBinding<'_>>,
    (left, lhs): (&Expr, i32),
    (right, rhs): (&Expr, i32),
    result: i32,
) {
    let table = binding.map(|binding| (binding.tbl, binding.schema_name));
    let alias = binding.and_then(|binding| binding.alias);
    let left_affinity = compiler_expr_affinity(left, table, alias);
    let right_affinity = compiler_expr_affinity(right, table, alias);
    let affinity = sqlite_compare_affinity(left_affinity, right_affinity);
    prog.emit(
        Instruction::new(Opcode::Eq, lhs, rhs, result)
            .with_p4(comparison_collation_p4(left, right, binding))
            .with_p5(u16::from(affinity_to_p5(affinity))),
    );
}

fn compile_expr(
    prog: &mut VdbeProgram,
    expr: &Expr,
    binding: Option<&TableBinding<'_>>,
    functions: &FunctionRegistry,
    dest: i32,
) -> Result<()> {
    if !matches!(expr, Expr::Column(_))
        && let Some(b) = binding
        && let Some((cov_idx, cov_cur)) = b.covering_index
        && let Some(slot) = index_slot_for_expr(cov_idx, expr, b.tbl, b.schema_name, b.alias)
    {
        prog.emit(Instruction::new(Opcode::Column, cov_cur, slot as i32, dest));
        return Ok(());
    }

    match expr {
        Expr::Null => {
            prog.emit(Instruction::new(Opcode::Null, 0, dest, 0));
        }
        Expr::Bool(b) => {
            prog.emit(Instruction::new(Opcode::Integer, i32::from(*b), dest, 0));
        }
        Expr::Integer(i) => {
            if let Ok(small) = i32::try_from(*i) {
                prog.emit(Instruction::new(Opcode::Integer, small, dest, 0));
            } else {
                prog.emit(Instruction::new(Opcode::Int64, 0, dest, 0).with_p4(P4::Int64(*i)));
            }
        }
        Expr::OversizedHex(raw) => {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("hex literal too big: {raw}"),
            ));
        }
        Expr::Float(f) => {
            prog.emit(Instruction::new(Opcode::Real, 0, dest, 0).with_p4(P4::Real(*f)));
        }
        Expr::String(s) => {
            prog.emit(Instruction::new(Opcode::String8, 0, dest, 0).with_p4(P4::Str(s.clone())));
        }
        Expr::Blob(b) => {
            prog.emit(Instruction::new(Opcode::Blob, 0, dest, 0).with_p4(P4::Blob(b.clone())));
        }
        Expr::CurrentTimeKw(kind) => {
            let fn_name = match kind {
                CurrentTimeKind::Date => "CURRENT_DATE",
                CurrentTimeKind::Time => "CURRENT_TIME",
                CurrentTimeKind::Timestamp => "CURRENT_TIMESTAMP",
            };
            prog.emit(
                Instruction::new(Opcode::Function, 0, 0, dest).with_p4(P4::Func {
                    name: fn_name.to_owned(),
                    argc: 0,
                }),
            );
        }
        Expr::Bind(bp) => {
            let idx = match bp {
                BindParam::Anonymous(i) | BindParam::Numbered(i) | BindParam::Named(_, i) => *i,
            };
            prog.emit(Instruction::new(Opcode::Variable, idx as i32, dest, 0));
        }
        Expr::Column(cref) => {
            let Some(b) = binding else {
                if cref.double_quoted && cref.schema.is_none() && cref.table.is_none() {
                    prog.emit(
                        Instruction::new(Opcode::String8, 0, dest, 0)
                            .with_p4(P4::Str(cref.column.clone())),
                    );
                    return Ok(());
                }
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("no such column: {}", cref.display_name()),
                ));
            };
            if !cref_matches_single_table(cref, b.tbl, b.schema_name, b.alias) {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("no such column: {}", cref.display_name()),
                ));
            }
            if let Some((cov_idx, cov_cur)) = b.covering_index {
                if let Some((col_idx, col_schema)) = b.tbl.find_column(&cref.column) {
                    if let Some(slot) = index_slot_for_table_col(cov_idx, b.tbl, col_idx) {
                        prog.emit(
                            Instruction::new(Opcode::Column, cov_cur, slot as i32, dest)
                                .with_p4(col_schema.default_p4_for_table(b.tbl.strict))
                                .with_comment(col_schema.name.clone()),
                        );
                        if col_schema.affinity == TypeAffinity::Real {
                            prog.emit(Instruction::new(Opcode::RealAffinity, dest, 0, 0));
                        }
                    } else if !b.tbl.without_rowid && b.tbl.rowid_alias_col == Some(col_idx) {
                        prog.emit(
                            Instruction::new(Opcode::Rowid, cov_cur, dest, 0)
                                .with_comment(col_schema.name.clone()),
                        );
                    } else if let Some((ref gen_expr, _)) = col_schema.generated {
                        compile_expr(prog, gen_expr, Some(b), functions, dest)?;
                    } else {
                        return Err(SqliteError::new(
                            ErrorCode::Error,
                            format!("no such column: {}", cref.display_name()),
                        ));
                    }
                } else if b.tbl.is_implicit_rowid_name(&cref.column) {
                    prog.emit(Instruction::new(Opcode::Rowid, cov_cur, dest, 0));
                } else {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        format!("no such column: {}", cref.display_name()),
                    ));
                }
            } else if let Some((col_idx, col_schema)) = b.tbl.find_column(&cref.column) {
                if b.tbl.rowid_alias_col == Some(col_idx) {
                    // C SQLite `insert.c:1361`: INTEGER PRIMARY KEY slot in record is NULL; read from B+Tree rowid!
                    prog.emit(
                        Instruction::new(Opcode::Rowid, b.cursor, dest, 0)
                            .with_comment(col_schema.name.clone()),
                    );
                } else if let Some((ref gen_expr, false)) = col_schema.generated {
                    compile_expr(prog, gen_expr, Some(b), functions, dest)?;
                } else {
                    let phys_slot = b.tbl.physical_record_slot(col_idx);
                    prog.emit(
                        Instruction::new(Opcode::Column, b.cursor, phys_slot as i32, dest)
                            .with_p4(col_schema.default_p4_for_table(b.tbl.strict))
                            .with_comment(col_schema.name.clone()),
                    );
                    if col_schema.affinity == TypeAffinity::Real {
                        prog.emit(Instruction::new(Opcode::RealAffinity, dest, 0, 0));
                    }
                }
            } else if b.tbl.is_implicit_rowid_name(&cref.column) {
                prog.emit(Instruction::new(Opcode::Rowid, b.cursor, dest, 0));
            } else {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("no such column: {}", cref.display_name()),
                ));
            }
        }
        Expr::Collate { expr: inner, .. } => {
            compile_expr(prog, inner, binding, functions, dest)?;
        }
        Expr::Unary { op, expr: inner } => match op {
            UnaryOp::Plus => {
                // Unary `+` is a no-op expression wrapper in SQLite (`+col` strips affinity)
                compile_expr(prog, inner, binding, functions, dest)?;
            }
            UnaryOp::Negate => {
                let tmp = prog.alloc_register();
                compile_expr(prog, inner, binding, functions, tmp)?;
                prog.emit(Instruction::new(Opcode::Negate, tmp, dest, 0));
            }
            UnaryOp::BitNot => {
                let tmp = prog.alloc_register();
                compile_expr(prog, inner, binding, functions, tmp)?;
                prog.emit(Instruction::new(Opcode::BitNot, tmp, dest, 0));
            }
            UnaryOp::Not => {
                let tmp = prog.alloc_register();
                compile_expr(prog, inner, binding, functions, tmp)?;
                prog.emit(Instruction::new(Opcode::Not, tmp, dest, 0));
            }
        },
        Expr::Binary { left, op, right } => {
            if matches!(op, BinaryOp::Is | BinaryOp::IsNot)
                && let Some(keyword) = truth_test_rhs(right)
            {
                let lowered = lowered_truth_test(left, *op == BinaryOp::IsNot, keyword);
                return compile_expr(prog, &lowered, binding, functions, dest);
            }
            if matches!(op, BinaryOp::JsonExtract | BinaryOp::JsonExtractText) {
                let fname = match op {
                    BinaryOp::JsonExtract => "->",
                    BinaryOp::JsonExtractText => "->>",
                    _ => unreachable!(),
                };
                functions.validate_call(fname, false, 2, false, false, false)?;
                let arg_base = prog.alloc_registers(2);
                compile_expr(prog, left, binding, functions, arg_base)?;
                compile_expr(prog, right, binding, functions, arg_base + 1)?;
                prog.emit(
                    Instruction::new(Opcode::Function, arg_base, 0, dest).with_p4(P4::Func {
                        name: fname.to_owned(),
                        argc: 2,
                    }),
                );
                return Ok(());
            }
            let lhs = prog.alloc_register();
            let rhs = prog.alloc_register();
            compile_expr(prog, left, binding, functions, lhs)?;
            compile_expr(prog, right, binding, functions, rhs)?;
            let vdbe_op = match op {
                BinaryOp::Concat => Opcode::Concat,
                BinaryOp::JsonExtract | BinaryOp::JsonExtractText => unreachable!(),
                BinaryOp::Multiply => Opcode::Multiply,
                BinaryOp::Divide => Opcode::Divide,
                BinaryOp::Remainder => Opcode::Remainder,
                BinaryOp::Add => Opcode::Add,
                BinaryOp::Subtract => Opcode::Subtract,
                BinaryOp::ShiftLeft => Opcode::ShiftLeft,
                BinaryOp::ShiftRight => Opcode::ShiftRight,
                BinaryOp::BitAnd => Opcode::BitAnd,
                BinaryOp::BitOr => Opcode::BitOr,
                BinaryOp::Lt => Opcode::Lt,
                BinaryOp::Le => Opcode::Le,
                BinaryOp::Gt => Opcode::Gt,
                BinaryOp::Ge => Opcode::Ge,
                BinaryOp::Eq => Opcode::Eq,
                BinaryOp::Ne => Opcode::Ne,
                BinaryOp::Is => Opcode::Is,
                BinaryOp::IsNot => Opcode::IsNot,
                BinaryOp::And => Opcode::And,
                BinaryOp::Or => Opcode::Or,
            };
            let mut ins = Instruction::new(vdbe_op, lhs, rhs, dest);
            if matches!(
                vdbe_op,
                Opcode::Eq
                    | Opcode::Ne
                    | Opcode::Lt
                    | Opcode::Le
                    | Opcode::Gt
                    | Opcode::Ge
                    | Opcode::Is
                    | Opcode::IsNot
            ) {
                ins = with_comparison_affinity_and_collation(ins, left, right, binding);
            }
            prog.emit(ins);
        }
        Expr::IsNull {
            expr: inner,
            negated,
        } => {
            let tmp = prog.alloc_register();
            compile_expr(prog, inner, binding, functions, tmp)?;
            let op = if *negated {
                Opcode::NotNull
            } else {
                Opcode::IsNull
            };
            prog.emit(Instruction::new(op, tmp, 0, dest));
        }
        Expr::Cast {
            expr: inner,
            type_name,
        } => {
            let tmp = prog.alloc_register();
            compile_expr(prog, inner, binding, functions, tmp)?;
            prog.emit(
                Instruction::new(Opcode::Cast, tmp, dest, 0).with_p4(P4::Str(type_name.clone())),
            );
        }
        Expr::Between {
            expr: val,
            low,
            high,
            negated,
        } => {
            // exprCodeBetween(): "x>=low AND x<=high" with x coded once into a register
            // (exprToRegister); both comparisons keep x's affinity and collation.
            let x = prog.alloc_register();
            compile_expr(prog, val, binding, functions, x)?;
            let compare = |prog: &mut VdbeProgram, op: Opcode, bound: &Expr| -> Result<i32> {
                let r = prog.alloc_register();
                compile_expr(prog, bound, binding, functions, r)?;
                let out = prog.alloc_register();
                prog.emit(with_comparison_affinity_and_collation(
                    Instruction::new(op, x, r, out), val, bound, binding,
                ));
                Ok(out)
            };
            let ge = compare(prog, Opcode::Ge, low)?;
            let le = compare(prog, Opcode::Le, high)?;
            if *negated {
                let both = prog.alloc_register();
                prog.emit(Instruction::new(Opcode::And, ge, le, both));
                prog.emit(Instruction::new(Opcode::Not, both, dest, 0));
            } else {
                prog.emit(Instruction::new(Opcode::And, ge, le, dest));
            }
        }
        Expr::InList {
            expr: lhs_e,
            list,
            negated,
        } => {
            if list.is_empty() {
                // `x IN ()` is always FALSE (0); `x NOT IN ()` is always TRUE (1) in SQLite!
                prog.emit(Instruction::new(
                    Opcode::Integer,
                    i32::from(*negated),
                    dest,
                    0,
                ));
            } else {
                if list.len() >= 2 {
                    let eph_cur = prog.alloc_cursor();
                    prog.emit(Instruction::new(Opcode::OpenEphemeral, eph_cur, 1, 0));
                }
                // The C parser rewrites a single constant with no outer COLLATE
                // into equality. Other lists obtain their collation from the LHS.
                let singleton_equality = list.len() == 1
                    && !matches!(lhs_e.as_ref(), Expr::RowValue(_))
                    && !matches!(&list[0], Expr::Collate { .. })
                    && expr_is_constant_at_prepare(&list[0], functions);
                let lhs_collation = (!singleton_equality)
                    .then(|| in_list_lhs_collation(lhs_e, binding));

                let mut disj: Option<Expr> = None;
                for item in list {
                    // Unary plus removes affinity but retains the value. Mask the
                    // RHS collation only when this is still an IN list.
                    let rhs = Expr::Unary {
                        op: UnaryOp::Plus,
                        expr: Box::new(item.clone()),
                    };
                    let rhs = match lhs_collation {
                        Some(collation) => Expr::Collate {
                            expr: Box::new(rhs),
                            collation: collation.to_owned(),
                        },
                        None => rhs,
                    };
                    let eq = Expr::Binary {
                        left: lhs_e.clone(),
                        op: BinaryOp::Eq,
                        right: Box::new(rhs),
                    };
                    disj = Some(match disj {
                        None => eq,
                        Some(acc) => Expr::Binary {
                            left: Box::new(acc),
                            op: BinaryOp::Or,
                            right: Box::new(eq),
                        },
                    });
                }
                let final_e = if *negated {
                    Expr::Unary {
                        op: UnaryOp::Not,
                        expr: Box::new(disj.unwrap()),
                    }
                } else {
                    disj.unwrap()
                };
                compile_expr(prog, &final_e, binding, functions, dest)?;
            }
        }
        Expr::Like {
            expr: txt_e,
            pattern,
            escape,
            op,
            negated,
        } => {
            let fname = match op {
                LikeOp::Like => "like",
                LikeOp::Glob => "glob",
                LikeOp::Regexp => "regexp",
                LikeOp::Match => "match",
            };
            let argc = if escape.is_some() { 3 } else { 2 };
            functions.validate_call(fname, false, argc, false, false, false)?;
            let arg_base = prog.alloc_registers(argc);
            // Note: SQLite's LIKE/GLOB/REGEXP/MATCH function takes `(pattern, string [, escape])`!
            compile_expr(prog, pattern, binding, functions, arg_base)?;
            compile_expr(prog, txt_e, binding, functions, arg_base + 1)?;
            if let Some(esc) = escape {
                compile_expr(prog, esc, binding, functions, arg_base + 2)?;
            }
            // REGEXP's function result is consumed directly unless SQL applies NOT.
            let needs_bool_norm = *op != LikeOp::Regexp
                && (*op == LikeOp::Match || functions.find_scalar(fname, argc).is_some());
            let res_reg = if *negated || needs_bool_norm {
                prog.alloc_register()
            } else {
                dest
            };
            prog.emit(
                Instruction::new(Opcode::Function, arg_base, 0, res_reg).with_p4(P4::Func {
                    name: fname.to_owned(),
                    argc,
                }),
            );
            if *negated {
                prog.emit(Instruction::new(Opcode::Not, res_reg, dest, 0));
            } else if needs_bool_norm {
                prog.emit(Instruction::new(Opcode::Not, res_reg, res_reg, 0));
                prog.emit(Instruction::new(Opcode::Not, res_reg, dest, 0));
            }
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            let row_base = if let Some(Expr::RowValue(members)) = operand.as_deref() {
                let mut registers = Vec::with_capacity(members.len());
                for member in members {
                    let register = prog.alloc_register();
                    compile_expr(prog, member, binding, functions, register)?;
                    registers.push(register);
                }
                Some((members, registers))
            } else {
                None
            };
            let op_reg = if row_base.is_none() && let Some(op_e) = operand {
                let r = prog.alloc_register();
                compile_expr(prog, op_e, binding, functions, r)?;
                Some(r)
            } else {
                None
            };

            let mut end_jumps = Vec::new();
            for (when_e, then_e) in branches {
                let mut next_when = Vec::new();
                if let Some((left, registers)) = &row_base {
                    let Expr::RowValue(right) = when_e else {
                        return Err(SqliteError::new(ErrorCode::Error, "row value misused"));
                    };
                    if left.len() != right.len() {
                        return Err(SqliteError::new(ErrorCode::Error, "row value misused"));
                    }
                    let mut comparisons = Vec::with_capacity(left.len());
                    for ((left, base), right) in left.iter().zip(registers).zip(right) {
                        let rhs = prog.alloc_register();
                        compile_expr(prog, right, binding, functions, rhs)?;
                        let result = prog.alloc_register();
                        emit_case_equality(prog, binding, (left, *base), (right, rhs), result);
                        // An unequal field ends this WHEN. A NULL comparison still
                        // evaluates the remaining fields, just as sqlite3ExprIfFalse does.
                        next_when.push(prog.emit(Instruction::new(Opcode::JumpIfFalse, result, 0, 0)));
                        comparisons.push(result);
                    }
                    for result in comparisons {
                        next_when.push(prog.emit(Instruction::new(Opcode::JumpIfNull, result, 0, 0)));
                    }
                } else {
                    let cond_reg = prog.alloc_register();
                    if let Some(base_r) = op_reg {
                        let w_reg = prog.alloc_register();
                        compile_expr(prog, when_e, binding, functions, w_reg)?;
                        let op_e = operand.as_ref().unwrap();
                        emit_case_equality(prog, binding, (op_e, base_r), (when_e, w_reg), cond_reg);
                    } else {
                        compile_expr(prog, when_e, binding, functions, cond_reg)?;
                    }
                    next_when.push(prog.emit(Instruction::new(Opcode::JumpIfFalse, cond_reg, 0, 1)));
                }
                compile_expr(prog, then_e, binding, functions, dest)?;
                end_jumps.push(prog.emit(goto_placeholder()));
                let next_branch = prog.current_addr();
                for jump in next_when {
                    prog.patch_p2(jump, next_branch);
                }
            }

            if let Some(el) = else_expr {
                compile_expr(prog, el, binding, functions, dest)?;
            } else {
                prog.emit(Instruction::new(Opcode::Null, 0, dest, 0));
            }
            let end_addr = prog.current_addr();
            for j in end_jumps {
                prog.patch_p2(j, end_addr);
            }
        }
        Expr::FunctionCall {
            name,
            distinct,
            args,
            filter,
            over,
        } => {
            if over.is_some() {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("misuse of window function {name}()"),
                ));
            }
            if !args.ordering().is_empty() {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("ORDER BY may not be used with non-aggregate {name}()"),
                ));
            }
            let star_args = matches!(args, FunctionArgs::Star);
            let expr_list = args.exprs().to_vec();
            functions.validate_call(
                name,
                star_args,
                expr_list.len(),
                *distinct,
                filter.is_some(),
                false,
            )?;
            if functions.uses_test_affinity(name) && let [arg] = expr_list.as_slice() {
                let affinity = compiler_expr_affinity(
                    arg,
                    binding.map(|b| (b.tbl, b.schema_name)),
                    binding.and_then(|b| b.alias),
                );
                let label = crate::engine::test_affinity_label(affinity);
                prog.emit(Instruction::new(Opcode::String8, 0, dest, 0).with_p4(P4::Str(label.to_owned())));
                return Ok(());
            }
            if !star_args
                && !*distinct
                && filter.is_none()
                && functions.find_scalar(name, expr_list.len()).is_none()
            {
                let upper = name.to_ascii_uppercase();
                match upper.as_str() {
                    "COALESCE" | "IFNULL" => {
                        compile_expr(prog, &expr_list[0], binding, functions, dest)?;
                        let mut end_jumps = Vec::with_capacity(expr_list.len().saturating_sub(1));
                        for arg in &expr_list[1..] {
                            end_jumps.push(prog.emit(Instruction::new(
                                Opcode::NotNull,
                                dest,
                                0,
                                0,
                            )));
                            compile_expr(prog, arg, binding, functions, dest)?;
                        }
                        let end_addr = prog.current_addr();
                        for j in end_jumps {
                            prog.patch_p2(j, end_addr);
                        }
                        return Ok(());
                    }
                    "IIF" | "IF" => {
                        let mut branches = Vec::with_capacity(expr_list.len() / 2);
                        let mut idx = 0;
                        while idx + 1 < expr_list.len() {
                            branches.push((expr_list[idx].clone(), expr_list[idx + 1].clone()));
                            idx += 2;
                        }
                        let else_expr = if idx < expr_list.len() {
                            Some(Box::new(expr_list[idx].clone()))
                        } else {
                            None
                        };
                        let case_expr = Expr::Case {
                            operand: None,
                            branches,
                            else_expr,
                        };
                        return compile_expr(prog, &case_expr, binding, functions, dest);
                    }
                    "NULLIF" if expr_list.len() == 2 => {
                        compile_expr(prog, &expr_list[0], binding, functions, dest)?;
                        let r1 = prog.alloc_register();
                        compile_expr(prog, &expr_list[1], binding, functions, r1)?;
                        let eq_r = prog.alloc_register();
                        prog.emit(
                            Instruction::new(Opcode::Eq, dest, r1, eq_r)
                                .with_p4(comparison_collation_p4(&expr_list[0], &expr_list[1], binding)),
                        );
                        let skip_null =
                            prog.emit(Instruction::new(Opcode::JumpIfFalse, eq_r, 0, 1));
                        prog.emit(Instruction::new(Opcode::Null, 0, dest, 0));
                        let end_addr = prog.current_addr();
                        prog.patch_p2(skip_null, end_addr);
                        return Ok(());
                    }
                    "MIN" | "MAX" if expr_list.len() >= 2 => {
                        let first_custom = expr_list
                            .iter()
                            .find_map(|a| resolve_custom_binary_collation(a, &Expr::Null, binding));
                        let first_builtin = expr_list
                            .iter()
                            .map(|a| resolve_binary_collation(a, &Expr::Null, binding))
                            .find(|c| *c != Collation::Binary)
                            .unwrap_or(Collation::Binary);
                        if first_custom.is_some() || first_builtin != Collation::Binary {
                            let is_max = upper == "MAX";
                            let cmp_op = if is_max { Opcode::Gt } else { Opcode::Lt };
                            compile_expr(prog, &expr_list[0], binding, functions, dest)?;
                            let mut null_jumps = Vec::with_capacity(expr_list.len());
                            null_jumps.push(prog.emit(Instruction::new(
                                Opcode::IsNull,
                                dest,
                                0,
                                0,
                            )));
                            let cand_reg = prog.alloc_register();
                            let cmp_reg = prog.alloc_register();
                            for arg in &expr_list[1..] {
                                compile_expr(prog, arg, binding, functions, cand_reg)?;
                                null_jumps.push(prog.emit(Instruction::new(
                                    Opcode::IsNull,
                                    cand_reg,
                                    0,
                                    0,
                                )));
                                let mut ins = Instruction::new(cmp_op, cand_reg, dest, cmp_reg);
                                if let Some(ref cname) = first_custom {
                                    ins = ins.with_p4(P4::Str(cname.clone()));
                                } else {
                                    ins = ins.with_p4(P4::Collation(first_builtin));
                                }
                                prog.emit(ins);
                                let skip_copy =
                                    prog.emit(Instruction::new(Opcode::JumpIfFalse, cmp_reg, 0, 1));
                                prog.emit(Instruction::new(Opcode::Move, cand_reg, dest, 0));
                                let after_copy = prog.current_addr();
                                prog.patch_p2(skip_copy, after_copy);
                            }
                            let done_jump = prog.emit(goto_placeholder());
                            let null_addr = prog.current_addr();
                            for j in null_jumps {
                                prog.patch_p2(j, null_addr);
                            }
                            prog.emit(Instruction::new(Opcode::Null, 0, dest, 0));
                            let end_addr = prog.current_addr();
                            prog.patch_p2(done_jump, end_addr);
                            return Ok(());
                        }
                    }
                    _ => {}
                }
            }
            let arg_base = prog.alloc_registers(expr_list.len().max(1));
            for (i, a) in expr_list.iter().enumerate() {
                compile_expr(prog, a, binding, functions, arg_base + i as i32)?;
            }
            let mut call = Instruction::new(Opcode::Function, arg_base, 0, dest).with_p4(P4::Func {
                name: name.clone(),
                argc: expr_list.len(),
            });
            if functions.scalar_uses_auxiliary_data(name, expr_list.len()) {
                let mut constant_mask = 0;
                for (index, arg) in expr_list.iter().take(u32::BITS as usize).enumerate() {
                    if expr_is_constant_at_prepare(arg, functions) {
                        constant_mask |= 1 << index;
                    }
                }
                call = call.with_function_auxiliary_data(constant_mask);
            }
            // (sqlite3ExprIsConstant + okConstFactor: C computes a deterministic application
            // function of constants once, before the loops)
            if functions
                .find_scalar(name, expr_list.len())
                .is_some_and(|def| def.flags.contains(sqliters_types::FunctionFlags::DETERMINISTIC))
                && expr_list.iter().all(|a| expr_is_constant_at_prepare(a, functions))
            {
                call = call.with_function_once();
            }
            prog.emit(call);
        }
        Expr::Raise { .. } => {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "RAISE() may only be used within a trigger-program",
            ));
        }
        Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::InTable { .. }
        | Expr::RowValue(_) => {
            return Err(SqliteError::misuse(
                "subquery must be evaluated by relational engine",
            ));
        }
    }
    Ok(())
}

/// P4 (collation) and P5 (affinity) of a comparison of `left` with `right`.
fn with_comparison_affinity_and_collation(
    ins: Instruction,
    left: &Expr,
    right: &Expr,
    binding: Option<&TableBinding<'_>>,
) -> Instruction {
    let l_aff = compiler_expr_affinity(
        left,
        binding.map(|b| (b.tbl, b.schema_name)),
        binding.and_then(|b| b.alias),
    );
    let r_aff = compiler_expr_affinity(
        right,
        binding.map(|b| (b.tbl, b.schema_name)),
        binding.and_then(|b| b.alias),
    );
    let comp_aff = sqlite_compare_affinity(l_aff, r_aff);
    let left = skip_unary_plus_for_collation(left);
    let right = skip_unary_plus_for_collation(right);
    ins.with_p4(comparison_collation_p4(left, right, binding))
        .with_p5(u16::from(affinity_to_p5(comp_aff)))
}

// Both the singleton rewrite in parse.y and OP_Function's mask use sqlite3ExprIsConstant.
fn expr_is_constant_at_prepare(expr: &Expr, functions: &FunctionRegistry) -> bool {
    let mut is_constant = true;
    let host = crate::cgen::FunctionHost(functions);
    let mut parse = None;
    let mut constant_function = |name: &str, argc: usize| {
        let parse = parse.get_or_insert_with(|| {
            sqliters_codegen::Parse::new(sqliters_codegen::Db::new(&host), "")
        });
        sqlite3_find_function(parse, name, argc as i32, 0).is_some_and(|def| {
            !is_aggregate_def(&def)
                && def.func_flags & (SQLITE_FUNC_CONSTANT | SQLITE_FUNC_SLOCHNG) != 0
        })
    };

    walk_expr(expr, &mut |node| {
        is_constant = is_constant && match node {
            Expr::Column(_)
            | Expr::Subquery(_)
            | Expr::Exists { .. }
            | Expr::InSubquery { .. }
            | Expr::InTable { .. }
            | Expr::Raise { .. } => false,
            Expr::FunctionCall { name, args, filter, over, .. } => {
                filter.is_none() && over.is_none() && match args {
                    FunctionArgs::Exprs(args) => constant_function(name, args.len()),
                    FunctionArgs::Star | FunctionArgs::Ordered { .. } => false,
                }
            }
            Expr::Like { op, escape, .. } => {
                let name = match op {
                    LikeOp::Like => "like",
                    LikeOp::Glob => "glob",
                    LikeOp::Regexp => "regexp",
                    LikeOp::Match => "match",
                };
                constant_function(name, 2 + usize::from(escape.is_some()))
            }
            Expr::CurrentTimeKw(kind) => {
                let name = match kind {
                    CurrentTimeKind::Date => "current_date",
                    CurrentTimeKind::Time => "current_time",
                    CurrentTimeKind::Timestamp => "current_timestamp",
                };
                constant_function(name, 0)
            }
            _ => true,
        };
        Walk::Shallow
    });
    is_constant
}

fn in_list_lhs_collation<'a>(expr: &'a Expr, binding: Option<&TableBinding<'a>>) -> &'a str {
    if let Some(name) = first_explicit_collate_in_expr(expr) {
        return name;
    }
    let mut expr = skip_unary_plus_for_collation(expr);
    while let Expr::Cast { expr: inner, .. } = expr {
        expr = skip_unary_plus_for_collation(inner);
    }
    binding.map_or("BINARY", |b| infer_expr_collation_name(expr, b.tbl))
}

fn comparison_collation_p4(
    left: &Expr,
    right: &Expr,
    binding: Option<&TableBinding<'_>>,
) -> P4 {
    if let Some(name) = first_explicit_collate_in_expr(left)
        .or_else(|| first_explicit_collate_in_expr(right))
    {
        return Collation::from_name(name)
            .map_or_else(|| P4::Str(name.to_owned()), P4::Collation);
    }
    if let Some(name) = resolve_custom_binary_collation(left, right, binding) {
        P4::Str(name)
    } else {
        P4::Collation(resolve_binary_collation(left, right, binding))
    }
}

fn resolve_custom_binary_collation(
    left: &Expr,
    right: &Expr,
    binding: Option<&TableBinding<'_>>,
) -> Option<String> {
    if let Expr::Collate { collation, .. } = left {
        return if Collation::from_name(collation).is_none() {
            Some(collation.clone())
        } else {
            None
        };
    }
    if let Expr::Collate { collation, .. } = right {
        return if Collation::from_name(collation).is_none() {
            Some(collation.clone())
        } else {
            None
        };
    }
    if let Some(b) = binding {
        if let Expr::Column(cref) = left
            && let Some((_, c)) = b.tbl.find_column(&cref.column)
            && let Some(ref cname) = c.custom_collation
        {
            return Some(cname.clone());
        }
        if let Expr::Column(cref) = right
            && let Some((_, c)) = b.tbl.find_column(&cref.column)
            && let Some(ref cname) = c.custom_collation
        {
            return Some(cname.clone());
        }
    }
    None
}

fn resolve_binary_collation(
    left: &Expr,
    right: &Expr,
    binding: Option<&TableBinding<'_>>,
) -> Collation {
    if let Expr::Collate { collation, .. } = left {
        return Collation::from_name(collation).unwrap_or_default();
    }
    if let Expr::Collate { collation, .. } = right {
        return Collation::from_name(collation).unwrap_or_default();
    }
    if let Some(b) = binding {
        if let Expr::Column(cref) = left
            && let Some((_, c)) = b.tbl.find_column(&cref.column)
        {
            return c.collation;
        }
        if let Expr::Column(cref) = right
            && let Some((_, c)) = b.tbl.find_column(&cref.column)
        {
            return c.collation;
        }
    }
    Collation::Binary
}

pub const fn index_affinity_ok(comp_aff: TypeAffinity, idx_aff: TypeAffinity) -> bool {
    match comp_aff {
        TypeAffinity::Blob => true,
        TypeAffinity::Text => matches!(idx_aff, TypeAffinity::Text),
        TypeAffinity::Numeric | TypeAffinity::Integer | TypeAffinity::Real => matches!(
            idx_aff,
            TypeAffinity::Numeric | TypeAffinity::Integer | TypeAffinity::Real
        ),
    }
}

fn compiler_expr_affinity(
    expr: &Expr,
    tbl_and_schema: Option<(&TableSchema, &str)>,
    alias: Option<&str>,
) -> Option<TypeAffinity> {
    match expr {
        Expr::Collate { expr: inner, .. } => compiler_expr_affinity(inner, tbl_and_schema, alias),
        Expr::Cast { type_name, .. } => Some(TypeAffinity::from_declared_type(type_name)),
        Expr::Column(cref) => {
            let (t, schema_name) = tbl_and_schema?;
            if !cref_matches_single_table(cref, t, schema_name, alias) {
                return None;
            }
            if let Some((_, c)) = t.find_column(&cref.column) {
                Some(c.affinity)
            } else if t.is_implicit_rowid_name(&cref.column) {
                Some(TypeAffinity::Integer)
            } else {
                None
            }
        }
        _ => None,
    }
}

// ============================================================================
// `EXPLAIN` & `EXPLAIN QUERY PLAN` Disassembly Support
// ============================================================================

/// Generates a representative [`VdbeProgram`] for `EXPLAIN <stmt>`.
pub fn compile_for_explain(stmt: &Stmt, schema: &Schema) -> Result<VdbeProgram> {
    compile_for_explain_with_functions(stmt, schema, &FunctionRegistry::default())
}

fn is_pure_count_star_projection(projection: &[ResultColumn]) -> bool {
    if projection.len() != 1 {
        return false;
    }
    match &projection[0] {
        ResultColumn::Expr {
            expr:
                Expr::FunctionCall {
                    name,
                    distinct: false,
                    args,
                    filter: None,
                    over: None,
                },
            ..
        } if name.eq_ignore_ascii_case("count") => match args {
            FunctionArgs::Star => true,
            FunctionArgs::Exprs(es) => es.is_empty(),
            FunctionArgs::Ordered { .. } => false,
        },
        _ => false,
    }
}

fn is_unfiltered_base_table_count_star<F>(sel: &SelectStmt, resolve_table: F) -> bool
where
    F: Fn(&QualifiedName) -> bool,
{
    if !sel.body.compounds.is_empty() {
        return false;
    }
    let SelectCore::Select {
        distinct: false,
        projection,
        from: Some(fc),
        selection: None,
        group_by,
        having: None,
        windows,
    } = &sel.body.head
    else {
        return false;
    };
    if !group_by.is_empty() || !windows.is_empty() || !fc.joins.is_empty() {
        return false;
    }
    if !is_pure_count_star_projection(projection) {
        return false;
    }
    let TableOrSubquery::Table {
        name,
        table_args: None,
        ..
    } = &fc.head
    else {
        return false;
    };
    if name.schema.is_none()
        && sel
            .ctes
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(&name.name))
    {
        return false;
    }
    resolve_table(name)
}

fn expr_contains_multi_in_list(expr: &Expr) -> bool {
    match expr {
        Expr::InList { list, .. } => {
            list.len() >= 2 || list.iter().any(expr_contains_multi_in_list)
        }
        Expr::Unary { expr: e, .. }
        | Expr::Collate { expr: e, .. }
        | Expr::IsNull { expr: e, .. }
        | Expr::Cast { expr: e, .. } => expr_contains_multi_in_list(e),
        Expr::Binary { left, right, .. } => {
            expr_contains_multi_in_list(left) || expr_contains_multi_in_list(right)
        }
        Expr::Between {
            expr: e, low, high, ..
        } => {
            expr_contains_multi_in_list(e)
                || expr_contains_multi_in_list(low)
                || expr_contains_multi_in_list(high)
        }
        Expr::Like {
            expr: e,
            pattern,
            escape,
            ..
        } => {
            expr_contains_multi_in_list(e)
                || expr_contains_multi_in_list(pattern)
                || escape.as_deref().is_some_and(expr_contains_multi_in_list)
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_contains_multi_in_list)
                || branches
                    .iter()
                    .any(|(w, t)| expr_contains_multi_in_list(w) || expr_contains_multi_in_list(t))
                || else_expr
                    .as_deref()
                    .is_some_and(expr_contains_multi_in_list)
        }
        Expr::FunctionCall {
            args: FunctionArgs::Exprs(es),
            filter,
            ..
        } => {
            es.iter().any(expr_contains_multi_in_list)
                || filter.as_deref().is_some_and(expr_contains_multi_in_list)
        }
        Expr::RowValue(es) => es.iter().any(expr_contains_multi_in_list),
        _ => false,
    }
}

fn select_contains_multi_in_list(sel: &SelectStmt) -> bool {
    if let SelectCore::Select {
        projection,
        selection,
        having,
        ..
    } = &sel.body.head
    {
        if projection.iter().any(
            |rc| matches!(rc, ResultColumn::Expr { expr, .. } if expr_contains_multi_in_list(expr)),
        ) {
            return true;
        }
        if selection.as_ref().is_some_and(expr_contains_multi_in_list) {
            return true;
        }
        if having.as_ref().is_some_and(expr_contains_multi_in_list) {
            return true;
        }
    }
    false
}

/// Generates a representative [`VdbeProgram`] for `EXPLAIN <stmt>` using connection `functions`.
pub fn compile_for_explain_with_functions(
    stmt: &Stmt,
    schema: &Schema,
    functions: &FunctionRegistry,
) -> Result<VdbeProgram> {
    match stmt {
        Stmt::Select(sel) => {
            if let Some(prog) = try_compile_select_with_functions(sel, schema, functions)? {
                return Ok(prog);
            }
            let is_cnt = is_unfiltered_base_table_count_star(sel, |qn| {
                schema.find_table(&qn.name).is_some()
            });
            let mut prog = VdbeProgram::new();
            prog.emit(Instruction::new(Opcode::Init, 0, 1, 0));
            prog.emit(Instruction::new(Opcode::Transaction, 0, 0, 0));
            if is_cnt {
                prog.emit(Instruction::new(Opcode::OpenRead, 0, 2, 0).with_comment("Count"));
            } else {
                prog.emit(
                    Instruction::new(Opcode::OpenEphemeral, 0, 0, 0)
                        .with_comment("relational query"),
                );
            }
            prog.emit(Instruction::new(Opcode::ResultRow, 1, 1, 0));
            prog.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
            Ok(prog)
        }
        Stmt::Insert(ins) => {
            let tbl = find_table_qualified_main(&ins.table, schema)?;
            compile_insert_explain_table(&tbl, DatabaseId::MAIN, schema, None, ins, functions)
        }
        Stmt::Update(upd) => {
            let tbl = find_table_qualified_main(&upd.table, schema)?;
            compile_update_explain_table(&tbl, DatabaseId::MAIN)
        }
        Stmt::Delete(del) => {
            let tbl = find_table_qualified_main(&del.table, schema)?;
            compile_delete_explain_table(&tbl, DatabaseId::MAIN)
        }
        _ => {
            let mut prog = VdbeProgram::new();
            prog.emit(Instruction::new(Opcode::Init, 0, 1, 0));
            prog.emit(Instruction::new(Opcode::Transaction, 0, 1, 0));
            prog.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
            Ok(prog)
        }
    }
}

/// Multi-database variant of [`compile_for_explain_with_functions`].
pub fn compile_for_explain_in_db_set(
    stmt: &Stmt,
    db_set: &DatabaseSet,
    functions: &FunctionRegistry,
) -> Result<VdbeProgram> {
    match stmt {
        Stmt::Select(sel) => {
            if let Some(prog) = try_compile_select_in_db_set(sel, db_set, functions)? {
                return Ok(prog);
            }
            let is_cnt = is_unfiltered_base_table_count_star(sel, |qn| {
                matches!(
                    db_set.find_relation_in_set(qn),
                    Ok(Some((_, ResolvedRelation::Table(_))))
                )
            });
            let mut prog = VdbeProgram::new();
            prog.emit(Instruction::new(Opcode::Init, 0, 1, 0));
            prog.emit(Instruction::new(Opcode::Transaction, 0, 0, 0));
            if is_cnt {
                prog.emit(Instruction::new(Opcode::OpenRead, 0, 2, 0).with_comment("Count"));
            } else if select_contains_multi_in_list(sel)
                || select_needs_ephemeral_in_db_set(sel, &[], db_set, 0)
            {
                let comment = if select_uses_seek_scan_in_db_set(sel, db_set) {
                    "SeekScan"
                } else {
                    "relational query"
                };
                prog.emit(Instruction::new(Opcode::OpenEphemeral, 0, 0, 0).with_comment(comment));
                if select_has_repeated_from_table_in_db_set(sel) {
                    prog.emit(
                        Instruction::new(Opcode::OpenEphemeral, 1, 0, 0)
                            .with_p4(P4::Str("OpenDup".to_owned()))
                            .with_comment("OpenDup"),
                    );
                }
            } else {
                prog.emit(Instruction::new(Opcode::OpenRead, 0, 2, 0).with_comment("flattened"));
            }
            prog.emit(Instruction::new(Opcode::ResultRow, 1, 1, 0));
            prog.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
            Ok(prog)
        }
        Stmt::Insert(ins) => match db_set.find_relation_in_set(&ins.table)? {
            Some((db_id, ResolvedRelation::Table(tbl))) => {
                let slot_schema = &db_set.slot(db_id).expect("resolved slot exists").schema;
                let mut prog = compile_insert_explain_table(
                    &tbl,
                    db_id,
                    slot_schema,
                    Some(db_set),
                    ins,
                    functions,
                )?;
                append_matching_triggers_for_explain(
                    &mut prog,
                    db_set,
                    db_id,
                    &tbl.name,
                    false,
                    TriggerEventKind::Insert,
                    None,
                );
                Ok(prog)
            }
            Some((db_id, ResolvedRelation::View(v))) => {
                let mut prog = VdbeProgram::new();
                prog.emit(Instruction::new(Opcode::Init, 0, 1, 0));
                prog.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
                append_matching_triggers_for_explain(
                    &mut prog,
                    db_set,
                    db_id,
                    &v.name,
                    true,
                    TriggerEventKind::Insert,
                    None,
                );
                Ok(prog)
            }
            None => Err(SqliteError::new(
                ErrorCode::Error,
                format!("no such table: {}", ins.table.display_name()),
            )),
        },
        Stmt::Update(upd) => match db_set.find_relation_in_set(&upd.table)? {
            Some((db_id, ResolvedRelation::Table(tbl))) => {
                let mut prog = compile_update_explain_table(&tbl, db_id)?;
                let mod_cols = resolve_update_explain_modified_cols(Some(&tbl), &upd.assignments);
                let mod_refs: Vec<&str> = mod_cols.iter().map(String::as_str).collect();
                append_matching_triggers_for_explain(
                    &mut prog,
                    db_set,
                    db_id,
                    &tbl.name,
                    false,
                    TriggerEventKind::Update,
                    Some(&mod_refs),
                );
                Ok(prog)
            }
            Some((db_id, ResolvedRelation::View(v))) => {
                let mut prog = VdbeProgram::new();
                prog.emit(Instruction::new(Opcode::Init, 0, 1, 0));
                prog.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
                let mod_cols = resolve_update_explain_modified_cols(None, &upd.assignments);
                let mod_refs: Vec<&str> = mod_cols.iter().map(String::as_str).collect();
                append_matching_triggers_for_explain(
                    &mut prog,
                    db_set,
                    db_id,
                    &v.name,
                    true,
                    TriggerEventKind::Update,
                    Some(&mod_refs),
                );
                Ok(prog)
            }
            None => Err(SqliteError::new(
                ErrorCode::Error,
                format!("no such table: {}", upd.table.display_name()),
            )),
        },
        Stmt::Delete(del) => match db_set.find_relation_in_set(&del.table)? {
            Some((db_id, ResolvedRelation::Table(tbl))) => {
                let mut prog = compile_delete_explain_table(&tbl, db_id)?;
                append_matching_triggers_for_explain(
                    &mut prog,
                    db_set,
                    db_id,
                    &tbl.name,
                    false,
                    TriggerEventKind::Delete,
                    None,
                );
                Ok(prog)
            }
            Some((db_id, ResolvedRelation::View(v))) => {
                let mut prog = VdbeProgram::new();
                prog.emit(Instruction::new(Opcode::Init, 0, 1, 0));
                prog.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
                append_matching_triggers_for_explain(
                    &mut prog,
                    db_set,
                    db_id,
                    &v.name,
                    true,
                    TriggerEventKind::Delete,
                    None,
                );
                Ok(prog)
            }
            None => Err(SqliteError::new(
                ErrorCode::Error,
                format!("no such table: {}", del.table.display_name()),
            )),
        },
        _ => {
            let mut prog = VdbeProgram::new();
            prog.emit(Instruction::new(Opcode::Init, 0, 1, 0));
            prog.emit(Instruction::new(Opcode::Transaction, 0, 1, 0));
            prog.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
            Ok(prog)
        }
    }
}

fn find_table_qualified_main(name: &QualifiedName, schema: &Schema) -> Result<TableSchema> {
    if let Some(s) = &name.schema
        && !s.eq_ignore_ascii_case("main")
    {
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("no such table: {}", name.display_name()),
        ));
    }
    if name.schema.is_some() && Schema::is_temp_schema_table_name(&name.name) {
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("no such table: {}", name.display_name()),
        ));
    }
    schema.find_table(&name.name).ok_or_else(|| {
        SqliteError::new(
            ErrorCode::Error,
            format!("no such table: {}", name.display_name()),
        )
    })
}

fn compile_insert_explain_table(
    tbl: &TableSchema,
    db_id: DatabaseId,
    schema: &Schema,
    db_set: Option<&DatabaseSet>,
    ins: &InsertStmt,
    functions: &FunctionRegistry,
) -> Result<VdbeProgram> {
    let mut prog = VdbeProgram::new();
    prog.read_only = false;
    prog.emit(Instruction::new(Opcode::Init, 0, 1, 0));
    prog.emit(Instruction::new(Opcode::Transaction, db_id.index() as i32, 1, 0).with_db(db_id));
    let tcur = prog.alloc_cursor();
    prog.emit(
        Instruction::new(
            Opcode::OpenWrite,
            tcur,
            tbl.root_pgno as i32,
            tbl.columns.len() as i32,
        )
        .with_db(db_id)
        .with_comment(tbl.name.clone()),
    );
    let indexes = schema.indexes_for_table(&tbl.name);
    let mut icurs = Vec::new();
    for idx in &indexes {
        let ic = prog.alloc_cursor();
        prog.emit(
            Instruction::new(Opcode::OpenWriteIndex, ic, idx.root_pgno as i32, 0)
                .with_db(db_id)
                .with_p4(P4::key_info(idx.key_sort_orders()))
                .with_comment(idx.name.clone()),
        );
        icurs.push((ic, idx));
    }

    let rid_reg = prog.alloc_register();
    let col_base = prog.alloc_registers(tbl.columns.len());
    let rec_reg = prog.alloc_register();

    if let InsertSource::Values(rows) = &ins.source
        && ins.upsert_clauses.is_empty()
    {
        for row in rows {
            prog.emit(Instruction::new(Opcode::NewRowid, tcur, rid_reg, 0));
            for (i, expr) in row.iter().take(tbl.columns.len()).enumerate() {
                if tbl.rowid_alias_col == Some(i) {
                    if compile_expr(&mut prog, expr, None, functions, rid_reg).is_err() {
                        prog.emit(Instruction::new(Opcode::Null, 0, rid_reg, 0));
                    }
                    prog.emit(Instruction::new(Opcode::Null, 0, col_base + i as i32, 0));
                } else {
                    let dst = col_base + i as i32;
                    if compile_expr(&mut prog, expr, None, functions, dst).is_err() {
                        prog.emit(Instruction::new(Opcode::Null, 0, dst, 0));
                    }
                }
            }
            let affs: Vec<_> = tbl.columns.iter().map(|c| c.affinity).collect();
            prog.emit(
                Instruction::new(Opcode::Affinity, col_base, tbl.columns.len() as i32, 0)
                    .with_p4(P4::Affinity(affs)),
            );
            prog.emit(Instruction::new(
                Opcode::MakeRecord,
                col_base,
                tbl.columns.len() as i32,
                rec_reg,
            ));
            for (ic, idx) in &icurs {
                let idx_rec = prog.alloc_register();
                prog.emit(Instruction::new(
                    Opcode::MakeRecord,
                    col_base,
                    (idx.columns.len() + 1) as i32,
                    idx_rec,
                ));
                prog.emit(
                    Instruction::new(Opcode::IdxInsert, *ic, idx_rec, 0)
                        .with_p5(u16::from(idx.unique)),
                );
            }
            prog.emit(Instruction::new(Opcode::Insert, tcur, rec_reg, rid_reg).with_p5(0x03));
        }
    } else {
        let uses_ephemeral = match (&ins.source, db_set) {
            (InsertSource::Select(sel), Some(ds)) => {
                insert_select_reads_target(sel, &ins.ctes, db_id, &tbl.name, ds, 0)
            }
            _ => false,
        };
        if uses_ephemeral {
            let ecur = prog.alloc_cursor();
            prog.emit(Instruction::new(
                Opcode::OpenEphemeral,
                ecur,
                tbl.columns.len() as i32,
                0,
            ));
        }
        prog.emit(Instruction::new(Opcode::NewRowid, tcur, rid_reg, 0));
        prog.emit(Instruction::new(
            Opcode::MakeRecord,
            col_base,
            tbl.columns.len() as i32,
            rec_reg,
        ));
        prog.emit(Instruction::new(Opcode::Insert, tcur, rec_reg, rid_reg).with_p5(0x03));
    }

    for (ic, _) in icurs {
        prog.emit(Instruction::new(Opcode::Close, ic, 0, 0));
    }
    prog.emit(Instruction::new(Opcode::Close, tcur, 0, 0));
    prog.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
    Ok(prog)
}

fn cte_names_shadow(ctes: &[CommonTableExpr], qn: &QualifiedName) -> bool {
    qn.schema.is_none() && ctes.iter().any(|c| c.name.eq_ignore_ascii_case(&qn.name))
}

fn select_core_blocks_flattening(core: &SelectCore) -> bool {
    match core {
        SelectCore::Values(_) => true,
        SelectCore::Select {
            distinct,
            group_by,
            having,
            projection,
            windows,
            ..
        } => {
            *distinct
                || !group_by.is_empty()
                || having.is_some()
                || !windows.is_empty()
                || projection.iter().any(|rc| {
                    matches!(rc, ResultColumn::Expr { expr, .. } if expr_has_agg_for_explain(expr) || expr_contains_window(expr))
                })
        }
    }
}

fn expr_has_agg_for_explain(expr: &Expr) -> bool {
    match expr {
        Expr::FunctionCall { name, args, .. } => {
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "count" | "sum" | "total" | "avg" | "min" | "max" | "group_concat" | "string_agg"
            ) && (matches!(args, FunctionArgs::Star)
                || matches!(args, FunctionArgs::Exprs(es) if es.len() <= 2 && !(name.eq_ignore_ascii_case("min") || name.eq_ignore_ascii_case("max")) || matches!(args, FunctionArgs::Exprs(es2) if es2.len() == 1)))
            {
                return true;
            }
            args.all_exprs().any(expr_has_agg_for_explain)
        }
        Expr::Unary { expr: e, .. }
        | Expr::Collate { expr: e, .. }
        | Expr::Cast { expr: e, .. } => expr_has_agg_for_explain(e),
        Expr::Binary { left, right, .. } => {
            expr_has_agg_for_explain(left) || expr_has_agg_for_explain(right)
        }
        _ => false,
    }
}

fn in_table_reuses_index(
    qn: &QualifiedName,
    ctes: &[CommonTableExpr],
    db_set: &DatabaseSet,
) -> bool {
    if cte_names_shadow(ctes, qn) {
        return false;
    }
    let Ok(Some((db_id, tbl))) = db_set.find_table_in_set(qn) else {
        return false;
    };
    if tbl.columns.len() != 1 {
        return false;
    }
    if tbl.rowid_alias_col == Some(0) || tbl.columns[0].is_primary_key || tbl.columns[0].is_unique {
        return true;
    }
    db_set.slot(db_id).is_some_and(|sl| {
        sl.schema.indexes_for_table(&tbl.name).iter().any(|idx| {
            idx.where_clause.is_none()
                && idx
                    .columns
                    .first()
                    .is_some_and(|ic| ic.name.eq_ignore_ascii_case(&tbl.columns[0].name))
        })
    })
}

fn expr_needs_ephemeral_in_db_set(
    expr: &Expr,
    ctes: &[CommonTableExpr],
    db_set: &DatabaseSet,
    depth: usize,
) -> bool {
    if depth > 32 {
        return false;
    }
    match expr {
        Expr::InTable {
            expr: lhs, table, ..
        } => {
            expr_needs_ephemeral_in_db_set(lhs, ctes, db_set, depth + 1)
                || !in_table_reuses_index(table, ctes, db_set)
        }
        Expr::InSubquery {
            expr: lhs,
            subquery,
            ..
        } => {
            expr_needs_ephemeral_in_db_set(lhs, ctes, db_set, depth + 1)
                || !in_subquery_reuses_index(subquery, ctes, db_set)
        }
        Expr::InList {
            expr: lhs, list, ..
        } => {
            expr_needs_ephemeral_in_db_set(lhs, ctes, db_set, depth + 1)
                || list
                    .iter()
                    .any(|e| expr_needs_ephemeral_in_db_set(e, ctes, db_set, depth + 1))
        }
        Expr::Subquery(sub) | Expr::Exists { subquery: sub, .. } => {
            select_needs_ephemeral_in_db_set(sub, ctes, db_set, depth + 1)
        }
        Expr::Unary { expr: e, .. }
        | Expr::Collate { expr: e, .. }
        | Expr::Cast { expr: e, .. }
        | Expr::IsNull { expr: e, .. } => {
            expr_needs_ephemeral_in_db_set(e, ctes, db_set, depth + 1)
        }
        Expr::Binary { left, right, .. } => {
            expr_needs_ephemeral_in_db_set(left, ctes, db_set, depth + 1)
                || expr_needs_ephemeral_in_db_set(right, ctes, db_set, depth + 1)
        }
        Expr::Between {
            expr: e, low, high, ..
        } => {
            expr_needs_ephemeral_in_db_set(e, ctes, db_set, depth + 1)
                || expr_needs_ephemeral_in_db_set(low, ctes, db_set, depth + 1)
                || expr_needs_ephemeral_in_db_set(high, ctes, db_set, depth + 1)
        }
        Expr::Like {
            expr: e,
            pattern,
            escape,
            ..
        } => {
            expr_needs_ephemeral_in_db_set(e, ctes, db_set, depth + 1)
                || expr_needs_ephemeral_in_db_set(pattern, ctes, db_set, depth + 1)
                || escape
                    .as_deref()
                    .is_some_and(|esc| expr_needs_ephemeral_in_db_set(esc, ctes, db_set, depth + 1))
        }
        Expr::FunctionCall {
            args, filter, over, ..
        } => {
            if over.is_some() {
                return true;
            }
            let args_ephem = args.all_exprs().any(|e| expr_needs_ephemeral_in_db_set(e, ctes, db_set, depth + 1));
            args_ephem
                || filter
                    .as_deref()
                    .is_some_and(|f| expr_needs_ephemeral_in_db_set(f, ctes, db_set, depth + 1))
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand
                .as_deref()
                .is_some_and(|o| expr_needs_ephemeral_in_db_set(o, ctes, db_set, depth + 1))
                || branches.iter().any(|(w, t)| {
                    expr_needs_ephemeral_in_db_set(w, ctes, db_set, depth + 1)
                        || expr_needs_ephemeral_in_db_set(t, ctes, db_set, depth + 1)
                })
                || else_expr
                    .as_deref()
                    .is_some_and(|el| expr_needs_ephemeral_in_db_set(el, ctes, db_set, depth + 1))
        }
        Expr::RowValue(es) => es
            .iter()
            .any(|e| expr_needs_ephemeral_in_db_set(e, ctes, db_set, depth + 1)),
        _ => false,
    }
}

fn select_uses_seek_scan_in_db_set(sel: &SelectStmt, db_set: &DatabaseSet) -> bool {
    let SelectCore::Select {
        from: Some(fc),
        selection: Some(w),
        ..
    } = &sel.body.head
    else {
        return false;
    };
    if !select_contains_multi_in_list(sel) || !expr_contains_between(w) {
        return false;
    }
    let TableOrSubquery::Table { name, .. } = &fc.head else {
        return false;
    };
    let Ok(Some((db_id, tbl))) = db_set.find_table_in_set(name) else {
        return false;
    };
    db_set.slot(db_id).is_some_and(|sl| {
        sl.schema
            .indexes_for_table(&tbl.name)
            .iter()
            .any(|idx| idx.stat1.as_ref().is_some_and(|s| s.has_stat1))
    })
}

fn select_has_repeated_from_table_in_db_set(sel: &SelectStmt) -> bool {
    let SelectCore::Select { from: Some(fc), .. } = &sel.body.head else {
        return false;
    };
    if fc.joins.is_empty() {
        return false;
    }
    let mut names: Vec<String> = Vec::with_capacity(1 + fc.joins.len());
    if let TableOrSubquery::Table { name, .. } = &fc.head {
        names.push(name.name.to_ascii_lowercase());
    }
    for j in &fc.joins {
        if let TableOrSubquery::Table { name, .. } = &j.right {
            let lower = name.name.to_ascii_lowercase();
            if names.contains(&lower) {
                return true;
            }
            names.push(lower);
        }
    }
    false
}

fn expr_contains_between(expr: &Expr) -> bool {
    match expr {
        Expr::Between { .. } => true,
        Expr::Binary { left, right, .. } => {
            expr_contains_between(left) || expr_contains_between(right)
        }
        Expr::Unary { expr: inner, .. }
        | Expr::Collate { expr: inner, .. }
        | Expr::Cast { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. } => expr_contains_between(inner),
        _ => false,
    }
}

fn in_subquery_reuses_index(
    sub: &SelectStmt,
    ctes: &[CommonTableExpr],
    db_set: &DatabaseSet,
) -> bool {
    if !sub.ctes.is_empty() || !sub.body.compounds.is_empty() || sub.limit.is_some() {
        return false;
    }
    let SelectCore::Select {
        distinct: _,
        projection,
        from: Some(fc),
        selection: None,
        group_by,
        having: None,
        windows,
    } = &sub.body.head
    else {
        return false;
    };
    if !group_by.is_empty() || !windows.is_empty() || !fc.joins.is_empty() || projection.len() != 1
    {
        return false;
    }
    let TableOrSubquery::Table { name, .. } = &fc.head else {
        return false;
    };
    if cte_names_shadow(ctes, name) {
        return false;
    }
    let Ok(Some((db_id, tbl))) = db_set.find_table_in_set(name) else {
        return false;
    };
    let ResultColumn::Expr {
        expr: Expr::Column(cref),
        ..
    } = &projection[0]
    else {
        return false;
    };
    if tbl.is_implicit_rowid_name(&cref.column) {
        return !tbl.without_rowid;
    }
    let Some((col_idx, col)) = tbl.find_column(&cref.column) else {
        return false;
    };
    if tbl.rowid_alias_col == Some(col_idx) || col.is_primary_key || col.is_unique {
        return true;
    }
    db_set.slot(db_id).is_some_and(|sl| {
        sl.schema.indexes_for_table(&tbl.name).iter().any(|idx| {
            idx.where_clause.is_none()
                && idx
                    .columns
                    .first()
                    .is_some_and(|ic| ic.name.eq_ignore_ascii_case(&col.name))
        })
    })
}

fn select_needs_ephemeral_in_db_set(
    sel: &SelectStmt,
    outer_ctes: &[CommonTableExpr],
    db_set: &DatabaseSet,
    depth: usize,
) -> bool {
    if depth > 32 {
        return false;
    }
    let mut ctes = outer_ctes.to_vec();
    ctes.extend(sel.ctes.iter().cloned());
    for cte in &sel.ctes {
        if cte.materialized == Some(true)
            || !cte.query.body.compounds.is_empty()
            || select_needs_ephemeral_in_db_set(&cte.query, &ctes, db_set, depth + 1)
        {
            return true;
        }
    }
    if sel
        .body
        .compounds
        .iter()
        .any(|(op, _)| *op != CompoundOp::UnionAll)
    {
        return true;
    }
    if select_core_needs_ephemeral(&sel.body.head, &ctes, db_set, depth) {
        return true;
    }
    for (_, core) in &sel.body.compounds {
        if select_core_needs_ephemeral(core, &ctes, db_set, depth) {
            return true;
        }
    }
    sel.order_by
        .iter()
        .any(|ob| expr_needs_ephemeral_in_db_set(&ob.expr, &ctes, db_set, depth + 1))
}

fn select_core_needs_ephemeral(
    core: &SelectCore,
    ctes: &[CommonTableExpr],
    db_set: &DatabaseSet,
    depth: usize,
) -> bool {
    let SelectCore::Select {
        distinct,
        projection,
        from,
        selection,
        group_by,
        having,
        windows,
    } = core
    else {
        return false;
    };
    if *distinct || !windows.is_empty() {
        return true;
    }
    if projection.iter().any(|rc| {
        matches!(rc, ResultColumn::Expr { expr, .. } if expr_needs_ephemeral_in_db_set(expr, ctes, db_set, depth + 1))
    }) {
        return true;
    }
    if selection
        .as_ref()
        .is_some_and(|w| expr_needs_ephemeral_in_db_set(w, ctes, db_set, depth + 1))
    {
        return true;
    }
    if group_by
        .iter()
        .any(|g| expr_needs_ephemeral_in_db_set(g, ctes, db_set, depth + 1))
    {
        return true;
    }
    if having
        .as_ref()
        .is_some_and(|h| expr_needs_ephemeral_in_db_set(h, ctes, db_set, depth + 1))
    {
        return true;
    }
    let Some(fc) = from else {
        return false;
    };
    let outer_has_joins = !fc.joins.is_empty();
    let outer_blocks_limit_flatten = outer_has_joins || selection.is_some() || !group_by.is_empty();
    if tos_needs_ephemeral_in_from(
        &fc.head,
        outer_has_joins,
        outer_blocks_limit_flatten,
        ctes,
        db_set,
        depth,
    ) {
        return true;
    }
    for j in &fc.joins {
        if tos_needs_ephemeral_in_from(&j.right, true, true, ctes, db_set, depth) {
            return true;
        }
        if let Some(JoinConstraint::On(ref on_e)) = j.constraint
            && expr_needs_ephemeral_in_db_set(on_e, ctes, db_set, depth + 1)
        {
            return true;
        }
    }
    false
}

fn tos_needs_ephemeral_in_from(
    tos: &TableOrSubquery,
    outer_has_joins: bool,
    outer_blocks_limit_flatten: bool,
    ctes: &[CommonTableExpr],
    db_set: &DatabaseSet,
    depth: usize,
) -> bool {
    match tos {
        TableOrSubquery::Subquery { query, .. } => {
            (outer_has_joins && !query.body.compounds.is_empty())
                || (outer_blocks_limit_flatten && query.limit.is_some())
                || select_core_blocks_flattening(&query.body.head)
                || query
                    .body
                    .compounds
                    .iter()
                    .any(|(_, arm)| select_core_blocks_flattening(arm))
                || select_needs_ephemeral_in_db_set(query, ctes, db_set, depth + 1)
        }
        TableOrSubquery::Table { name, .. } => {
            if cte_names_shadow(ctes, name) {
                return false;
            }
            if db_set.resolve_catalog_table(name).ok().flatten().is_none()
                && let Some((_, view)) = db_set.find_view_in_set(name)
            {
                return (outer_has_joins && !view.select.body.compounds.is_empty())
                    || (outer_blocks_limit_flatten && view.select.limit.is_some())
                    || select_core_blocks_flattening(&view.select.body.head)
                    || view
                        .select
                        .body
                        .compounds
                        .iter()
                        .any(|(_, arm)| select_core_blocks_flattening(arm))
                    || select_needs_ephemeral_in_db_set(&view.select, &[], db_set, depth + 1);
            }
            false
        }
        TableOrSubquery::TableFunction { args, .. } => args
            .iter()
            .any(|a| expr_needs_ephemeral_in_db_set(a, ctes, db_set, depth + 1)),
    }
}

fn insert_select_reads_target(
    sel: &SelectStmt,
    outer_ctes: &[CommonTableExpr],
    target_db_id: DatabaseId,
    target_tbl_name: &str,
    db_set: &DatabaseSet,
    depth: usize,
) -> bool {
    if depth > 32 {
        return true;
    }
    let mut ctes = outer_ctes.to_vec();
    ctes.extend(sel.ctes.iter().cloned());
    for cte in &sel.ctes {
        if insert_select_reads_target(
            &cte.query,
            &ctes,
            target_db_id,
            target_tbl_name,
            db_set,
            depth + 1,
        ) {
            return true;
        }
    }
    if select_core_reads_target(
        &sel.body.head,
        &ctes,
        target_db_id,
        target_tbl_name,
        db_set,
        depth,
    ) {
        return true;
    }
    for (_, core) in &sel.body.compounds {
        if select_core_reads_target(core, &ctes, target_db_id, target_tbl_name, db_set, depth) {
            return true;
        }
    }
    if sel.order_by.iter().any(|ob| {
        expr_reads_target(
            &ob.expr,
            &ctes,
            target_db_id,
            target_tbl_name,
            db_set,
            depth + 1,
        )
    }) {
        return true;
    }
    if let Some(ref lim) = sel.limit {
        if expr_reads_target(
            &lim.limit,
            &ctes,
            target_db_id,
            target_tbl_name,
            db_set,
            depth + 1,
        ) {
            return true;
        }
        if lim.offset.as_ref().is_some_and(|off| {
            expr_reads_target(off, &ctes, target_db_id, target_tbl_name, db_set, depth + 1)
        }) {
            return true;
        }
    }
    false
}

fn select_core_reads_target(
    core: &SelectCore,
    ctes: &[CommonTableExpr],
    target_db_id: DatabaseId,
    target_tbl_name: &str,
    db_set: &DatabaseSet,
    depth: usize,
) -> bool {
    match core {
        SelectCore::Values(rows) => rows.iter().any(|r| {
            r.iter().any(|e| {
                expr_reads_target(e, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
            })
        }),
        SelectCore::Select {
            projection,
            from,
            selection,
            group_by,
            having,
            windows,
            ..
        } => {
            if projection.iter().any(|rc| {
                matches!(rc, ResultColumn::Expr { expr, .. } if expr_reads_target(expr, ctes, target_db_id, target_tbl_name, db_set, depth + 1))
            }) {
                return true;
            }
            if selection.as_ref().is_some_and(|w| {
                expr_reads_target(w, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
            }) {
                return true;
            }
            if group_by.iter().any(|g| {
                expr_reads_target(g, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
            }) {
                return true;
            }
            if having.as_ref().is_some_and(|h| {
                expr_reads_target(h, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
            }) {
                return true;
            }
            if windows.iter().any(|(_, ws)| {
                window_spec_reads_target(ws, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
            }) {
                return true;
            }
            let Some(fc) = from else {
                return false;
            };
            if tos_reads_target(&fc.head, ctes, target_db_id, target_tbl_name, db_set, depth) {
                return true;
            }
            for j in &fc.joins {
                if tos_reads_target(&j.right, ctes, target_db_id, target_tbl_name, db_set, depth) {
                    return true;
                }
                if let Some(JoinConstraint::On(ref on_e)) = j.constraint
                    && expr_reads_target(
                        on_e,
                        ctes,
                        target_db_id,
                        target_tbl_name,
                        db_set,
                        depth + 1,
                    )
                {
                    return true;
                }
            }
            false
        }
    }
}

fn tos_reads_target(
    tos: &TableOrSubquery,
    ctes: &[CommonTableExpr],
    target_db_id: DatabaseId,
    target_tbl_name: &str,
    db_set: &DatabaseSet,
    depth: usize,
) -> bool {
    match tos {
        TableOrSubquery::Subquery { query, .. } => insert_select_reads_target(
            query,
            ctes,
            target_db_id,
            target_tbl_name,
            db_set,
            depth + 1,
        ),
        TableOrSubquery::Table { name, .. } => {
            if cte_names_shadow(ctes, name) {
                return false;
            }
            if let Ok(Some((db_id, tbl))) = db_set.find_table_in_set(name) {
                return db_id == target_db_id && tbl.name.eq_ignore_ascii_case(target_tbl_name);
            }
            if let Some((_, view)) = db_set.find_view_in_set(name) {
                return insert_select_reads_target(
                    &view.select,
                    &[],
                    target_db_id,
                    target_tbl_name,
                    db_set,
                    depth + 1,
                );
            }
            false
        }
        TableOrSubquery::TableFunction { args, .. } => args
            .iter()
            .any(|a| expr_reads_target(a, ctes, target_db_id, target_tbl_name, db_set, depth + 1)),
    }
}

fn expr_reads_target(
    expr: &Expr,
    ctes: &[CommonTableExpr],
    target_db_id: DatabaseId,
    target_tbl_name: &str,
    db_set: &DatabaseSet,
    depth: usize,
) -> bool {
    if depth > 32 {
        return true;
    }
    match expr {
        Expr::InTable {
            expr: lhs, table, ..
        } => {
            if expr_reads_target(lhs, ctes, target_db_id, target_tbl_name, db_set, depth + 1) {
                return true;
            }
            tos_reads_target(
                &TableOrSubquery::Table {
                    name: table.clone(),
                    table_args: None,
                    alias: None,
                    indexed_by: None,
                },
                ctes,
                target_db_id,
                target_tbl_name,
                db_set,
                depth + 1,
            )
        }
        Expr::InSubquery {
            expr: lhs,
            subquery,
            ..
        } => {
            expr_reads_target(lhs, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
                || insert_select_reads_target(
                    subquery,
                    ctes,
                    target_db_id,
                    target_tbl_name,
                    db_set,
                    depth + 1,
                )
        }
        Expr::Subquery(sub) | Expr::Exists { subquery: sub, .. } => {
            insert_select_reads_target(sub, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
        }
        Expr::InList {
            expr: lhs, list, ..
        } => {
            expr_reads_target(lhs, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
                || list.iter().any(|e| {
                    expr_reads_target(e, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
                })
        }
        Expr::Unary { expr: e, .. }
        | Expr::Collate { expr: e, .. }
        | Expr::Cast { expr: e, .. }
        | Expr::IsNull { expr: e, .. } => {
            expr_reads_target(e, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
        }
        Expr::Binary { left, right, .. } => {
            expr_reads_target(left, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
                || expr_reads_target(
                    right,
                    ctes,
                    target_db_id,
                    target_tbl_name,
                    db_set,
                    depth + 1,
                )
        }
        Expr::Between {
            expr: e, low, high, ..
        } => {
            expr_reads_target(e, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
                || expr_reads_target(low, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
                || expr_reads_target(high, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
        }
        Expr::Like {
            expr: e,
            pattern,
            escape,
            ..
        } => {
            expr_reads_target(e, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
                || expr_reads_target(
                    pattern,
                    ctes,
                    target_db_id,
                    target_tbl_name,
                    db_set,
                    depth + 1,
                )
                || escape.as_deref().is_some_and(|esc| {
                    expr_reads_target(esc, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
                })
        }
        Expr::FunctionCall {
            args, filter, over, ..
        } => {
            let args_r = args.all_exprs().any(|e| {
                expr_reads_target(e, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
            });
            args_r
                || filter.as_deref().is_some_and(|f| {
                    expr_reads_target(f, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
                })
                || matches!(over, Some(WindowRef::Spec(ws)) if window_spec_reads_target(ws, ctes, target_db_id, target_tbl_name, db_set, depth + 1))
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(|o| {
                expr_reads_target(o, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
            }) || branches.iter().any(|(w, t)| {
                expr_reads_target(w, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
                    || expr_reads_target(t, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
            }) || else_expr.as_deref().is_some_and(|el| {
                expr_reads_target(el, ctes, target_db_id, target_tbl_name, db_set, depth + 1)
            })
        }
        Expr::RowValue(es) => es
            .iter()
            .any(|e| expr_reads_target(e, ctes, target_db_id, target_tbl_name, db_set, depth + 1)),
        _ => false,
    }
}

fn compile_update_explain_table(tbl: &TableSchema, db_id: DatabaseId) -> Result<VdbeProgram> {
    let mut prog = VdbeProgram::new();
    prog.read_only = false;
    prog.emit(Instruction::new(Opcode::Init, 0, 1, 0));
    prog.emit(Instruction::new(Opcode::Transaction, db_id.index() as i32, 1, 0).with_db(db_id));
    let tcur = prog.alloc_cursor();
    prog.emit(
        Instruction::new(
            Opcode::OpenWrite,
            tcur,
            tbl.root_pgno as i32,
            tbl.columns.len() as i32,
        )
        .with_db(db_id)
        .with_comment(tbl.name.clone()),
    );
    let rew = prog.emit(Instruction::new(Opcode::Rewind, tcur, 0, 0));
    let rid = prog.alloc_register();
    prog.emit(Instruction::new(Opcode::Rowid, tcur, rid, 0));
    let rec = prog.alloc_register();
    prog.emit(Instruction::new(
        Opcode::MakeRecord,
        rid,
        tbl.columns.len() as i32,
        rec,
    ));
    prog.emit(Instruction::new(Opcode::Insert, tcur, rec, rid).with_p5(0x02));
    prog.emit(Instruction::new(Opcode::Next, tcur, (rew + 1) as i32, 0));
    let end = prog.current_addr();
    prog.patch_p2(rew, end);
    prog.emit(Instruction::new(Opcode::Close, tcur, 0, 0));
    prog.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
    Ok(prog)
}

fn compile_delete_explain_table(tbl: &TableSchema, db_id: DatabaseId) -> Result<VdbeProgram> {
    let mut prog = VdbeProgram::new();
    prog.read_only = false;
    prog.emit(Instruction::new(Opcode::Init, 0, 1, 0));
    prog.emit(Instruction::new(Opcode::Transaction, db_id.index() as i32, 1, 0).with_db(db_id));
    let tcur = prog.alloc_cursor();
    prog.emit(
        Instruction::new(
            Opcode::OpenWrite,
            tcur,
            tbl.root_pgno as i32,
            tbl.columns.len() as i32,
        )
        .with_db(db_id)
        .with_comment(tbl.name.clone()),
    );
    let rew = prog.emit(Instruction::new(Opcode::Rewind, tcur, 0, 0));
    prog.emit(Instruction::new(Opcode::Delete, tcur, 0, 0).with_p5(0x02));
    prog.emit(Instruction::new(Opcode::Next, tcur, (rew + 1) as i32, 0));
    let end = prog.current_addr();
    prog.patch_p2(rew, end);
    prog.emit(Instruction::new(Opcode::Close, tcur, 0, 0));
    prog.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
    Ok(prog)
}

fn resolve_update_explain_modified_cols(
    tbl_opt: Option<&TableSchema>,
    assigns: &[SetAssignment],
) -> Vec<String> {
    let mut out = Vec::new();
    let push_col = |raw: &str, out: &mut Vec<String>| {
        if let Some(tbl) = tbl_opt {
            if let Some(col) = tbl
                .columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(raw))
            {
                out.push(col.name.clone());
            } else if !tbl.without_rowid
                && matches!(
                    raw.to_ascii_lowercase().as_str(),
                    "rowid" | "_rowid_" | "oid"
                )
                && let Some(ipk) = tbl.rowid_alias_col
            {
                out.push(tbl.columns[ipk].name.clone());
            }
        } else {
            out.push(raw.to_owned());
        }
    };
    for sa in assigns {
        for c in &sa.columns {
            push_col(c, &mut out);
        }
    }
    out
}

fn append_matching_triggers_for_explain(
    prog: &mut VdbeProgram,
    db_set: &DatabaseSet,
    db_id: DatabaseId,
    target_name: &str,
    is_view: bool,
    event_kind: TriggerEventKind,
    mod_cols: Option<&[&str]>,
) {
    let timings: &[TriggerTiming] = if is_view {
        &[TriggerTiming::InsteadOf]
    } else {
        &[TriggerTiming::Before, TriggerTiming::After]
    };
    for &timing in timings {
        let matched = db_set.matching_triggers(db_id, target_name, timing, event_kind, mod_cols);
        for (_, _, trig) in matched {
            prog.emit(
                Instruction::new(Opcode::Init, 0, 1, 0)
                    .with_p4(P4::Str(format!("-- TRIGGER {}", trig.name))),
            );
            if let Some(ref w) = trig.when_clause {
                emit_explain_expr_literals(prog, w);
            }
            for step in &trig.body {
                match step {
                    TriggerStep::Select(sel) => emit_explain_select_literals(prog, sel),
                    TriggerStep::Insert(ins) => {
                        for cte in &ins.ctes {
                            emit_explain_select_literals(prog, &cte.query);
                        }
                        match &ins.source {
                            InsertSource::DefaultValues => {}
                            InsertSource::Values(rows) => {
                                for r in rows {
                                    for e in r {
                                        emit_explain_expr_literals(prog, e);
                                    }
                                }
                            }
                            InsertSource::Select(sel) => emit_explain_select_literals(prog, sel),
                        }
                        for uc in &ins.upsert_clauses {
                            if let Some(ref ut) = uc.target
                                && let Some(ref tw) = ut.where_clause
                            {
                                emit_explain_expr_literals(prog, tw);
                            }
                            if let UpsertAction::DoUpdate {
                                ref assignments,
                                ref where_clause,
                            } = uc.action
                            {
                                for sa in assignments {
                                    emit_explain_expr_literals(prog, &sa.expr);
                                }
                                if let Some(dw) = where_clause {
                                    emit_explain_expr_literals(prog, dw);
                                }
                            }
                        }
                    }
                    TriggerStep::Update(upd) => {
                        for cte in &upd.ctes {
                            emit_explain_select_literals(prog, &cte.query);
                        }
                        for sa in &upd.assignments {
                            emit_explain_expr_literals(prog, &sa.expr);
                        }
                        if let Some(ref w) = upd.selection {
                            emit_explain_expr_literals(prog, w);
                        }
                    }
                    TriggerStep::Delete(del) => {
                        for cte in &del.ctes {
                            emit_explain_select_literals(prog, &cte.query);
                        }
                        if let Some(ref w) = del.selection {
                            emit_explain_expr_literals(prog, w);
                        }
                    }
                }
            }
            prog.emit(Instruction::new(Opcode::Halt, 0, 0, 0));
        }
    }
}

fn emit_explain_select_literals(prog: &mut VdbeProgram, sel: &SelectStmt) {
    for cte in &sel.ctes {
        emit_explain_select_literals(prog, &cte.query);
    }
    emit_explain_select_core_literals(prog, &sel.body.head);
    for (_, rhs) in &sel.body.compounds {
        emit_explain_select_core_literals(prog, rhs);
    }
}

fn emit_explain_select_core_literals(prog: &mut VdbeProgram, core: &SelectCore) {
    match core {
        SelectCore::Values(rows) => {
            for r in rows {
                for e in r {
                    emit_explain_expr_literals(prog, e);
                }
            }
        }
        SelectCore::Select {
            projection,
            selection,
            group_by,
            having,
            windows,
            ..
        } => {
            for rc in projection {
                if let ResultColumn::Expr { expr, .. } = rc {
                    emit_explain_expr_literals(prog, expr);
                }
            }
            if let Some(w) = selection {
                emit_explain_expr_literals(prog, w);
            }
            for g in group_by {
                emit_explain_expr_literals(prog, g);
            }
            if let Some(h) = having {
                emit_explain_expr_literals(prog, h);
            }
            for (_, ws) in windows {
                emit_explain_window_spec_literals(prog, ws);
            }
        }
    }
}

fn emit_explain_expr_literals(prog: &mut VdbeProgram, expr: &Expr) {
    match expr {
        Expr::String(s) => {
            prog.emit(Instruction::new(Opcode::String8, 0, 1, 0).with_p4(P4::Str(s.clone())));
        }
        Expr::Unary { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::Collate { expr: inner, .. }
        | Expr::Cast { expr: inner, .. } => emit_explain_expr_literals(prog, inner),
        Expr::Binary { left, right, .. } => {
            emit_explain_expr_literals(prog, left);
            emit_explain_expr_literals(prog, right);
        }
        Expr::Between {
            expr: e, low, high, ..
        } => {
            emit_explain_expr_literals(prog, e);
            emit_explain_expr_literals(prog, low);
            emit_explain_expr_literals(prog, high);
        }
        Expr::InList { expr: e, list, .. } => {
            emit_explain_expr_literals(prog, e);
            for item in list {
                emit_explain_expr_literals(prog, item);
            }
        }
        Expr::InSubquery {
            expr: e, subquery, ..
        } => {
            emit_explain_expr_literals(prog, e);
            emit_explain_select_literals(prog, subquery);
        }
        Expr::InTable { expr: e, .. } => emit_explain_expr_literals(prog, e),
        Expr::Like {
            expr: e,
            pattern,
            escape,
            ..
        } => {
            emit_explain_expr_literals(prog, e);
            emit_explain_expr_literals(prog, pattern);
            if let Some(esc) = escape {
                emit_explain_expr_literals(prog, esc);
            }
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                emit_explain_expr_literals(prog, op);
            }
            for (c, v) in branches {
                emit_explain_expr_literals(prog, c);
                emit_explain_expr_literals(prog, v);
            }
            if let Some(el) = else_expr {
                emit_explain_expr_literals(prog, el);
            }
        }
        Expr::FunctionCall {
            args, filter, over, ..
        } => {
            for e in args.all_exprs() {
                emit_explain_expr_literals(prog, e);
            }
            if let Some(f) = filter {
                emit_explain_expr_literals(prog, f);
            }
            if let Some(WindowRef::Spec(ws)) = over {
                emit_explain_window_spec_literals(prog, ws);
            }
        }
        Expr::Exists { subquery, .. } | Expr::Subquery(subquery) => {
            emit_explain_select_literals(prog, subquery);
        }
        Expr::Raise {
            message: Some(m), ..
        } => emit_explain_expr_literals(prog, m),
        Expr::RowValue(es) => {
            for e in es {
                emit_explain_expr_literals(prog, e);
            }
        }
        _ => {}
    }
}

fn window_spec_reads_target(
    ws: &WindowSpec,
    ctes: &[CommonTableExpr],
    target_db_id: DatabaseId,
    target_tbl_name: &str,
    db_set: &DatabaseSet,
    depth: usize,
) -> bool {
    ws.partition_by
        .iter()
        .any(|pe| expr_reads_target(pe, ctes, target_db_id, target_tbl_name, db_set, depth + 1))
        || ws.order_by.iter().any(|ob| {
            expr_reads_target(
                &ob.expr,
                ctes,
                target_db_id,
                target_tbl_name,
                db_set,
                depth + 1,
            )
        })
}

fn emit_explain_window_spec_literals(prog: &mut VdbeProgram, ws: &WindowSpec) {
    for pe in &ws.partition_by {
        emit_explain_expr_literals(prog, pe);
    }
    for ob in &ws.order_by {
        emit_explain_expr_literals(prog, &ob.expr);
    }
    if let Some(ref wf) = ws.frame {
        for b in [&wf.start, &wf.end] {
            if let WindowFrameBound::Preceding(e) | WindowFrameBound::Following(e) = b
                && is_window_bound_constant(e)
            {
                emit_explain_expr_literals(prog, e);
            }
        }
    }
}

/// Generates 4-column `EXPLAIN QUERY PLAN <stmt>` rows: `(id, parent, notused, detail)`.
/// A `SCAN <name>` line of EXPLAIN QUERY PLAN that may belong to a virtual table: what
/// `explain_query_plan_in_db_set` needs to ask the table's xBestIndex.
struct VtabEqpRequest {
    name: QualifiedName,
    selection: Option<Expr>,
    /// Names (aliases) of the tables earlier in the join order.
    bound: Vec<String>,
    /// `" LEFT-JOIN"` for the right table of a LEFT JOIN.
    suffix: &'static str,
    /// The ORDER BY of the statement when this table is the whole FROM clause.
    order_by: Vec<OrderByTerm>,
    /// Arguments of the table-valued-function syntax (`ft('query')`): where.c
    /// `sqlite3WhereTabFuncArgs` appends one `hidden column = arg` term per argument after
    /// the terms of the WHERE clause. `None` for a plain table reference.
    tvf_args: Option<Vec<Expr>>,
    /// The columns the statement names (`pSrc->colUsed`, what xBestIndex reads as
    /// `sqlite3_index_info.colUsed`): whether a `*` expands over the table, and the
    /// column names it refers to. `None` when not collected.
    col_use: Option<(bool, Vec<String>)>,
}

thread_local! {
    static VTAB_EQP_REQUESTS: std::cell::RefCell<Vec<VtabEqpRequest>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Separates the text of a `SCAN <name>` line from the number of its [`VtabEqpRequest`].
const VTAB_EQP_MARK: char = '\u{1}';

fn register_vtab_eqp_request(
    name: &QualifiedName,
    suffix: &'static str,
    selection: Option<&Expr>,
    bound: &[String],
    order_by: &[OrderByTerm],
) -> usize {
    VTAB_EQP_REQUESTS.with(|r| {
        let mut r = r.borrow_mut();
        r.push(VtabEqpRequest {
            name: name.clone(),
            selection: selection.cloned(),
            bound: bound.to_vec(),
            suffix,
            order_by: order_by.to_vec(),
            tvf_args: None,
            col_use: None,
        });
        r.len() - 1
    })
}

/// Completes (or just cleans) the marked `SCAN` lines: for a connected virtual table C prints
/// `SCAN <name> VIRTUAL TABLE INDEX <idxNum>:<idxStr>` (where.c `sqlite3WhereExplainOneScan`).
fn finish_vtab_eqp_rows(rows: &mut Vec<Vec<Value>>, db_set: Option<&DatabaseSet>) {
    let reqs = VTAB_EQP_REQUESTS.with(|r| std::mem::take(&mut *r.borrow_mut()));
    let mut next_id = rows
        .iter()
        .filter_map(|r| r.first().and_then(Value::as_i64))
        .max()
        .unwrap_or(1)
        + 1;
    let mut ri = 0;
    while ri < rows.len() {
        let row_id = rows[ri].first().and_then(Value::as_i64).unwrap_or(0);
        let row = &mut rows[ri];
        ri += 1;
        let Some(Value::Text(detail)) = row.get_mut(3) else {
            continue;
        };
        let Some(pos) = detail.find(VTAB_EQP_MARK) else {
            continue;
        };
        // A line registered for the target of an UPDATE / DELETE exists only when the target
        // turns out to be a virtual table.
        let tail = detail[pos + VTAB_EQP_MARK.len_utf8()..].to_owned();
        let (num, dml_only) = match tail.split_once(VTAB_EQP_MARK) {
            Some((n, _)) => (n.to_owned(), true),
            None => (tail, false),
        };
        let req_idx: Option<usize> = num.parse().ok();
        detail.truncate(pos);
        let found = match (db_set, req_idx.and_then(|i| reqs.get(i))) {
            (Some(db_set), Some(req)) => db_set
                .find_connected_vtab_in_set(&req.name, false)
                .map(|f| (db_set, req, f)),
            _ => None,
        };
        let Some((db_set, req, (_, db_name, vt_name, declared))) = found else {
            if dml_only {
                ri -= 1;
                rows.remove(ri);
            } else if req_idx
                .and_then(|i| reqs.get(i))
                .is_some_and(|r| r.tvf_args.is_some())
            {
                // a table-valued function that is not a connected table of this schema
                detail.push_str(" VIRTUAL TABLE INDEX 0:");
            }
            continue;
        };
        // `ft(arg, ...)`: one equality on a hidden column per argument, after the WHERE terms.
        let tvf_selection: Option<Option<Expr>> = req.tvf_args.as_ref().map(|args| {
            let disp_for_cols = detail.strip_prefix("SCAN ").unwrap_or("").to_owned();
            let hidden: Vec<String> = declared
                .table_schema
                .columns
                .iter()
                .enumerate()
                .filter(|(i, _)| declared.is_hidden(*i))
                .map(|(_, c)| c.name.clone())
                .collect();
            let mut sel = req.selection.clone();
            for (k, arg) in args.iter().enumerate() {
                let Some(hc) = hidden.get(k) else {
                    break;
                };
                let term = Expr::Binary {
                    left: Box::new(Expr::Column(ColumnRef {
                        schema: None,
                        table: Some(disp_for_cols.clone()),
                        column: hc.clone(),
                        double_quoted: false,
                    })),
                    op: BinaryOp::Eq,
                    right: Box::new(arg.clone()),
                };
                sel = Some(match sel {
                    Some(s) => Expr::Binary {
                        left: Box::new(s),
                        op: BinaryOp::And,
                        right: Box::new(term),
                    },
                    None => term,
                });
            }
            sel
        });
        let req_selection: Option<&Expr> = match tvf_selection.as_ref() {
            Some(s) => s.as_ref(),
            None => req.selection.as_ref(),
        };
        let disp = detail.strip_prefix("SCAN ").unwrap_or("").to_owned();
        let bound = &req.bound;
        let is_bound = |t: &str| {
            if t.is_empty() {
                !bound.is_empty()
            } else {
                bound.iter().any(|b| b.eq_ignore_ascii_case(t))
            }
        };
        // MULTI-INDEX OR: one `INDEX n` child per branch, each with its own scan line.
        if let Some(wh) = req_selection
            && let Some(or_plan) = crate::engine::choose_vtab_or_plan(
                db_set, &db_name, &vt_name, declared, &disp, wh, &is_bound, true,
            )
        {
            *detail = format!("MULTI-INDEX OR{}", req.suffix);
            let mut extra: Vec<Vec<Value>> = Vec::new();
            for (bi, (bw, n_own)) in or_plan.branch_wheres.iter().enumerate() {
                let idx_id = next_id;
                next_id += 1;
                extra.push(vec![
                    Value::Integer(idx_id),
                    Value::Integer(row_id),
                    Value::Integer(0),
                    Value::Text(format!("INDEX {}", bi + 1)),
                ]);
                let text = match crate::engine::plan_vtab_scan_static(
                    db_set,
                    &db_name,
                    &vt_name,
                    declared,
                    &disp,
                    Some(bw),
                    &is_bound,
                    true,
                    *n_own,
                ) {
                    Some(p) => format!(
                        "SCAN {disp} VIRTUAL TABLE INDEX {}:{}",
                        p.idx_num,
                        p.idx_str.as_deref().unwrap_or("")
                    ),
                    None => format!("SCAN {disp}"),
                };
                extra.push(vec![
                    Value::Integer(next_id),
                    Value::Integer(idx_id),
                    Value::Integer(0),
                    Value::Text(text),
                ]);
                next_id += 1;
            }
            let n_extra = extra.len();
            rows.splice(ri..ri, extra);
            ri += n_extra;
            continue;
        }
        // `colUsed`: bit per column the statement names (a `*` names the visible ones).
        let col_used = req.col_use.as_ref().map(|(has_star, names)| {
            let mut mask = 0u64;
            for (idx, col) in declared.table_schema.columns.iter().enumerate() {
                let named = names.iter().any(|n| n.eq_ignore_ascii_case(&col.name));
                if named || (*has_star && !declared.is_hidden(idx)) {
                    mask |= 1u64 << idx.min(63);
                }
            }
            mask
        });
        let Some(plan) = crate::engine::plan_vtab_scan_static_ob(
            db_set,
            &db_name,
            &vt_name,
            declared,
            &disp,
            req_selection,
            &is_bound,
            true,
            0,
            &req.order_by,
            col_used,
        ) else {
            continue;
        };
        detail.push_str(&format!(
            " VIRTUAL TABLE INDEX {}:{}{}",
            plan.idx_num,
            plan.idx_str.as_deref().unwrap_or(""),
            req.suffix
        ));
        if plan.order_by_consumed {
            // The module delivers the rows in ORDER BY order: no sorter.
            let parent = rows[ri - 1].get(1).and_then(Value::as_i64).unwrap_or(0);
            if let Some(k) = rows.iter().skip(ri).position(|r| {
                r.get(1).and_then(Value::as_i64) == Some(parent)
                    && matches!(r.get(3), Some(Value::Text(t)) if t == "USE TEMP B-TREE FOR ORDER BY")
            }) {
                rows.remove(ri + k);
            }
        }
    }
}

pub fn explain_query_plan(stmt: &Stmt, schema: &Schema) -> Result<Vec<Vec<Value>>> {
    VTAB_EQP_REQUESTS.with(|r| r.borrow_mut().clear());
    let mut rows = explain_query_plan_schema_only(stmt, schema);
    if let Ok(ref mut r) = rows {
        finish_vtab_eqp_rows(r, None);
    }
    rows
}

fn explain_query_plan_schema_only(stmt: &Stmt, schema: &Schema) -> Result<Vec<Vec<Value>>> {
    explain_query_plan_core(stmt, |name| {
        if name
            .schema
            .as_deref()
            .is_none_or(|s| s.eq_ignore_ascii_case("main"))
        {
            if let Some(tbl) = schema.find_table(&name.name) {
                return Some((
                    DatabaseId::MAIN,
                    "main",
                    schema,
                    ResolvedRelation::Table(Box::new(tbl)),
                ));
            }
            if let Some(view) = schema.find_view(&name.name) {
                return Some((
                    DatabaseId::MAIN,
                    "main",
                    schema,
                    ResolvedRelation::View(Box::new(view.clone())),
                ));
            }
        }
        None
    })
}

/// Multi-database variant of [`explain_query_plan`].
pub fn explain_query_plan_in_db_set(stmt: &Stmt, db_set: &DatabaseSet) -> Result<Vec<Vec<Value>>> {
    VTAB_EQP_REQUESTS.with(|r| r.borrow_mut().clear());
    let mut rows = explain_query_plan_core(stmt, |name| {
        let (db_id, rel) = db_set.find_relation_in_set(name).ok().flatten()?;
        let slot = db_set.slot(db_id)?;
        Some((db_id, slot.name.as_str(), &slot.schema, rel))
    });
    if let Ok(ref mut r) = rows {
        finish_vtab_eqp_rows(r, Some(db_set));
    }
    rows
}

// Resolve a simple ORDER BY alias to its projected expression with explicit
// application collation, retaining that collation for index matching.
fn named_collation_alias_order_term<'a>(
    db_id: DatabaseId,
    projection: &'a [ResultColumn],
    order_by: &[OrderByTerm],
) -> Option<(OrderByTerm, &'a str)> {
    let [term] = order_by else { return None };
    let Expr::Column(ColumnRef { schema: None, table: None, column, .. }) = &term.expr
        else { return None };
    let [ResultColumn::Expr {
        expr: projected @ Expr::Collate { expr, collation }, alias: Some(alias), ..
    }] = projection else { return None };
    let indexable_expression = matches!(expr.as_ref(), Expr::Column(_))
        || (db_id == DatabaseId::TEMP
            && matches!(expr.as_ref(), Expr::Binary { op: BinaryOp::Concat, left, right }
                if matches!(left.as_ref(), Expr::Column(ColumnRef { schema: None, table: None, .. }))
                    && matches!(right.as_ref(), Expr::String(text) if text.is_empty())));
    if (db_id != DatabaseId::TEMP && term.desc)
        || term.nulls_last.is_some_and(|nulls_last| nulls_last != term.desc)
        || !alias.eq_ignore_ascii_case(column)
        || !indexable_expression
        || Collation::from_name(collation).is_some()
    {
        return None;
    }
    Some((OrderByTerm { expr: projected.clone(), ..term.clone() }, collation))
}

fn named_collation_column_order_term<'a>(
    tbl: &'a TableSchema,
    schema_name: &str,
    alias: Option<&str>,
    projection: &[ResultColumn],
    order_by: &'a [OrderByTerm],
) -> Option<(OrderByTerm, &'a str)> {
    let [term] = order_by else { return None };
    let [ResultColumn::Expr { expr: projected @ Expr::Column(_), alias: None, .. }] = projection
        else { return None };
    if term.nulls_last.is_some_and(|nulls_last| nulls_last != term.desc) {
        return None;
    }
    let (expr, explicit) = match &term.expr {
        Expr::Collate { expr, collation } => (expr.as_ref(), Some(collation.as_str())),
        expr => (expr, None),
    };
    let selected = match_single_table_col(projected, tbl, schema_name, alias)?;
    let ordered = match_single_table_col(expr, tbl, schema_name, alias)?;
    if !selected.eq_ignore_ascii_case(&ordered) {
        return None;
    }
    let (_, column) = tbl.find_column(&ordered)?;
    let collation = explicit.unwrap_or_else(|| column.collation_name());
    Collation::from_name(collation).is_none().then(|| (term.clone(), collation))
}

fn covering_named_index_scan_direction(
    plan: &AccessPlan,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
    order_by: &[OrderByTerm],
) -> Option<bool> {
    let AccessPlan::IndexFullScan { index, is_covering: true } = plan else {
        return None;
    };
    if index.where_clause.is_some() {
        return None;
    }
    index_order_by_direction(index, tbl, schema_name, alias, None, order_by, false)
}

fn plan_satisfies_order_by(
    plan: &AccessPlan,
    tbl: &TableSchema,
    schema_name: &str,
    alias: Option<&str>,
    selection: Option<&Expr>,
    order_by: &[OrderByTerm],
) -> bool {
    if order_by.is_empty() {
        return true;
    }
    match plan {
        AccessPlan::FullScan | AccessPlan::RowidSeek { .. } | AccessPlan::RowidRange { .. } => {
            if !tbl.without_rowid {
                order_by.len() == 1
                    && is_table_rowid_column_expr(&order_by[0].expr, tbl, schema_name, alias)
            } else if let Some(pk_idx) = tbl.without_rowid_pk_as_index() {
                index_satisfies_order_by(&pk_idx, tbl, schema_name, alias, selection, order_by)
            } else {
                false
            }
        }
        AccessPlan::IndexFullScan { index, .. }
        | AccessPlan::IndexSeek { index, .. }
        | AccessPlan::IndexRangeScan { index, .. } => {
            index_satisfies_order_by(index, tbl, schema_name, alias, selection, order_by)
        }
        AccessPlan::RowidIn { .. } | AccessPlan::MultiIndexOr { .. } => false,
    }
}

fn plan_cost_and_rows(plan: &AccessPlan, tbl: &TableSchema, schema: &Schema) -> (i16, i16) {
    match plan {
        AccessPlan::FullScan => {
            let r_out = tbl.stat1.n_row_log_est;
            (r_out, r_out)
        }
        AccessPlan::IndexFullScan { index, is_covering } => {
            let r_out = index.effective_row_log_est(tbl)[0];
            let cost = if *is_covering {
                (r_out - 5).max(0)
            } else {
                r_out
            };
            (cost, r_out)
        }
        AccessPlan::RowidSeek { .. } => (10, 0),
        AccessPlan::RowidIn { list } => {
            let r_out = estimate_in_expr_list_log(list, schema);
            (r_out.saturating_add(10), r_out)
        }
        AccessPlan::RowidRange { lower, upper } => {
            let mut r_out = tbl.stat1.n_row_log_est;
            if lower.is_some() {
                r_out = (r_out - 10).max(0);
            }
            if upper.is_some() {
                r_out = (r_out - 10).max(0);
            }
            (r_out.saturating_add(15), r_out)
        }
        AccessPlan::IndexSeek {
            index,
            prefix_exprs,
            is_covering,
        } => {
            let idx_est = index.effective_row_log_est(tbl);
            let n_eq = prefix_exprs.len();
            let r_out = if index.unique && n_eq >= index.columns.len() {
                0
            } else {
                idx_est
                    .get(n_eq.min(idx_est.len().saturating_sub(1)))
                    .copied()
                    .unwrap_or(0)
            };
            let mut cost = sqlite_log_est_add(10, r_out);
            if !*is_covering {
                cost = sqlite_log_est_add(cost, r_out.saturating_add(15));
            }
            (cost, r_out)
        }
        AccessPlan::IndexRangeScan {
            index,
            prefix_exprs,
            prefix_in_lists,
            range_col_idx,
            lower,
            upper,
            is_covering,
            skip_scan_cols,
        } => {
            let idx_est = index.effective_row_log_est(tbl);
            let n_eq = skip_scan_cols + prefix_exprs.len() + prefix_in_lists.len();
            let mut r_size = idx_est
                .get(n_eq.min(idx_est.len().saturating_sub(1)))
                .copied()
                .unwrap_or(0);
            if range_col_idx.is_some() {
                if lower.is_some() {
                    r_size = (r_size - 10).max(0);
                }
                if upper.is_some() {
                    r_size = (r_size - 10).max(0);
                }
            }
            let mut n_seeks_log: i16 = 0;
            for (_, list) in prefix_in_lists {
                n_seeks_log = n_seeks_log.saturating_add(estimate_in_expr_list_log(list, schema));
            }
            if *skip_scan_cols > 0 {
                let n_distinct_skip =
                    (idx_est[0] - idx_est.get(*skip_scan_cols).copied().unwrap_or(0)).max(10);
                n_seeks_log = n_seeks_log.saturating_add(n_distinct_skip);
            }
            let r_out = r_size.saturating_add(n_seeks_log);
            let mut cost = sqlite_log_est_add(n_seeks_log.saturating_add(10), r_out);
            if !*is_covering {
                cost = sqlite_log_est_add(cost, r_out.saturating_add(15));
            }
            (cost, r_out)
        }
        AccessPlan::MultiIndexOr { branches } => {
            let mut total_c = 0i16;
            let mut total_r = 0i16;
            for bp in branches {
                let (bc, br) = plan_cost_and_rows(bp, tbl, schema);
                total_c = sqlite_log_est_add(total_c, bc);
                total_r = sqlite_log_est_add(total_r, br);
            }
            (total_c, total_r)
        }
    }
}

fn emit_in_table_eqp_nodes<'a, F>(
    expr_opt: Option<&Expr>,
    parent: i64,
    resolve_relation: &F,
    push_node: &mut dyn FnMut(i64, String) -> i64,
) where
    F: Fn(&QualifiedName) -> Option<(DatabaseId, &'a str, &'a Schema, ResolvedRelation)>,
{
    let Some(expr) = expr_opt else {
        return;
    };
    match expr {
        Expr::InTable {
            expr: lhs,
            table,
            negated: false,
        } => {
            emit_in_table_eqp_nodes(Some(lhs), parent, resolve_relation, push_node);
            if let Some((_, _, _, ResolvedRelation::Table(rhs_tbl))) = resolve_relation(table)
                && rhs_tbl.columns.len() == 1
                && rhs_tbl.rowid_alias_col == Some(0)
            {
                let _ = push_node(
                    parent,
                    format!(
                        "USING ROWID SEARCH ON TABLE {} FOR IN-OPERATOR",
                        rhs_tbl.name
                    ),
                );
            }
        }
        Expr::Binary { left, right, .. } => {
            emit_in_table_eqp_nodes(Some(left), parent, resolve_relation, push_node);
            emit_in_table_eqp_nodes(Some(right), parent, resolve_relation, push_node);
        }
        Expr::Unary { expr: inner, .. }
        | Expr::Collate { expr: inner, .. }
        | Expr::Cast { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. } => {
            emit_in_table_eqp_nodes(Some(inner), parent, resolve_relation, push_node);
        }
        _ => {}
    }
}

fn validate_index_hint_in_eqp(
    slot_schema: &Schema,
    tbl: &TableSchema,
    sname: &str,
    alias: Option<&str>,
    indexed_by: Option<&IndexHint>,
    selection: Option<&Expr>,
) -> Result<()> {
    if let Some(IndexHint::IndexedBy(idx_name)) = indexed_by {
        let Some(idx) = slot_schema.find_index_for_table(tbl, idx_name) else {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("no such index: {idx_name}"),
            ));
        };
        if let Some(ref pw) = idx.where_clause {
            let usable =
                selection.is_some_and(|wh| expr_implies_partial_where(wh, pw, tbl, sname, alias));
            if !usable {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "no query solution".to_owned(),
                ));
            }
        }
    }
    Ok(())
}

fn substitute_view_columns_in_expr(
    expr: &Expr,
    view_alias: &str,
    view_col_map: &[(String, Expr)],
) -> Expr {
    match expr {
        Expr::Column(cref) => {
            if cref
                .table
                .as_deref()
                .is_none_or(|t| t.eq_ignore_ascii_case(view_alias))
                && let Some((_, mapped)) = view_col_map
                    .iter()
                    .find(|(vcol, _)| vcol.eq_ignore_ascii_case(&cref.column))
            {
                return mapped.clone();
            }
            expr.clone()
        }
        Expr::Unary { op, expr: inner } => Expr::Unary {
            op: *op,
            expr: Box::new(substitute_view_columns_in_expr(
                inner,
                view_alias,
                view_col_map,
            )),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(substitute_view_columns_in_expr(
                left,
                view_alias,
                view_col_map,
            )),
            op: *op,
            right: Box::new(substitute_view_columns_in_expr(
                right,
                view_alias,
                view_col_map,
            )),
        },
        Expr::Collate {
            expr: inner,
            collation,
        } => Expr::Collate {
            expr: Box::new(substitute_view_columns_in_expr(
                inner,
                view_alias,
                view_col_map,
            )),
            collation: collation.clone(),
        },
        Expr::IsNull {
            expr: inner,
            negated,
        } => Expr::IsNull {
            expr: Box::new(substitute_view_columns_in_expr(
                inner,
                view_alias,
                view_col_map,
            )),
            negated: *negated,
        },
        Expr::Cast {
            expr: inner,
            type_name,
        } => Expr::Cast {
            expr: Box::new(substitute_view_columns_in_expr(
                inner,
                view_alias,
                view_col_map,
            )),
            type_name: type_name.clone(),
        },
        Expr::Between {
            expr: e,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(substitute_view_columns_in_expr(e, view_alias, view_col_map)),
            low: Box::new(substitute_view_columns_in_expr(
                low,
                view_alias,
                view_col_map,
            )),
            high: Box::new(substitute_view_columns_in_expr(
                high,
                view_alias,
                view_col_map,
            )),
            negated: *negated,
        },
        Expr::InList {
            expr: e,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(substitute_view_columns_in_expr(e, view_alias, view_col_map)),
            list: list
                .iter()
                .map(|i| substitute_view_columns_in_expr(i, view_alias, view_col_map))
                .collect(),
            negated: *negated,
        },
        Expr::FunctionCall {
            name,
            distinct,
            args: FunctionArgs::Exprs(es),
            filter,
            over,
        } => Expr::FunctionCall {
            name: name.clone(),
            distinct: *distinct,
            args: FunctionArgs::Exprs(
                es.iter()
                    .map(|e| substitute_view_columns_in_expr(e, view_alias, view_col_map))
                    .collect(),
            ),
            filter: filter
                .as_ref()
                .map(|f| Box::new(substitute_view_columns_in_expr(f, view_alias, view_col_map))),
            over: over.clone(),
        },
        _ => expr.clone(),
    }
}

fn rewrite_join_expr_with_bound_tables(
    expr: &Expr,
    current_tbl: &TableSchema,
    outer_table_names: &[String],
) -> Expr {
    match expr {
        Expr::Column(cref) => {
            if let Some(ref t) = cref.table {
                if outer_table_names
                    .iter()
                    .any(|ot| ot.eq_ignore_ascii_case(t))
                {
                    // Outer join loop column acts as a bound parameter for the inner loop!
                    return Expr::Bind(BindParam::Anonymous(1));
                }
            } else if !outer_table_names.is_empty()
                && current_tbl.find_column(&cref.column).is_none()
                && !current_tbl.is_implicit_rowid_name(&cref.column)
            {
                // Unqualified column that does not belong to `current_tbl` comes from an outer loop!
                return Expr::Bind(BindParam::Anonymous(1));
            }
            expr.clone()
        }
        Expr::Unary { op, expr: inner } => Expr::Unary {
            op: *op,
            expr: Box::new(rewrite_join_expr_with_bound_tables(
                inner,
                current_tbl,
                outer_table_names,
            )),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(rewrite_join_expr_with_bound_tables(
                left,
                current_tbl,
                outer_table_names,
            )),
            op: *op,
            right: Box::new(rewrite_join_expr_with_bound_tables(
                right,
                current_tbl,
                outer_table_names,
            )),
        },
        Expr::Collate {
            expr: inner,
            collation,
        } => Expr::Collate {
            expr: Box::new(rewrite_join_expr_with_bound_tables(
                inner,
                current_tbl,
                outer_table_names,
            )),
            collation: collation.clone(),
        },
        Expr::IsNull {
            expr: inner,
            negated,
        } => Expr::IsNull {
            expr: Box::new(rewrite_join_expr_with_bound_tables(
                inner,
                current_tbl,
                outer_table_names,
            )),
            negated: *negated,
        },
        Expr::Between {
            expr: e,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(rewrite_join_expr_with_bound_tables(
                e,
                current_tbl,
                outer_table_names,
            )),
            low: Box::new(rewrite_join_expr_with_bound_tables(
                low,
                current_tbl,
                outer_table_names,
            )),
            high: Box::new(rewrite_join_expr_with_bound_tables(
                high,
                current_tbl,
                outer_table_names,
            )),
            negated: *negated,
        },
        Expr::InList {
            expr: e,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(rewrite_join_expr_with_bound_tables(
                e,
                current_tbl,
                outer_table_names,
            )),
            list: list
                .iter()
                .map(|i| rewrite_join_expr_with_bound_tables(i, current_tbl, outer_table_names))
                .collect(),
            negated: *negated,
        },
        Expr::FunctionCall {
            name,
            distinct,
            args: FunctionArgs::Exprs(es),
            filter,
            over,
        } => Expr::FunctionCall {
            name: name.clone(),
            distinct: *distinct,
            args: FunctionArgs::Exprs(
                es.iter()
                    .map(|e| rewrite_join_expr_with_bound_tables(e, current_tbl, outer_table_names))
                    .collect(),
            ),
            filter: filter.as_ref().map(|f| {
                Box::new(rewrite_join_expr_with_bound_tables(
                    f,
                    current_tbl,
                    outer_table_names,
                ))
            }),
            over: over.clone(),
        },
        _ => expr.clone(),
    }
}

fn explain_query_plan_core<'a, F>(stmt: &Stmt, resolve_relation: F) -> Result<Vec<Vec<Value>>>
where
    F: Fn(&QualifiedName) -> Option<(DatabaseId, &'a str, &'a Schema, ResolvedRelation)>,
{
    let mut rows = Vec::new();
    let mut next_id = 2i64;
    let mut push_node = |parent: i64, detail: String| -> i64 {
        let id = next_id;
        rows.push(vec![
            Value::Integer(id),
            Value::Integer(parent),
            Value::Integer(0),
            Value::Text(detail),
        ]);
        next_id += 1;
        id
    };

    fn emit_plan_nodes(
        parent: i64,
        plan: &AccessPlan,
        disp: &str,
        suffix: &str,
        push_node: &mut dyn FnMut(i64, String) -> i64,
    ) {
        match plan {
            AccessPlan::MultiIndexOr { branches } => {
                let or_id = push_node(parent, format!("MULTI-INDEX OR{suffix}"));
                for (i, bp) in branches.iter().enumerate() {
                    let idx_node = push_node(or_id, format!("INDEX {}", i + 1));
                    let _ = push_node(idx_node, bp.explain_detail(disp));
                }
            }
            _ => {
                let mut det = plan.explain_detail(disp);
                if !suffix.is_empty() {
                    det.push_str(suffix);
                }
                let _ = push_node(parent, det);
            }
        }
    }

    fn explain_select_plan<'a, F>(
        sel: &SelectStmt,
        parent: i64,
        resolve_relation: &F,
        active_views: &mut Vec<(DatabaseId, String)>,
        push_node: &mut dyn FnMut(i64, String) -> i64,
    ) -> Result<()>
    where
        F: Fn(&QualifiedName) -> Option<(DatabaseId, &'a str, &'a Schema, ResolvedRelation)>,
    {
        let explain_view = |db_id: DatabaseId,
                            sname: &str,
                            view: &ViewSchema,
                            view_alias: Option<&str>,
                            outer_selection: Option<&Expr>,
                            parent_id: i64,
                            active_views: &mut Vec<(DatabaseId, String)>,
                            push_node: &mut dyn FnMut(i64, String) -> i64|
         -> Result<()> {
            let key = (db_id, view.name.to_ascii_lowercase());
            if active_views.contains(&key) {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("view {} is circularly defined", view.name),
                ));
            }
            let mut fixed = if db_id != DatabaseId::TEMP {
                fix_permanent_view_select(&view.name, sname, &view.select)?
            } else {
                view.select.clone()
            };
            // If the view is a simple single-table SELECT and `outer_selection` is present,
            // push `outer_selection` into the view's `WHERE` clause (query flattening!).
            if let Some(outer_w) = outer_selection
                && fixed.body.compounds.is_empty()
                && let SelectCore::Select {
                    distinct: false,
                    ref projection,
                    from: Some(ref v_fc),
                    ref mut selection,
                    ref group_by,
                    having: None,
                    ref windows,
                } = fixed.body.head
                && group_by.is_empty()
                && windows.is_empty()
                && v_fc.joins.is_empty()
                && let TableOrSubquery::Table {
                    name: ref inner_tname,
                    ..
                } = v_fc.head
                && let Some((_, _, _, ResolvedRelation::Table(inner_tbl))) =
                    resolve_relation(inner_tname)
            {
                let mut col_map: Vec<(String, Expr)> = Vec::new();
                for (idx, rc) in projection.iter().enumerate() {
                    match rc {
                        ResultColumn::Star | ResultColumn::TableStar { .. } => {
                            for c in &inner_tbl.columns {
                                col_map.push((
                                    c.name.clone(),
                                    Expr::Column(ColumnRef::unqualified(c.name.clone())),
                                ));
                            }
                        }
                        ResultColumn::Expr { expr, alias, .. } => {
                            let cname = if let Some(ref cols) = view.columns
                                && idx < cols.len()
                            {
                                cols[idx].clone()
                            } else if let Some(al) = alias {
                                al.clone()
                            } else if let Expr::Column(cref) = expr {
                                cref.column.clone()
                            } else {
                                expr_column_label(expr)
                            };
                            col_map.push((cname, expr.clone()));
                        }
                    }
                }
                let mapped_w = substitute_view_columns_in_expr(
                    outer_w,
                    view_alias.unwrap_or(&view.name),
                    &col_map,
                );
                *selection = Some(match selection.take() {
                    Some(prev) => Expr::Binary {
                        left: Box::new(prev),
                        op: BinaryOp::And,
                        right: Box::new(mapped_w),
                    },
                    None => mapped_w,
                });
            }
            active_views.push(key);
            let res =
                explain_select_plan(&fixed, parent_id, resolve_relation, active_views, push_node);
            active_views.pop();
            res
        };

        let is_cte = |qn: &QualifiedName| {
            qn.schema.is_none()
                && sel
                    .ctes
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(&qn.name))
        };

        let resolve_cte_target_name = |qn: &QualifiedName| -> Option<String> {
            if qn.schema.is_some() {
                return None;
            }
            let c = sel
                .ctes
                .iter()
                .rev()
                .find(|c| c.name.eq_ignore_ascii_case(&qn.name))?;
            if c.query.body.compounds.is_empty()
                && c.query.order_by.is_empty()
                && c.query.limit.is_none()
                && let SelectCore::Select {
                    distinct: false,
                    ref projection,
                    from: Some(ref c_fc),
                    selection: None,
                    ref group_by,
                    having: None,
                    ref windows,
                } = c.query.body.head
                && group_by.is_empty()
                && windows.is_empty()
                && c_fc.joins.is_empty()
                && matches!(projection.as_slice(), [ResultColumn::Star])
                && let TableOrSubquery::Table {
                    name: ref inner_qn, ..
                } = c_fc.head
                && inner_qn.schema.is_none()
                && sel
                    .ctes
                    .iter()
                    .any(|base| base.name.eq_ignore_ascii_case(&inner_qn.name))
            {
                return Some(inner_qn.name.clone());
            }
            Some(c.name.clone())
        };

        if let SelectCore::Select {
            distinct,
            projection,
            from: Some(fc),
            selection,
            group_by,
            having,
            windows,
        } = &sel.body.head
        {
            if fc.joins.is_empty()
                && let TableOrSubquery::Subquery { query, alias } = &fc.head
            {
                if query.body.compounds.is_empty()
                    && query.order_by.is_empty()
                    && query.limit.is_none()
                    && !crate::window::core_has_regular_aggregates(
                        &query.body.head,
                        &query.order_by,
                    )
                    && !core_has_window(&query.body.head, &query.order_by)
                {
                    let mut merged_q = (**query).clone();
                    let mut combined_ctes = sel.ctes.clone();
                    combined_ctes.extend(merged_q.ctes);
                    merged_q.ctes = combined_ctes;
                    return explain_select_plan(
                        &merged_q,
                        parent,
                        resolve_relation,
                        active_views,
                        push_node,
                    );
                } else if !query.order_by.is_empty() {
                    let sub_label = alias.as_deref().unwrap_or("(subquery-xxxxxx)");
                    let co_id = push_node(parent, format!("CO-ROUTINE {sub_label}"));
                    explain_select_plan(query, co_id, resolve_relation, active_views, push_node)?;
                    let _ = push_node(parent, format!("SCAN {sub_label}"));
                    return Ok(());
                }
            }

            if !sel.ctes.is_empty() {
                let mut ref_counts: Vec<(String, usize)> = Vec::new();
                let mut count_tos = |tos: &TableOrSubquery| {
                    if let TableOrSubquery::Table { name, .. } = tos
                        && let Some(canon) = resolve_cte_target_name(name)
                    {
                        if let Some((_, cnt)) = ref_counts
                            .iter_mut()
                            .find(|(n, _)| n.eq_ignore_ascii_case(&canon))
                        {
                            *cnt += 1;
                        } else {
                            ref_counts.push((canon, 1));
                        }
                    }
                };
                count_tos(&fc.head);
                for j in &fc.joins {
                    count_tos(&j.right);
                }
                for (canon, cnt) in &ref_counts {
                    if *cnt >= 2
                        && let Some(cte_def) =
                            sel.ctes.iter().find(|c| c.name.eq_ignore_ascii_case(canon))
                    {
                        let mat_id = push_node(parent, format!("MATERIALIZE {}", cte_def.name));
                        explain_select_plan(
                            &cte_def.query,
                            mat_id,
                            resolve_relation,
                            active_views,
                            push_node,
                        )?;
                    }
                }
            }
            let has_window = core_has_window(&sel.body.head, &sel.order_by);
            let scan_parent = if has_window {
                push_node(parent, "CO-ROUTINE (subquery-2)".to_owned())
            } else {
                parent
            };
            let window_sort_groups = crate::window::collect_window_sort_groups(sel);
            let effective_order_by: &[OrderByTerm] =
                if let Some(first_wg) = window_sort_groups.first() {
                    first_wg.as_slice()
                } else {
                    &sel.order_by
                };
            let mut order_by_satisfied = false;
            if fc.joins.is_empty()
                && let TableOrSubquery::Table {
                    name,
                    table_args: None,
                    alias,
                    indexed_by,
                } = &fc.head
                && !is_cte(name)
                && let Some((db_id, sname, slot_schema, rel)) = resolve_relation(name)
            {
                match rel {
                    ResolvedRelation::Table(tbl) => {
                        validate_index_hint_in_eqp(
                            slot_schema,
                            &tbl,
                            sname,
                            alias.as_deref(),
                            indexed_by.as_ref(),
                            selection.as_ref(),
                        )?;
                        let named_order = if matches!(db_id, DatabaseId::MAIN | DatabaseId::TEMP) && !tbl.without_rowid
                            && !distinct && !has_window && windows.is_empty()
                            && group_by.is_empty() && having.is_none()
                            && selection.is_none() && sel.limit.is_none() && indexed_by.is_none()
                            && sel.ctes.is_empty() && sel.body.compounds.is_empty()
                            && tbl.columns.iter().all(|column| column.generated.is_none())
                        {
                            named_collation_alias_order_term(db_id, projection, effective_order_by)
                        } else {
                            None
                        };
                        let plan_order = named_order.as_ref().map_or(effective_order_by, |(term, _)| {
                            std::slice::from_ref(term)
                        });
                        let plan = choose_access_plan_with_context(
                            &tbl,
                            sname,
                            alias.as_deref(),
                            selection.as_ref(),
                            slot_schema,
                            QueryPlanContext {
                                projection: Some(projection),
                                group_by,
                                having: having.as_ref(),
                                order_by: plan_order,
                                indexed_by: indexed_by.as_ref(),
                                is_count_star_only: is_pure_count_star_projection(projection),
                            },
                        );
                        order_by_satisfied = if named_order.is_some() {
                            covering_named_index_scan_direction(
                                &plan, &tbl, sname, alias.as_deref(), plan_order,
                            ).is_some_and(|reverse| db_id == DatabaseId::TEMP || !reverse)
                        } else {
                            plan_satisfies_order_by(
                                &plan, &tbl, sname, alias.as_deref(), selection.as_ref(),
                                effective_order_by,
                            )
                        };
                        let disp = alias.as_deref().unwrap_or(&tbl.name);
                        emit_plan_nodes(scan_parent, &plan, disp, "", push_node);
                        emit_in_table_eqp_nodes(
                            selection.as_ref(),
                            scan_parent,
                            resolve_relation,
                            push_node,
                        );
                    }
                    ResolvedRelation::View(view) => {
                        explain_view(
                            db_id,
                            sname,
                            &view,
                            alias.as_deref(),
                            selection.as_ref(),
                            scan_parent,
                            active_views,
                            push_node,
                        )?;
                    }
                }
            } else {
                // Multi-table join or subquery/CTE scan
                let mut join_items: Vec<(&TableOrSubquery, Option<JoinType>, Option<&Expr>)> =
                    Vec::with_capacity(1 + fc.joins.len());
                join_items.push((&fc.head, None, None));
                for j in &fc.joins {
                    let on_e = match &j.constraint {
                        Some(JoinConstraint::On(e)) => Some(e),
                        _ => None,
                    };
                    join_items.push((&j.right, Some(j.join_type), on_e));
                }

                // Check if all items are plain base tables with inner joins (eligible for cost-based join ordering)
                let has_cross_or_outer = fc.joins.iter().any(|j| {
                    matches!(
                        j.join_type,
                        JoinType::Cross | JoinType::Left | JoinType::Right | JoinType::Full
                    )
                });
                let mut resolved_tables = Vec::with_capacity(join_items.len());
                for (tos, _, _) in &join_items {
                    if let TableOrSubquery::Table {
                        name,
                        table_args: None,
                        alias,
                        indexed_by,
                    } = tos
                        && !is_cte(name)
                        && let Some((_, sname, slot_schema, ResolvedRelation::Table(tbl))) =
                            resolve_relation(name)
                    {
                        validate_index_hint_in_eqp(
                            slot_schema,
                            &tbl,
                            sname,
                            alias.as_deref(),
                            indexed_by.as_ref(),
                            selection.as_ref(),
                        )?;
                        resolved_tables.push(Some((
                            sname,
                            slot_schema,
                            *tbl,
                            alias.as_deref(),
                            indexed_by.as_ref(),
                        )));
                    } else {
                        resolved_tables.push(None);
                    }
                }

                // Combine WHERE selection with ON constraints of inner joins
                let mut combined_where: Option<Expr> = selection.clone();
                for (_, jtype, on_opt) in &join_items {
                    if jtype.is_none_or(|jt| matches!(jt, JoinType::Inner | JoinType::Cross))
                        && let Some(on_e) = on_opt
                    {
                        combined_where = Some(match combined_where {
                            Some(prev) => Expr::Binary {
                                left: Box::new(prev),
                                op: BinaryOp::And,
                                right: Box::new((*on_e).clone()),
                            },
                            None => (*on_e).clone(),
                        });
                    }
                }

                let mut order: Vec<usize> = (0..join_items.len()).collect();
                if !has_cross_or_outer
                    && order.len() == 2
                    && resolved_tables[0].is_some()
                    && resolved_tables[1].is_some()
                {
                    let (s0, sch0, ref t0, a0, ib0) = *resolved_tables[0].as_ref().unwrap();
                    let (s1, sch1, ref t1, a1, ib1) = *resolved_tables[1].as_ref().unwrap();
                    let disp0 = a0.unwrap_or(&t0.name).to_owned();
                    let disp1 = a1.unwrap_or(&t1.name).to_owned();

                    let p0_outer = choose_access_plan_with_context(
                        t0,
                        s0,
                        a0,
                        combined_where.as_ref(),
                        sch0,
                        QueryPlanContext {
                            projection: Some(projection),
                            group_by,
                            having: having.as_ref(),
                            order_by: &sel.order_by,
                            indexed_by: ib0,
                            is_count_star_only: false,
                        },
                    );
                    let bound_w_for_1 = combined_where.as_ref().map(|w| {
                        rewrite_join_expr_with_bound_tables(w, t1, &[disp0, t0.name.clone()])
                    });
                    let p1_inner = choose_access_plan_with_context(
                        t1,
                        s1,
                        a1,
                        bound_w_for_1.as_ref(),
                        sch1,
                        QueryPlanContext {
                            projection: Some(projection),
                            group_by,
                            having: having.as_ref(),
                            order_by: &sel.order_by,
                            indexed_by: ib1,
                            is_count_star_only: false,
                        },
                    );

                    let p1_outer = choose_access_plan_with_context(
                        t1,
                        s1,
                        a1,
                        combined_where.as_ref(),
                        sch1,
                        QueryPlanContext {
                            projection: Some(projection),
                            group_by,
                            having: having.as_ref(),
                            order_by: &sel.order_by,
                            indexed_by: ib1,
                            is_count_star_only: false,
                        },
                    );
                    let bound_w_for_0 = combined_where.as_ref().map(|w| {
                        rewrite_join_expr_with_bound_tables(w, t0, &[disp1, t1.name.clone()])
                    });
                    let p0_inner = choose_access_plan_with_context(
                        t0,
                        s0,
                        a0,
                        bound_w_for_0.as_ref(),
                        sch0,
                        QueryPlanContext {
                            projection: Some(projection),
                            group_by,
                            having: having.as_ref(),
                            order_by: &sel.order_by,
                            indexed_by: ib0,
                            is_count_star_only: false,
                        },
                    );

                    let (c0_out, r0_out) = plan_cost_and_rows(&p0_outer, t0, sch0);
                    let (c1_in, _) = plan_cost_and_rows(&p1_inner, t1, sch1);
                    let total_01 = sqlite_log_est_add(c0_out, r0_out.saturating_add(c1_in));

                    let (c1_out, r1_out) = plan_cost_and_rows(&p1_outer, t1, sch1);
                    let (c0_in, _) = plan_cost_and_rows(&p0_inner, t0, sch0);
                    let total_10 = sqlite_log_est_add(c1_out, r1_out.saturating_add(c0_in));

                    if total_10 < total_01 {
                        order.swap(0, 1);
                    }
                }

                let mut outer_bound_names: Vec<String> = Vec::new();
                for &idx in &order {
                    let (tos, jtype_opt, on_opt) = join_items[idx];
                    if let Some((sname, slot_schema, ref tbl, alias, indexed_by)) =
                        resolved_tables[idx]
                    {
                        let disp = alias.unwrap_or(&tbl.name);
                        let is_left_join = jtype_opt == Some(JoinType::Left)
                            && !selection.as_ref().is_some_and(|w| {
                                tbl.columns.iter().any(|c| {
                                    expr_implies_non_null_col(w, &c.name, tbl, sname, alias)
                                })
                            });
                        let pred_for_tbl = if is_left_join {
                            on_opt.cloned()
                        } else {
                            match (&combined_where, on_opt) {
                                (Some(cw), Some(oe)) => Some(Expr::Binary {
                                    left: Box::new(cw.clone()),
                                    op: BinaryOp::And,
                                    right: Box::new((*oe).clone()),
                                }),
                                (Some(cw), None) => Some(cw.clone()),
                                (None, Some(oe)) => Some((*oe).clone()),
                                (None, None) => None,
                            }
                        };
                        let bound_pred = pred_for_tbl.as_ref().map(|p| {
                            rewrite_join_expr_with_bound_tables(p, tbl, &outer_bound_names)
                        });
                        let plan = choose_access_plan_with_context(
                            tbl,
                            sname,
                            alias,
                            bound_pred.as_ref(),
                            slot_schema,
                            QueryPlanContext {
                                projection: Some(projection),
                                group_by,
                                having: having.as_ref(),
                                order_by: &sel.order_by,
                                indexed_by,
                                is_count_star_only: false,
                            },
                        );
                        let suffix = if is_left_join { " LEFT-JOIN" } else { "" };
                        emit_plan_nodes(scan_parent, &plan, disp, suffix, push_node);
                        outer_bound_names.push(disp.to_owned());
                        outer_bound_names.push(tbl.name.clone());
                    } else {
                        match tos {
                            TableOrSubquery::Table { name, alias, .. } => {
                                if !is_cte(name)
                                    && let Some((db_id, sname, _, ResolvedRelation::View(view))) =
                                        resolve_relation(name)
                                {
                                    explain_view(
                                        db_id,
                                        sname,
                                        &view,
                                        alias.as_deref(),
                                        None,
                                        scan_parent,
                                        active_views,
                                        push_node,
                                    )?;
                                } else {
                                    let disp_name = alias
                                        .as_deref()
                                        .map(str::to_owned)
                                        .or_else(|| resolve_cte_target_name(name))
                                        .unwrap_or_else(|| name.name.clone());
                                    if is_cte(name) {
                                        let _ = push_node(scan_parent, format!("SCAN {disp_name}"));
                                    } else {
                                        // Possibly a virtual table: the caller that knows the
                                        // connection completes the line (see
                                        // `explain_query_plan_in_db_set`).
                                        let is_left = jtype_opt == Some(JoinType::Left);
                                        // `combined_where` already holds the ON terms of
                                        // the inner joins after the WHERE terms, which is
                                        // the order of C's WHERE clause (`sqlite3ProcessJoin`
                                        // appends ON to WHERE): each term is offered once.
                                        let pred = if is_left {
                                            on_opt.cloned()
                                        } else {
                                            combined_where.clone()
                                        };
                                        // The ORDER BY is offered to xBestIndex when the
                                        // table is the whole FROM clause of a plain SELECT.
                                        let ob_terms: &[OrderByTerm] = if join_items.len() == 1
                                            && !has_window
                                            && window_sort_groups.is_empty()
                                            && group_by.is_empty()
                                            && having.is_none()
                                            && !projection.iter().any(|rc| match rc {
                                                ResultColumn::Expr { expr, .. } => {
                                                    expr_contains_aggregate(expr)
                                                }
                                                _ => false,
                                            }) {
                                            &sel.order_by
                                        } else {
                                            &[]
                                        };
                                        let req = register_vtab_eqp_request(
                                            name,
                                            if is_left { " LEFT-JOIN" } else { "" },
                                            pred.as_ref(),
                                            &outer_bound_names,
                                            ob_terms,
                                        );
                                        let col_use = crate::engine::select_col_use_for_eqp(
                                            projection,
                                            combined_where.as_ref(),
                                            group_by,
                                            having.as_ref(),
                                            &sel.order_by,
                                        );
                                        VTAB_EQP_REQUESTS.with(|r| {
                                            if let Some(q) = r.borrow_mut().get_mut(req) {
                                                q.col_use = Some(col_use);
                                            }
                                        });
                                        let _ = push_node(
                                            scan_parent,
                                            format!("SCAN {disp_name}{VTAB_EQP_MARK}{req}"),
                                        );
                                        outer_bound_names.push(disp_name);
                                    }
                                }
                            }
                            TableOrSubquery::Subquery { .. } => {
                                let _ = push_node(scan_parent, "SCAN SUBQUERY".to_owned());
                            }
                            TableOrSubquery::TableFunction {
                                name, args, alias, ..
                            } => {
                                let disp_name = alias.as_deref().unwrap_or(name.as_str());
                                let idx_num = match name.to_ascii_lowercase().as_str() {
                                    "json_each" | "json_tree" | "jsonb_each" | "jsonb_tree" => {
                                        let mut m = 0i32;
                                        if !args.is_empty() {
                                            m |= 1;
                                        }
                                        if args.len() >= 2 {
                                            m |= 2;
                                        }
                                        if m != 0
                                            && join_items.len() == 1
                                            && effective_order_by.len() == 1
                                            && !effective_order_by[0].desc
                                            && let Expr::Column(ref cref) =
                                                effective_order_by[0].expr
                                            && matches!(
                                                cref.column.to_ascii_lowercase().as_str(),
                                                "rowid" | "_rowid_" | "oid"
                                            )
                                        {
                                            order_by_satisfied = true;
                                        }
                                        m
                                    }
                                    "generate_series" => {
                                        let mut m = 0i32;
                                        if !args.is_empty() {
                                            m |= 1;
                                        }
                                        if args.len() >= 2 {
                                            m |= 2;
                                        }
                                        if args.len() >= 3 {
                                            m |= 4;
                                        }
                                        m
                                    }
                                    _ => -1,
                                };
                                if idx_num < 0 {
                                    // Possibly the table-valued-function syntax on a
                                    // virtual table of the schema (`ft('query')`): the
                                    // caller that knows the connection asks its xBestIndex.
                                    let ob_terms: &[OrderByTerm] = if join_items.len() == 1
                                        && !has_window
                                        && window_sort_groups.is_empty()
                                        && group_by.is_empty()
                                        && having.is_none()
                                        && !projection.iter().any(|rc| match rc {
                                            ResultColumn::Expr { expr, .. } => {
                                                expr_contains_aggregate(expr)
                                            }
                                            _ => false,
                                        }) {
                                        &sel.order_by
                                    } else {
                                        &[]
                                    };
                                    let qn = QualifiedName {
                                        schema: None,
                                        name: name.clone(),
                                    };
                                    let req = register_vtab_eqp_request(
                                        &qn,
                                        "",
                                        combined_where.as_ref(),
                                        &outer_bound_names,
                                        ob_terms,
                                    );
                                    let col_use = crate::engine::select_col_use_for_eqp(
                                        projection,
                                        combined_where.as_ref(),
                                        group_by,
                                        having.as_ref(),
                                        &sel.order_by,
                                    );
                                    VTAB_EQP_REQUESTS.with(|r| {
                                        if let Some(q) = r.borrow_mut().get_mut(req) {
                                            q.tvf_args = Some(args.clone());
                                            q.col_use = Some(col_use);
                                        }
                                    });
                                    let _ = push_node(
                                        scan_parent,
                                        format!("SCAN {disp_name}{VTAB_EQP_MARK}{req}"),
                                    );
                                } else {
                                    let _ = push_node(
                                        scan_parent,
                                        format!("SCAN {disp_name} VIRTUAL TABLE INDEX {idx_num}:"),
                                    );
                                }
                            }
                        }
                    }
                }
            }
            if !window_sort_groups.is_empty() {
                let first_needs_sort = !order_by_satisfied;
                let total_window_sorts =
                    usize::from(first_needs_sort) + window_sort_groups.len().saturating_sub(1);
                for _ in 0..total_window_sorts {
                    let _ = push_node(scan_parent, "USE TEMP B-TREE FOR ORDER BY".to_owned());
                }
            } else if !has_window
                && !sel.order_by.is_empty()
                && !order_by_satisfied
                // select.c: an aggregate query without GROUP BY returns one row, its ORDER BY
                // is dropped (`sSort.pOrderBy = 0`) and no sorter is used.
                && !(group_by.is_empty()
                    && (having.is_some()
                        || projection.iter().any(|rc| match rc {
                            ResultColumn::Expr { expr, .. } => expr_contains_aggregate(expr),
                            _ => false,
                        })))
            {
                let _ = push_node(scan_parent, "USE TEMP B-TREE FOR ORDER BY".to_owned());
            }
            if has_window {
                let _ = push_node(parent, "SCAN (subquery-2)".to_owned());
                if window_sort_groups.is_empty() && !sel.order_by.is_empty() && !order_by_satisfied
                {
                    let _ = push_node(parent, "USE TEMP B-TREE FOR ORDER BY".to_owned());
                }
            }
        } else {
            let _ = push_node(parent, "SCAN CONSTANT ROW".to_owned());
        }
        Ok(())
    }

    match stmt {
        Stmt::Select(sel) => {
            let mut active_views = Vec::new();
            explain_select_plan(sel, 0, &resolve_relation, &mut active_views, &mut push_node)?;
        }
        Stmt::Insert(ins) => {
            if let InsertSource::Select(ref src_sel) = ins.source {
                let mut merged_sel = (**src_sel).clone();
                let mut combined_ctes = ins.ctes.clone();
                combined_ctes.extend(merged_sel.ctes);
                merged_sel.ctes = combined_ctes;
                let mut active_views = Vec::new();
                explain_select_plan(
                    &merged_sel,
                    0,
                    &resolve_relation,
                    &mut active_views,
                    &mut push_node,
                )?;
            }
            // (INSERT ... VALUES has no query plan: C returns no row.)
        }
        Stmt::Update(upd) => {
            if let Some((_, sname, slot_schema, ResolvedRelation::Table(tbl))) =
                resolve_relation(&upd.table)
            {
                let sel_pred = if upd.from.is_none() {
                    upd.selection.as_ref()
                } else {
                    None
                };
                let plan = choose_access_plan_with_schema_name(
                    &tbl,
                    sname,
                    upd.alias.as_deref(),
                    sel_pred,
                    slot_schema,
                );
                let disp = upd.alias.as_deref().unwrap_or(&tbl.name);
                emit_plan_nodes(0, &plan, disp, "", &mut push_node);
                if let Some(ref fc) = upd.from {
                    let from_sel = SelectStmt {
                        ctes: upd.ctes.clone(),
                        body: SelectBody {
                            head: SelectCore::Select {
                                distinct: false,
                                projection: vec![ResultColumn::Star],
                                from: Some(fc.clone()),
                                selection: None,
                                group_by: Vec::new(),
                                having: None,
                                windows: Vec::new(),
                            },
                            compounds: Vec::new(),
                        },
                        order_by: Vec::new(),
                        limit: None,
                    };
                    let mut active_views = Vec::new();
                    explain_select_plan(
                        &from_sel,
                        0,
                        &resolve_relation,
                        &mut active_views,
                        &mut push_node,
                    )?;
                }
            } else if upd.from.is_none() && resolve_relation(&upd.table).is_none() {
                let disp = upd.alias.as_deref().unwrap_or(&upd.table.name).to_owned();
                let req =
                    register_vtab_eqp_request(&upd.table, "", upd.selection.as_ref(), &[], &[]);
                let _ = push_node(
                    0,
                    format!("SCAN {disp}{VTAB_EQP_MARK}{req}{VTAB_EQP_MARK}dml"),
                );
            }
        }
        Stmt::Delete(del) => {
            if let Some((_, sname, slot_schema, ResolvedRelation::Table(tbl))) =
                resolve_relation(&del.table)
            {
                let plan = choose_access_plan_with_schema_name(
                    &tbl,
                    sname,
                    del.alias.as_deref(),
                    del.selection.as_ref(),
                    slot_schema,
                );
                let disp = del.alias.as_deref().unwrap_or(&del.table.name);
                emit_plan_nodes(0, &plan, disp, "", &mut push_node);
            } else if resolve_relation(&del.table).is_none() {
                // Possibly a virtual table: the caller that knows the connection completes
                // (or drops) the line.
                let disp = del.alias.as_deref().unwrap_or(&del.table.name).to_owned();
                let req =
                    register_vtab_eqp_request(&del.table, "", del.selection.as_ref(), &[], &[]);
                let _ = push_node(
                    0,
                    format!("SCAN {disp}{VTAB_EQP_MARK}{req}{VTAB_EQP_MARK}dml"),
                );
            }
        }
        // Every other statement (DDL, PRAGMA, transaction control ...) has no query plan: like
        // C SQLite, EXPLAIN QUERY PLAN returns no row for it.
        _ => {}
    }

    Ok(rows)
}
