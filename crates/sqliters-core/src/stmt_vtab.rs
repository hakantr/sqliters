//! The `sqlite_stmt` eponymous-only virtual table (`sqlite/ext/misc/stmt.c`):
//! returns one row per live prepared statement on the database connection
//! (`sqlite3_next_stmt` + `sqlite3_stmt_status`).
#![forbid(unsafe_code)]

use sqliters_types::{
    ErrorCode, Result, SqliteError, StmtVtabRow, Value, VTabHostContext, VTabIndexInfo,
    VirtualCursor, VirtualTable, VirtualTableModule,
};

// Column numbers (ext/misc/stmt.c:83-93)
const STMT_COLUMN_SQL: usize = 0;
const STMT_COLUMN_NCOL: usize = 1;
const STMT_COLUMN_RO: usize = 2;
const STMT_COLUMN_BUSY: usize = 3;
const STMT_COLUMN_NSCAN: usize = 4;
const STMT_COLUMN_NSORT: usize = 5;
const STMT_COLUMN_NAIDX: usize = 6;
const STMT_COLUMN_NSTEP: usize = 7;
const STMT_COLUMN_REPREP: usize = 8;
const STMT_COLUMN_RUN: usize = 9;
const STMT_COLUMN_MEM: usize = 10;

/// The `sqlite_stmt` module (`stmtModule`, `ext/misc/stmt.c:283`): eponymous-only (`xCreate == 0`).
#[derive(Debug, Default, Clone, Copy)]
pub struct StmtVtabModule;

impl VirtualTableModule for StmtVtabModule {
    fn name(&self) -> &str {
        "sqlite_stmt"
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    fn create(&self, _ctx: &mut dyn VTabHostContext, _args: &[String]) -> Result<Box<dyn VirtualTable>> {
        Err(SqliteError::new(ErrorCode::Error, "cannot create a sqlite_stmt virtual table"))
    }

    /// `stmtConnect()` (`ext/misc/stmt.c:72-109`).
    fn connect(&self, ctx: &mut dyn VTabHostContext, _args: &[String]) -> Result<Box<dyn VirtualTable>> {
        ctx.declare_vtab(
            "CREATE TABLE x(sql,ncol,ro,busy,nscan,nsort,naidx,nstep,reprep,run,mem)",
        )?;
        Ok(Box::new(StmtVtabTable))
    }
}

#[derive(Debug, Default)]
struct StmtVtabTable;

impl VirtualTable for StmtVtabTable {
    /// `stmtBestIndex()` (`ext/misc/stmt.c:270-278`).
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        info.estimated_cost = 500.0;
        info.estimated_rows = 500;
        Ok(())
    }

    /// `stmtOpen()` (`ext/misc/stmt.c:122-129`).
    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(StmtVtabCursor { rows: Vec::new(), pos: 0 }))
    }
}

struct StmtVtabCursor {
    rows: Vec<StmtVtabRow>,
    pos: usize,
}

impl VirtualCursor for StmtVtabCursor {
    /// `stmtFilter()` (`ext/misc/stmt.c:205-263`).
    fn filter(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        _idx_num: i32,
        _idx_str: Option<&str>,
        _args: &[Value],
    ) -> Result<()> {
        self.rows = ctx.stmt_vtab_rows();
        self.pos = 0;
        Ok(())
    }

    /// `stmtNext()` (`ext/misc/stmt.c:154-160`).
    fn next(&mut self) -> Result<()> {
        if self.pos < self.rows.len() {
            self.pos += 1;
        }
        Ok(())
    }

    /// `stmtEof()` (`ext/misc/stmt.c:195-198`).
    fn eof(&self) -> bool {
        self.pos >= self.rows.len()
    }

    /// `stmtColumn()` (`ext/misc/stmt.c:166-179`).
    fn column(&self, col_idx: usize) -> Result<Value> {
        let Some(row) = self.rows.get(self.pos) else {
            return Ok(Value::Null);
        };
        Ok(match col_idx {
            STMT_COLUMN_SQL => match &row.sql {
                Some(s) => Value::Text(s.clone()),
                None => Value::Null,
            },
            STMT_COLUMN_NCOL => Value::Integer(i64::from(row.ncol)),
            STMT_COLUMN_RO => Value::Integer(i64::from(row.ro)),
            STMT_COLUMN_BUSY => Value::Integer(i64::from(row.busy)),
            STMT_COLUMN_NSCAN => Value::Integer(i64::from(row.nscan)),
            STMT_COLUMN_NSORT => Value::Integer(i64::from(row.nsort)),
            STMT_COLUMN_NAIDX => Value::Integer(i64::from(row.naidx)),
            STMT_COLUMN_NSTEP => Value::Integer(i64::from(row.nstep)),
            STMT_COLUMN_REPREP => Value::Integer(i64::from(row.reprep)),
            STMT_COLUMN_RUN => Value::Integer(i64::from(row.run)),
            STMT_COLUMN_MEM => Value::Integer(i64::from(row.mem)),
            _ => Value::Null,
        })
    }

    /// `stmtRowid()` (`ext/misc/stmt.c:185-189`).
    fn rowid(&self) -> Result<i64> {
        Ok((self.pos + 1) as i64)
    }
}
