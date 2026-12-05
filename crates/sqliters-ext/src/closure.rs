//! `transitive_closure` virtual table (`ext/misc/closure.c`, registered only when compiled
//! with `SQLITE_TEST`, as testfixture is): the closure of a parent/child relation held in an
//! ordinary table.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, VecDeque};

use sqliters_types::{
    ErrorCode, Result, SqliteError, VTabConstraintOp, VTabHostContext, VTabIndexInfo, Value,
    VirtualCursor, VirtualTable, VirtualTableModule,
};

const CLOSURE_COL_ID: i32 = 0;
const CLOSURE_COL_DEPTH: i32 = 1;
const CLOSURE_COL_ROOT: i32 = 2;
const CLOSURE_COL_TABLENAME: i32 = 3;
const CLOSURE_COL_IDCOLUMN: i32 = 4;
const CLOSURE_COL_PARENTCOLUMN: i32 = 5;

/// `closureDequote()`: strips `[]`, `''`, `""` or backquotes from a name (a doubled quote
/// character, or the character after the quote, is kept).
fn dequote(z: &str) -> String {
    let bytes = z.as_bytes();
    let mut q = bytes.first().copied().unwrap_or(0);
    if q != b'[' && q != b'\'' && q != b'"' && q != b'`' {
        return z.to_owned();
    }
    if q == b'[' {
        q = b']';
    }
    let mut out = Vec::new();
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] == q {
            i += 1;
        }
        // (the C loop copies zIn[iIn] after the skip, the terminator included at the end)
        out.push(bytes.get(i).copied().unwrap_or(0));
        i += 1;
    }
    if let Some(nul) = out.iter().position(|&b| b == 0) {
        out.truncate(nul);
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `closureValueOfKey()`: the text after `KEY = ` when `z` begins with that.
fn value_of_key<'a>(key: &str, z: &'a str) -> Option<&'a str> {
    if z.len() < key.len() + 1 || !z.starts_with(key) {
        return None;
    }
    let rest = z[key.len()..].trim_start_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c'));
    let rest = rest.strip_prefix('=')?;
    Some(rest.trim_start_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')))
}

/// The `transitive_closure` module.
pub struct ClosureModule;

impl ClosureModule {
    /// `closureConnect()`
    fn connect_impl(ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        let (mut table, mut id_col, mut parent_col) = (None, None, None);
        let self_name = ctx.table_name().to_owned();
        for arg in args {
            if let Some(v) = value_of_key("tablename", arg) {
                let t = dequote(v);
                if t.eq_ignore_ascii_case(&self_name) {
                    return Err(SqliteError::new(ErrorCode::Error, "self-referential closure table"));
                }
                table = Some(t);
            } else if let Some(v) = value_of_key("idcolumn", arg) {
                id_col = Some(dequote(v));
            } else if let Some(v) = value_of_key("parentcolumn", arg) {
                parent_col = Some(dequote(v));
            } else {
                return Err(SqliteError::new(ErrorCode::Error, format!("unrecognized argument: [{arg}]\n")));
            }
        }
        ctx.declare_vtab(
            "CREATE TABLE x(id,depth,root HIDDEN,tablename HIDDEN,idcolumn HIDDEN,parentcolumn HIDDEN)",
        )?;
        Ok(Box::new(ClosureTable { table, id_col, parent_col }))
    }
}

impl VirtualTableModule for ClosureModule {
    fn name(&self) -> &str {
        "transitive_closure"
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn create(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        Self::connect_impl(ctx, args)
    }

    fn connect(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        Self::connect_impl(ctx, args)
    }
}

/// `struct closure_vtab`
struct ClosureTable {
    table: Option<String>,
    id_col: Option<String>,
    parent_col: Option<String>,
}

impl VirtualTable for ClosureTable {
    /// `closureBestIndex()`
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        let mut i_plan = 0i32;
        let mut idx = 1usize;
        let mut r_cost = 10_000_000.0f64;
        for (i, c) in info.constraints.iter().enumerate() {
            if !c.usable {
                continue;
            }
            let usage = &mut info.constraint_usage[i];
            if i_plan & 1 == 0 && c.i_column == CLOSURE_COL_ROOT && c.op == VTabConstraintOp::Eq {
                i_plan |= 1;
                usage.argv_index = 1;
                usage.omit = true;
                r_cost /= 100.0;
            }
            if i_plan & 0x0000f0 == 0
                && c.i_column == CLOSURE_COL_DEPTH
                && matches!(c.op, VTabConstraintOp::Lt | VTabConstraintOp::Le | VTabConstraintOp::Eq)
            {
                i_plan |= (idx as i32) << 4;
                idx += 1;
                usage.argv_index = idx;
                if c.op == VTabConstraintOp::Lt {
                    i_plan |= 0x000002;
                }
                r_cost /= 5.0;
            }
            if i_plan & 0x000f00 == 0 && c.i_column == CLOSURE_COL_TABLENAME && c.op == VTabConstraintOp::Eq {
                i_plan |= (idx as i32) << 8;
                idx += 1;
                usage.argv_index = idx;
                usage.omit = true;
                r_cost /= 5.0;
            }
            if i_plan & 0x00f000 == 0 && c.i_column == CLOSURE_COL_IDCOLUMN && c.op == VTabConstraintOp::Eq {
                i_plan |= (idx as i32) << 12;
                idx += 1;
                usage.argv_index = idx;
                usage.omit = true;
            }
            if i_plan & 0x0f0000 == 0 && c.i_column == CLOSURE_COL_PARENTCOLUMN && c.op == VTabConstraintOp::Eq {
                i_plan |= (idx as i32) << 16;
                idx += 1;
                usage.argv_index = idx;
                usage.omit = true;
            }
        }
        if (self.table.is_none() && i_plan & 0x000f00 == 0)
            || (self.id_col.is_none() && i_plan & 0x00f000 == 0)
            || (self.parent_col.is_none() && i_plan & 0x0f0000 == 0)
        {
            // All of tablename, idcolumn, and parentcolumn must be specified in either the
            // CREATE VIRTUAL TABLE or in the WHERE clause constraints or else the result is an
            // empty set.
            i_plan = 0;
        }
        if i_plan & 1 == 0 {
            // No usable "root=?" term: clear any argvIndex already set (it would be an
            // "xBestIndex malfunction" since they are not contiguous from 1).
            r_cost *= 1e30;
            for usage in &mut info.constraint_usage {
                usage.argv_index = 0;
            }
            i_plan = 0;
        }
        info.idx_num = i_plan;
        if info.order_by.len() == 1 && info.order_by[0].i_column == CLOSURE_COL_ID && !info.order_by[0].desc {
            info.order_by_consumed = true;
        }
        info.estimated_cost = r_cost;
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(ClosureCursor {
            vtab_table: self.table.clone(),
            vtab_id_col: self.id_col.clone(),
            vtab_parent_col: self.parent_col.clone(),
            table: None,
            id_col: None,
            parent_col: None,
            rows: Vec::new(),
            pos: 0,
        }))
    }
}

/// `struct closure_cursor`
struct ClosureCursor {
    vtab_table: Option<String>,
    vtab_id_col: Option<String>,
    vtab_parent_col: Option<String>,
    /// The names the WHERE clause overrides (`zTableName`, `zIdColumn`, `zParentColumn`)
    table: Option<String>,
    id_col: Option<String>,
    parent_col: Option<String>,
    /// The closure in ascending id order: (id, generation), what `pClosure` walks
    rows: Vec<(i64, i64)>,
    pos: usize,
}

/// `"%w"`
fn w(s: &str) -> String {
    s.replace('"', "\"\"")
}

impl VirtualCursor for ClosureCursor {
    /// `closureFilter()`: a breadth-first walk from the root through the parent relation.
    fn filter(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        // closureClearCursor()
        self.table = None;
        self.id_col = None;
        self.parent_col = None;
        self.rows.clear();
        self.pos = 0;
        if idx_num & 1 == 0 {
            // No root=$root in the WHERE clause.  Return an empty set
            return Ok(());
        }
        // (argv[N]: the plan stores N, the index the argument was given minus one)
        let arg = |n: i32| args.get(n as usize).cloned().unwrap_or(Value::Null);
        let i_root = arg(0).to_integer_lossy();
        let mut mx_gen = 999_999_999i64;
        if idx_num & 0x000f0 != 0 {
            mx_gen = arg((idx_num >> 4) & 0x0f).to_integer_lossy();
            if idx_num & 0x00002 != 0 {
                mx_gen -= 1;
            }
        }
        let text = |v: Value| if v.is_null() { None } else { Some(v.to_text_lossy()) };
        if idx_num & 0x00f00 != 0 {
            self.table = text(arg((idx_num >> 8) & 0x0f));
        }
        if idx_num & 0x0f000 != 0 {
            self.id_col = text(arg((idx_num >> 12) & 0x0f));
        }
        if idx_num & 0xf0000 != 0 {
            self.parent_col = text(arg((idx_num >> 16) & 0x0f));
        }
        let table = self.table.clone().or_else(|| self.vtab_table.clone()).unwrap_or_default();
        let id_col = self.id_col.clone().or_else(|| self.vtab_id_col.clone()).unwrap_or_default();
        let parent_col = self.parent_col.clone().or_else(|| self.vtab_parent_col.clone()).unwrap_or_default();
        let sql = format!(
            "SELECT \"{}\".\"{}\" FROM \"{}\" WHERE \"{}\".\"{}\"=?1",
            w(&table), w(&id_col), w(&table), w(&table), w(&parent_col)
        );
        let mut closure: BTreeMap<i64, i64> = BTreeMap::new();
        let mut queue: VecDeque<(i64, i64)> = VecDeque::new();
        closure.insert(i_root, 0);
        queue.push_back((i_root, 0));
        let mut first = true;
        while let Some((id, generation)) = queue.pop_front() {
            if generation >= mx_gen {
                continue;
            }
            // (sqlite3_prepare_v2() fails once, before the walk, with the connection's error;
            // an error while stepping only ends that node's rows)
            let rows = match ctx.query_sql(&sql, &[Value::Integer(id)]) {
                Ok(rows) => rows,
                Err(e) if first => return Err(e),
                Err(_) => Vec::new(),
            };
            first = false;
            for row in rows {
                if let Some(Value::Integer(new)) = row.first()
                    && !closure.contains_key(new)
                {
                    closure.insert(*new, generation + 1);
                    queue.push_back((*new, generation + 1));
                }
            }
        }
        self.rows = closure.into_iter().collect();
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.pos += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.pos >= self.rows.len()
    }

    /// `closureColumn()`
    fn column(&self, col_idx: usize) -> Result<Value> {
        let (id, generation) = self.rows[self.pos];
        Ok(match col_idx as i32 {
            CLOSURE_COL_ID => Value::Integer(id),
            CLOSURE_COL_DEPTH => Value::Integer(generation),
            CLOSURE_COL_ROOT => Value::Null,
            CLOSURE_COL_TABLENAME => self.table.as_ref().or(self.vtab_table.as_ref()).map_or(Value::Null, |s| Value::Text(s.clone())),
            CLOSURE_COL_IDCOLUMN => self.id_col.as_ref().or(self.vtab_id_col.as_ref()).map_or(Value::Null, |s| Value::Text(s.clone())),
            CLOSURE_COL_PARENTCOLUMN => self
                .parent_col
                .as_ref()
                .or(self.vtab_parent_col.as_ref())
                .map_or(Value::Null, |s| Value::Text(s.clone())),
            _ => Value::Null,
        })
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.rows[self.pos].0)
    }
}
