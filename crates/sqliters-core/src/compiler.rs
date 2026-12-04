//! SQL-to-VDBE bytecode compiler (`select.c`, `where.c`, `expr.c`, `insert.c`) and
//! `EXPLAIN` / `EXPLAIN QUERY PLAN` planner.
#![forbid(unsafe_code)]


use sqliters_codegen::callback::{is_aggregate_def, sqlite3_find_function};
use sqliters_codegen::consts::{SQLITE_FUNC_CONSTANT, SQLITE_FUNC_SLOCHNG};
use sqliters_syntax::{
    BinaryOp, BindParam, ColumnRef, CommonTableExpr, CompoundOp, ConflictAction, CurrentTimeKind, Expr, FromClause, FunctionArgs, IndexHint, InsertSource, InsertStmt,
    JoinConstraint, JoinType, LikeOp, LimitClause, OrderByTerm, QualifiedName, ResultColumn,
    SelectBody, SelectCore, SelectStmt, SetAssignment, Stmt, TableOrSubquery, TriggerStep,
    TriggerTiming, UnaryOp, UpsertAction, WindowFrameBound, WindowRef, WindowSpec,
};
use sqliters_types::{
    Collation, DatabaseId, ErrorCode, KeySortOrder, Result, SqliteError, TypeAffinity, Value,
};
use sqliters_vdbe::{
    AggregateKind, InsertValSource, Instruction, Opcode, P4, PointProjCol, RowidKeySource, RowidPointSelectPlan, SingleRowInsertCol, SingleRowInsertIndex, SingleRowInsertPlan,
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
    static OPT_DISABLED_MASK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Makes `mask` the disabled-optimization mask while it lives (restoring the previous one).
pub(crate) struct OptMaskGuard(u64);

impl OptMaskGuard {
    pub(crate) fn set(mask: u64) -> Self {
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
    OPT_DISABLED_MASK.with(|m| m.get() & flag == 0)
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
    // `OR` in `p`: `Q` implies `(P1 OR P2)` if it implies `P1` or `P2`
    // (`sqlite3ExprImpliesExpr` in `sqlite/src/expr.c`).
    if let Expr::Binary {
        left,
        op: BinaryOp::Or,
        right,
    } = p
        && (single_conjunct_implies(q, left, tbl, schema_name, alias)
            || single_conjunct_implies(q, right, tbl, schema_name, alias))
    {
        return true;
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

    // (sqlite3ExprImpliesExpr compares the expressions as written, with no reasoning about
    // the values of constants; whereUsablePartialIndex also sees the virtual terms
    // exprAnalyze adds:) `X BETWEEN low AND high` gives `X >= low` and `X <= high`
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

    false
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
