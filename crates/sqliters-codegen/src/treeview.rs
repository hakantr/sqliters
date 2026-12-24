//! Port of `sqlite/src/treeview.c`: parse-tree pretty-printer (`TreeView`,
//! `sqlite3TreeViewSelect`, `sqlite3TreeViewExpr`, `sqlite3TreeViewSrcList`,
//! `sqlite3TreeViewWith`, `sqlite3TreeViewWinFunc`, `sqlite3TreeViewUpsert`,
//! and `sqlite3ShowSelectAsSql`), gated behind the `treetrace` feature.
#![forbid(unsafe_code)]

use std::fmt::Write as _;

use crate::consts::*;
use crate::sqliteint::*;
use crate::tk::*;

/// Indentation state for ASCII tree rendering (`struct TreeView`, `treeview.c:25-65`).
#[derive(Debug)]
pub struct TreeView {
    i_level: usize,
    b_line: [bool; 100],
    out: String,
}

impl Default for TreeView {
    fn default() -> Self {
        Self {
            i_level: 0,
            b_line: [false; 100],
            out: String::new(),
        }
    }
}

impl TreeView {
    pub fn new() -> Self {
        Self::default()
    }

    /// Consume and return the rendered tree text.
    pub fn into_string(self) -> String {
        self.out
    }

    /// `sqlite3TreeViewPush` (`treeview.c:25-36`).
    pub fn push(&mut self, more_to_follow: bool) {
        if self.i_level < self.b_line.len() {
            self.b_line[self.i_level] = more_to_follow;
        }
        self.i_level += 1;
    }

    /// `sqlite3TreeViewPop` (`treeview.c:41-49`).
    pub fn pop(&mut self) {
        self.i_level = self.i_level.saturating_sub(1);
    }

    /// `sqlite3TreeViewLine` (`treeview.c:55-75`).
    pub fn line(&mut self, text: &str) {
        if self.i_level > 0 {
            let depth = self.i_level - 1;
            let limit = depth.min(self.b_line.len().saturating_sub(1));
            for i in 0..limit {
                self.out.push_str(if self.b_line[i] { "|   " } else { "    " });
            }
            let last = depth.min(self.b_line.len().saturating_sub(1));
            self.out
                .push_str(if self.b_line[last] { "|-- " } else { "'-- " });
        }
        self.out.push_str(text);
        self.out.push('\n');
    }

    /// `sqlite3TreeViewItem` (`treeview.c:80-83`).
    pub fn item(&mut self, label: &str, more_follows: bool) {
        self.push(more_follows);
        self.line(label);
    }
}

/// `sqlite3TreeViewIdList` (`treeview.c`).
pub fn tree_view_id_list(
    view: &mut TreeView,
    p: &Parse,
    id_list: IdListId,
    more_to_follow: bool,
    title: &str,
) {
    if id_list.is_null() {
        return;
    }
    let list = &p.a_idlist[id_list.ix()];
    view.item(title, more_to_follow);
    for (i, name) in list.a.iter().enumerate() {
        view.push(i + 1 < list.a.len());
        view.line(name);
        view.pop();
    }
    view.pop();
}

/// `sqlite3TreeViewWith` (`treeview.c:130-169`).
pub fn tree_view_with(view: &mut TreeView, p: &Parse, with_id: WithId, more_to_follow: bool) {
    if with_id.is_null() {
        return;
    }
    let w = &p.a_with[with_id.ix()];
    if w.a.is_empty() {
        return;
    }
    if w.p_outer.nn() {
        view.line(&format!("WITH (#{}, pOuter=#{})", with_id.0, w.p_outer.0));
    } else {
        view.line(&format!("WITH (#{})", with_id.0));
    }
    let n_cte = w.a.len();
    view.push(more_to_follow);
    for i in 0..n_cte {
        let cte = &p.a_with[with_id.ix()].a[i];
        let mut label = cte.z_name.clone();
        if cte.p_cols.nn() {
            let cols = p.l(cte.p_cols);
            if !cols.a.is_empty() {
                label.push('(');
                for (j, col) in cols.a.iter().enumerate() {
                    if j > 0 {
                        label.push(',');
                    }
                    label.push_str(col.z_e_name.as_deref().unwrap_or("?"));
                }
                label.push(')');
            }
        }
        if i32::from(cte.e_m10d) == M10d_Yes {
            label.push_str(" MATERIALIZED");
        } else if i32::from(cte.e_m10d) == M10d_No {
            label.push_str(" NOT MATERIALIZED");
        }
        let sel_id = cte.p_select;
        let more = i + 1 < n_cte;
        view.item(&label, more);
        tree_view_select(view, p, sel_id, false);
        view.pop();
    }
    view.pop();
}

/// `sqlite3TreeViewSrcList` (`treeview.c:174-260`).
pub fn tree_view_src_list(view: &mut TreeView, p: &Parse, src_id: SrcListId) {
    if src_id.is_null() {
        return;
    }
    let n_src = p.src(src_id).a.len();
    for i in 0..n_src {
        let item = p.src(src_id).a[i].clone();
        let mut line = format!("{{{}:*}} ", item.i_cursor);
        if let Some(ref name) = item.z_name {
            line.push_str(name);
        }
        if let Some(ref alias) = item.z_alias {
            let _ = write!(line, " AS {alias}");
        }
        if item.p_s_tab.nn() {
            let tab = p.tab(item.p_s_tab);
            let _ = write!(
                line,
                " tab='{}' nCol={} used={:x}{}",
                tab.z_name,
                tab.a_col.len(),
                item.col_used,
                if item.rowid_used { "+rowid" } else { "" }
            );
        }
        let jt = i32::from(item.jointype);
        if (jt & (JT_LEFT | JT_RIGHT)) == (JT_LEFT | JT_RIGHT) {
            line.push_str(" FULL-OUTER-JOIN");
        } else if (jt & JT_LEFT) != 0 {
            line.push_str(" LEFT-JOIN");
        } else if (jt & JT_RIGHT) != 0 {
            line.push_str(" RIGHT-JOIN");
        } else if (jt & JT_CROSS) != 0 {
            line.push_str(" CROSS-JOIN");
        }
        if item.is_subquery {
            line.push_str(" isSubquery");
        }
        if item.is_tab_func {
            line.push_str(" isTabFunc");
        }
        if item.is_correlated {
            line.push_str(" isCorrelated");
        }
        if item.is_materialized {
            line.push_str(" isMaterialized");
        }
        if item.via_coroutine {
            line.push_str(" viaCoroutine");
        }
        if item.is_cte {
            line.push_str(" isCte");
        }
        view.item(&line, i + 1 < n_src);

        let mut n = usize::from(item.is_subquery)
            + usize::from(item.is_tab_func)
            + usize::from(item.is_using || item.p_on.nn());
        if item.is_using {
            n -= 1;
            tree_view_id_list(view, p, item.p_using, n > 0, "USING");
        } else if item.p_on.nn() {
            n -= 1;
            view.item("ON", n > 0);
            tree_view_expr(view, p, item.p_on, false);
            view.pop();
        }
        if item.is_subquery
            && let Some(subq) = item.p_subq.as_deref()
        {
            tree_view_select(view, p, subq.p_select, false);
        } else if item.is_tab_func && item.p_func_arg.nn() {
            tree_view_expr_list(view, p, item.p_func_arg, false, "FUNC-ARGS");
        }
        view.pop();
    }
}

/// `sqlite3TreeViewWindow` (`treeview.c`).
pub fn tree_view_window(view: &mut TreeView, p: &Parse, win_id: WindowId, more_to_follow: bool) {
    if win_id.is_null() {
        return;
    }
    let w = p.w(win_id);
    let name = w.z_name.as_deref().unwrap_or("(anon)");
    let p_part = w.p_partition;
    let p_ord = w.p_order_by;
    let p_filt = w.p_filter;
    view.item(&format!("WINDOW {name}"), more_to_follow);
    let mut n = usize::from(p_part.nn()) + usize::from(p_ord.nn()) + usize::from(p_filt.nn());
    if p_part.nn() {
        n -= 1;
        tree_view_expr_list(view, p, p_part, n > 0, "PARTITION-BY");
    }
    if p_ord.nn() {
        n -= 1;
        tree_view_expr_list(view, p, p_ord, n > 0, "ORDER-BY");
    }
    if p_filt.nn() {
        view.item("FILTER", false);
        tree_view_expr(view, p, p_filt, false);
        view.pop();
    }
    view.pop();
}

/// `sqlite3TreeViewUpsert` (`treeview.c`).
pub fn tree_view_upsert(view: &mut TreeView, p: &Parse, upsert_id: UpsertId, more_to_follow: bool) {
    if upsert_id.is_null() {
        return;
    }
    let u = p.up(upsert_id);
    let target = u.p_upsert_target;
    let target_where = u.p_upsert_target_where;
    let set = u.p_upsert_set;
    let where_id = u.p_upsert_where;
    let next_id = u.p_next_upsert;
    view.item("UPSERT", more_to_follow);
    let mut n = usize::from(target.nn())
        + usize::from(target_where.nn())
        + usize::from(set.nn())
        + usize::from(where_id.nn())
        + usize::from(next_id.nn());
    if target.nn() {
        n -= 1;
        tree_view_expr_list(view, p, target, n > 0, "CONFLICT-TARGET");
    }
    if target_where.nn() {
        n -= 1;
        view.item("TARGET-WHERE", n > 0);
        tree_view_expr(view, p, target_where, false);
        view.pop();
    }
    if set.nn() {
        n -= 1;
        tree_view_expr_list(view, p, set, n > 0, "DO-UPDATE-SET");
    }
    if where_id.nn() {
        n -= 1;
        view.item("WHERE", n > 0);
        tree_view_expr(view, p, where_id, false);
        view.pop();
    }
    if next_id.nn() {
        tree_view_upsert(view, p, next_id, false);
    }
    view.pop();
}

/// `sqlite3TreeViewSelect` (`treeview.c:265-380`).
pub fn tree_view_select(view: &mut TreeView, p: &Parse, sel_id: SelectId, more_to_follow: bool) {
    if sel_id.is_null() {
        view.push(more_to_follow);
        view.line("nil-select");
        view.pop();
        return;
    }
    let mut cur = sel_id;
    let mut chain = Vec::new();
    while cur.nn() {
        chain.push(cur);
        cur = p.s(cur).p_prior;
    }
    chain.reverse();

    if chain.len() > 1 {
        view.item("COMPOUND", more_to_follow);
    }
    for (idx, &sid) in chain.iter().enumerate() {
        let s = p.s(sid).clone();
        let more_arm = if chain.len() > 1 {
            idx + 1 < chain.len()
        } else {
            more_to_follow
        };
        let distinct = if (s.sel_flags & SF_Distinct) != 0 {
            " DISTINCT"
        } else {
            ""
        };
        let op_tag = match s.op {
            TK_UNION => "UNION ",
            TK_ALL => "UNION ALL ",
            TK_INTERSECT => "INTERSECT ",
            TK_EXCEPT => "EXCEPT ",
            _ => "",
        };
        view.item(
            &format!(
                "{op_tag}SELECT{distinct} ({}/#{}) selFlags=0x{:x}",
                s.sel_id, sid.0, s.sel_flags
            ),
            more_arm,
        );

        let mut n = usize::from(s.p_with.nn())
            + usize::from(s.p_e_list.nn())
            + usize::from(s.p_src.nn() && !p.src(s.p_src).a.is_empty())
            + usize::from(s.p_where.nn())
            + usize::from(s.p_group_by.nn())
            + usize::from(s.p_having.nn())
            + usize::from(s.p_order_by.nn())
            + usize::from(s.p_limit.nn())
            + usize::from(s.p_win.nn());

        if s.p_with.nn() {
            n -= 1;
            tree_view_with(view, p, s.p_with, n > 0);
        }
        if s.p_e_list.nn() {
            n -= 1;
            tree_view_expr_list(view, p, s.p_e_list, n > 0, "result-set");
        }
        if s.p_src.nn() && !p.src(s.p_src).a.is_empty() {
            n -= 1;
            view.item("FROM", n > 0);
            tree_view_src_list(view, p, s.p_src);
            view.pop();
        }
        if s.p_where.nn() {
            n -= 1;
            view.item("WHERE", n > 0);
            tree_view_expr(view, p, s.p_where, false);
            view.pop();
        }
        if s.p_group_by.nn() {
            n -= 1;
            tree_view_expr_list(view, p, s.p_group_by, n > 0, "GROUPBY");
        }
        if s.p_having.nn() {
            n -= 1;
            view.item("HAVING", n > 0);
            tree_view_expr(view, p, s.p_having, false);
            view.pop();
        }
        if s.p_win.nn() {
            n -= 1;
            tree_view_window(view, p, s.p_win, n > 0);
        }
        if s.p_order_by.nn() {
            n -= 1;
            tree_view_expr_list(view, p, s.p_order_by, n > 0, "ORDERBY");
        }
        if s.p_limit.nn() {
            let lim = p.e(s.p_limit);
            let p_l = lim.p_left;
            let p_r = lim.p_right;
            view.item("LIMIT", false);
            tree_view_expr(view, p, p_l, p_r.nn());
            if p_r.nn() {
                view.item("OFFSET", false);
                tree_view_expr(view, p, p_r, false);
                view.pop();
            }
            view.pop();
        }
        view.pop();
    }
    if chain.len() > 1 {
        view.pop();
    }
}

/// `sqlite3TreeViewExprList` (`treeview.c`).
pub fn tree_view_expr_list(
    view: &mut TreeView,
    p: &Parse,
    list_id: ExprListId,
    more_to_follow: bool,
    title: &str,
) {
    if list_id.is_null() {
        return;
    }
    let n = p.l(list_id).a.len();
    view.item(title, more_to_follow);
    for i in 0..n {
        let item = p.l(list_id).a[i].clone();
        let more = i + 1 < n;
        if let Some(ref alias) = item.z_e_name {
            view.item(&format!("AS {alias}"), more);
            tree_view_expr(view, p, item.p_expr, false);
            view.pop();
        } else {
            tree_view_expr(view, p, item.p_expr, more);
        }
    }
    view.pop();
}

/// `sqlite3TreeViewExpr` (`treeview.c:420-850`).
pub fn tree_view_expr(view: &mut TreeView, p: &Parse, expr_id: ExprId, more_to_follow: bool) {
    if expr_id.is_null() {
        view.push(more_to_follow);
        view.line("nil");
        view.pop();
        return;
    }
    let e = p.e(expr_id).clone();
    let label = match e.op {
        TK_INTEGER => {
            if e.has(EP_IntValue) {
                format!("{}", e.i_value)
            } else {
                e.tok().to_owned()
            }
        }
        TK_FLOAT => e.tok().to_owned(),
        TK_STRING => format!("'{}'", e.tok()),
        TK_NULL => "NULL".to_owned(),
        TK_TRUEFALSE => e.tok().to_owned(),
        TK_ID => format!("ID \"{}\"", e.tok()),
        TK_COLUMN => format!("{{{}:{}}}", e.i_table, e.i_column),
        TK_AGG_COLUMN => format!("AGG{{{}:{}}}", e.i_table, e.i_column),
        TK_VARIABLE => format!("VARIABLE({}, {})", e.i_table, e.tok()),
        TK_FUNCTION => format!("FUNCTION {}", e.tok()),
        TK_AGG_FUNCTION => format!("AGG_FUNCTION {}", e.tok()),
        TK_AND => "AND".to_owned(),
        TK_OR => "OR".to_owned(),
        TK_EQ => "EQ".to_owned(),
        TK_NE => "NE".to_owned(),
        TK_LT => "LT".to_owned(),
        TK_LE => "LE".to_owned(),
        TK_GT => "GT".to_owned(),
        TK_GE => "GE".to_owned(),
        TK_PLUS => "ADD".to_owned(),
        TK_MINUS => "SUB".to_owned(),
        TK_STAR => "MUL".to_owned(),
        TK_SLASH => "DIV".to_owned(),
        TK_REM => "REM".to_owned(),
        TK_CONCAT => "CONCAT".to_owned(),
        TK_IS => "IS".to_owned(),
        TK_ISNULL => "ISNULL".to_owned(),
        TK_NOTNULL => "NOTNULL".to_owned(),
        TK_NOT => "NOT".to_owned(),
        TK_UMINUS => "UMINUS".to_owned(),
        TK_IN => "IN".to_owned(),
        TK_BETWEEN => "BETWEEN".to_owned(),
        TK_CASE => "CASE".to_owned(),
        TK_CAST => format!("CAST({})", e.tok()),
        TK_COLLATE => format!("COLLATE {}", e.tok()),
        TK_DOT => "DOT".to_owned(),
        TK_SELECT => "SELECT-EXPR".to_owned(),
        TK_EXISTS => "EXISTS".to_owned(),
        TK_VECTOR => "VECTOR".to_owned(),
        TK_ASTERISK => "*".to_owned(),
        other => format!("OP({other}) {}", e.tok()),
    };

    view.push(more_to_follow);
    view.line(&label);
    let has_left = e.p_left.nn();
    let has_right = e.p_right.nn();
    let has_x_sel = e.use_x_select() && e.x_select().nn();
    let has_x_list = e.use_x_list() && e.x_list().nn();

    if has_left {
        tree_view_expr(view, p, e.p_left, has_right || has_x_sel || has_x_list);
    }
    if has_right {
        tree_view_expr(view, p, e.p_right, has_x_sel || has_x_list);
    }
    if has_x_sel {
        tree_view_select(view, p, e.x_select(), false);
    } else if has_x_list {
        tree_view_expr_list(view, p, e.x_list(), false, "ARGS");
    }
    view.pop();
}

/// `sqlite3ShowSelectAsSql` (`treeview.c`): reconstruct an approximate SQL view of a `Select`.
pub fn show_select_as_sql(p: &Parse, sel_id: SelectId) -> String {
    if sel_id.is_null() {
        return String::new();
    }
    let s = p.s(sel_id);
    let mut out = String::from("SELECT ");
    if (s.sel_flags & SF_Distinct) != 0 {
        out.push_str("DISTINCT ");
    }
    if s.p_e_list.nn() {
        let list = p.l(s.p_e_list);
        for (i, item) in list.a.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            if let Some(ref alias) = item.z_e_name {
                out.push_str(alias);
            } else {
                let e = p.e(item.p_expr);
                if e.has(EP_IntValue) {
                    let _ = write!(out, "{}", e.i_value);
                } else if !e.tok().is_empty() {
                    out.push_str(e.tok());
                } else {
                    out.push('?');
                }
            }
        }
    }
    if s.p_src.nn() && !p.src(s.p_src).a.is_empty() {
        out.push_str(" FROM ");
        for (i, item) in p.src(s.p_src).a.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(item.z_name.as_deref().unwrap_or("(subquery)"));
            if let Some(ref alias) = item.z_alias {
                let _ = write!(out, " AS {alias}");
            }
        }
    }
    if s.p_where.nn() {
        out.push_str(" WHERE ...");
    }
    if s.p_group_by.nn() {
        out.push_str(" GROUP BY ...");
    }
    if s.p_order_by.nn() {
        out.push_str(" ORDER BY ...");
    }
    if s.p_limit.nn() {
        out.push_str(" LIMIT ...");
    }
    out
}

/// Render a `Select` AST into a `TreeView` string.
pub fn render_select_tree(p: &Parse, sel_id: SelectId) -> String {
    let mut view = TreeView::new();
    tree_view_select(&mut view, p, sel_id, false);
    view.into_string()
}

/// Emit `TREETRACE` output to stdout when `sqliters_types::tree_trace()` matches `mask`.
pub fn trace_select(mask: u32, title: &str, p: &Parse, sel_id: SelectId) {
    let active = sqliters_types::tree_trace();
    if (active & mask) != 0 {
        let mut out = String::new();
        let _ = writeln!(out, "SELECTTRACE 0x{mask:x}: {title}");
        if (active & 0x1000_0000) != 0 {
            let _ = writeln!(out, "SQL: {}", show_select_as_sql(p, sel_id));
        }
        out.push_str(&render_select_tree(p, sel_id));
        print!("{out}");
    }
}
