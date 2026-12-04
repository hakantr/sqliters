//! `explain` eponymous virtual table (`ext/misc/explain.c`): the rows of `EXPLAIN <sql>` as a
//! table, `SELECT * FROM explain('SELECT 1') WHERE opcode='OpenRead'`.
#![forbid(unsafe_code)]

use sqliters_types::{
    ErrorCode, Result, SqliteError, VTabConstraintOp, VTabHostContext, VTabIndexInfo, Value,
    VirtualCursor, VirtualTable, VirtualTableModule,
};

/// `EXPLN_COLUMN_SQL`: the hidden column that holds the SQL to explain.
const EXPLN_COLUMN_SQL: i32 = 8;

/// The `explain` module (`sqlite3ExplainVtabInit`).
pub struct ExplainModule;

impl VirtualTableModule for ExplainModule {
    fn name(&self) -> &str {
        "explain"
    }

    // (xCreate is 0 in explainModule: eponymous-only)
    fn is_eponymous(&self) -> bool {
        true
    }

    fn is_eponymous_only(&self) -> bool {
        true
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn create(&self, _ctx: &mut dyn VTabHostContext, _args: &[String]) -> Result<Box<dyn VirtualTable>> {
        Err(SqliteError::new(ErrorCode::Error, "no such module: explain"))
    }

    /// `explainConnect()`
    fn connect(&self, ctx: &mut dyn VTabHostContext, _args: &[String]) -> Result<Box<dyn VirtualTable>> {
        ctx.declare_vtab("CREATE TABLE x(addr,opcode,p1,p2,p3,p4,p5,comment,sql HIDDEN)")?;
        Ok(Box::new(ExplainTable))
    }
}

struct ExplainTable;

impl VirtualTable for ExplainTable {
    /// `explainBestIndex()`
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        let mut idx = None; // a usable == constraint against SQL
        let mut unusable = false; // unusable constraints on SQL
        info.estimated_rows = 500;
        for (i, c) in info.constraints.iter().enumerate() {
            if c.i_column != EXPLN_COLUMN_SQL {
                continue;
            }
            if !c.usable {
                unusable = true;
            } else if c.op == VTabConstraintOp::Eq {
                idx = Some(i);
            }
        }
        if let Some(i) = idx {
            info.estimated_cost = 10.0;
            info.idx_num = 1;
            info.constraint_usage[i].argv_index = 1;
            info.constraint_usage[i].omit = true;
        } else if unusable {
            // Do not allow this plan to continue forward.
            return Err(SqliteError::new(ErrorCode::Constraint, ErrorCode::Constraint.as_str()));
        }
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(ExplainCursor { sql: None, rows: Vec::new(), pos: 0 }))
    }
}

/// `struct explain_cursor`
struct ExplainCursor {
    /// `zSql`: the SQL being explained
    sql: Option<String>,
    /// The rows `sqlite3_step(pExplain)` returns
    rows: Vec<Vec<Value>>,
    pos: usize,
}

impl VirtualCursor for ExplainCursor {
    /// `explainFilter()`: `argv[0]` is the SQL statement that is to be explained.
    fn filter(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        _idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        self.rows.clear();
        self.pos = 0;
        let Some(Value::Text(sql)) = args.first() else {
            self.sql = None;
            return Ok(());
        };
        self.sql = Some(sql.clone());
        match ctx.query_sql(&format!("EXPLAIN {sql}"), &[]) {
            Ok(rows) => {
                self.rows = rows;
                Ok(())
            }
            Err(e) => {
                self.sql = None;
                Err(e)
            }
        }
    }

    fn next(&mut self) -> Result<()> {
        self.pos += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.pos >= self.rows.len()
    }

    /// `explainColumn()`
    fn column(&self, col_idx: usize) -> Result<Value> {
        if col_idx as i32 == EXPLN_COLUMN_SQL {
            return Ok(self.sql.clone().map_or(Value::Null, Value::Text));
        }
        Ok(self.rows.get(self.pos).and_then(|row| row.get(col_idx)).cloned().unwrap_or(Value::Null))
    }

    /// `explainRowid()`: `sqlite3_column_int64(pExplain, 0)`
    fn rowid(&self) -> Result<i64> {
        Ok(self.rows.get(self.pos).and_then(|row| row.first()).map_or(0, Value::to_integer_lossy))
    }
}
