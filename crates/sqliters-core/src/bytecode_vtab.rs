//! Port of `sqlite/src/vdbevtab.c` (`SQLITE_ENABLE_BYTECODE_VTAB`):
//! the `bytecode` and `tables_used` eponymous-only virtual tables.
#![forbid(unsafe_code)]
#![allow(non_upper_case_globals)]

use sqliters_types::{
    ErrorCode, Result, RuntimePointer, SqliteError, VTabConstraintOp, VTabHostContext,
    VTabIndexInfo, Value, VirtualCursor, VirtualTable, VirtualTableModule,
};

/// `bytecodevtabModule` (`sqlite/src/vdbevtab.c:448-475`): eponymous-only (`xCreate == 0`).
#[derive(Debug, Clone, Copy)]
pub struct BytecodeVtabModule {
    is_tables_used: bool,
}

impl BytecodeVtabModule {
    pub const fn bytecode() -> Self {
        Self { is_tables_used: false }
    }

    pub const fn tables_used() -> Self {
        Self { is_tables_used: true }
    }
}

impl VirtualTableModule for BytecodeVtabModule {
    fn name(&self) -> &str {
        if self.is_tables_used {
            "tables_used"
        } else {
            "bytecode"
        }
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    fn create(
        &self,
        _ctx: &mut dyn VTabHostContext,
        _args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        Err(SqliteError::new(
            ErrorCode::Error,
            format!("cannot create a {} virtual table", self.name()),
        ))
    }

    /// `bytecodevtabConnect()` (`sqlite/src/vdbevtab.c:48-99`).
    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        _args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        let schema = if self.is_tables_used {
            "CREATE TABLE x(\
             type TEXT,\
             schema TEXT,\
             name TEXT,\
             wr INT,\
             subprog TEXT,\
             stmt HIDDEN\
             );"
        } else {
            "CREATE TABLE x(\
             addr INT,\
             opcode TEXT,\
             p1 INT,\
             p2 INT,\
             p3 INT,\
             p4 TEXT,\
             p5 INT,\
             comment TEXT,\
             subprog TEXT,\
             nexec INT,\
             ncycle INT,\
             stmt HIDDEN\
             );"
        };
        ctx.declare_vtab(schema)?;
        Ok(Box::new(BytecodeVtabTable {
            is_tables_used: self.is_tables_used,
        }))
    }
}

#[derive(Debug, Clone, Copy)]
struct BytecodeVtabTable {
    is_tables_used: bool,
}

impl VirtualTable for BytecodeVtabTable {
    /// `bytecodevtabBestIndex()` (`sqlite/src/vdbevtab.c:415-446`).
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        let i_subprog_col = if self.is_tables_used { 4 } else { 8 };
        let i_stmt_col = if self.is_tables_used { 5 } else { 11 };
        info.estimated_cost = 100.0;
        info.estimated_rows = 100;
        info.idx_num = 0;
        let mut has_stmt = false;
        for (i, c) in info.constraints.iter().enumerate() {
            if !c.usable {
                continue;
            }
            if c.op == VTabConstraintOp::Eq && c.i_column == i_stmt_col && !has_stmt {
                // Use only the first stmt=? constraint. SQLite checks any others.
                has_stmt = true;
                info.constraint_usage[i].omit = true;
                info.constraint_usage[i].argv_index = 1;
            }
            if c.op == VTabConstraintOp::IsNull && c.i_column == i_subprog_col {
                info.constraint_usage[i].omit = true;
                info.idx_num = 1;
            }
        }
        if !has_stmt {
            return Err(SqliteError::new(
                ErrorCode::Constraint,
                "constraint failed",
            ));
        }
        Ok(())
    }

    /// `bytecodevtabOpen()` (`sqlite/src/vdbevtab.c:112-121`).
    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(BytecodeVtabCursor {
            is_tables_used: self.is_tables_used,
            rows: Vec::new(),
            pos: 0,
            arg_val: Value::Null,
            arg_ptr: None,
        }))
    }
}

struct BytecodeVtabCursor {
    is_tables_used: bool,
    rows: Vec<(i64, Vec<Value>)>,
    pos: usize,
    arg_val: Value,
    arg_ptr: Option<RuntimePointer>,
}

impl VirtualCursor for BytecodeVtabCursor {
    fn set_arg_pointers(&mut self, pointers: &[Option<RuntimePointer>]) {
        self.arg_ptr = pointers.first().and_then(Clone::clone);
    }

    /// `bytecodevtabFilter()` (`sqlite/src/vdbevtab.c:366-409`).
    fn filter(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        self.rows.clear();
        self.pos = 0;
        let show_subprograms = idx_num == 0;
        let arg = args.first().cloned().unwrap_or(Value::Null);
        let ptr = self.arg_ptr.take();
        self.arg_val = arg.clone();

        let fetched = match &arg {
            Value::Text(sql) => {
                ctx.bytecode_vtab_rows(sql, self.is_tables_used, show_subprograms)?
            }
            Value::RawText(raw) => {
                let sql = String::from_utf8_lossy(raw);
                ctx.bytecode_vtab_rows(&sql, self.is_tables_used, show_subprograms)?
            }
            _ => match ptr.as_ref() {
                Some(p) => {
                    ctx.bytecode_vtab_rows_from_pointer(p, self.is_tables_used, show_subprograms)?
                }
                None => None,
            },
        };

        let Some(rows) = fetched else {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!(
                    "argument to {}() is not a valid SQL statement",
                    if self.is_tables_used {
                        "tables_used"
                    } else {
                        "bytecode"
                    }
                ),
            ));
        };
        self.rows = rows;
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        if self.pos < self.rows.len() {
            self.pos += 1;
        }
        Ok(())
    }

    fn eof(&self) -> bool {
        self.pos >= self.rows.len()
    }

    fn column(&self, col_idx: usize) -> Result<Value> {
        let Some((_, cols)) = self.rows.get(self.pos) else {
            return Ok(Value::Null);
        };
        let stmt_col = if self.is_tables_used { 5 } else { 11 };
        if col_idx == stmt_col {
            return Ok(self.arg_val.clone());
        }
        Ok(cols.get(col_idx).cloned().unwrap_or(Value::Null))
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.rows.get(self.pos).map_or(0, |(id, _)| *id))
    }
}

/// Format all output rows of `bytecode()` or `tables_used()` (`vdbevtab.c:195-343`).
pub(crate) fn format_rows(
    db_set: &crate::db_set::DatabaseSet,
    prog: &sqliters_vdbe::vdbeaux::Program,
    is_tables_used: bool,
    show_subprograms: bool,
) -> Vec<(i64, Vec<Value>)> {
    use sqliters_vdbe::opcodes::{OPCODE_NAME, OP_Clear, OP_Destroy, OP_OpenWrite};
    use sqliters_vdbe::vdbeaux::sqlite3_vdbe_display_p4_bytes;

    let items = prog.list_bytecode_rows(show_subprograms, is_tables_used);
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let subprog_val = match item.subprog {
            Some(s) => Value::Text(s),
            None => Value::Null,
        };
        if is_tables_used {
            let (i_root, i_db) = match item.op.opcode {
                OP_Clear => (item.op.p1 as u32, item.op.p2 as usize),
                OP_Destroy => (item.op.p1 as u32, item.op.p3 as usize),
                _ => (item.op.p2 as u32, item.op.p3 as usize),
            };
            let mut z_type: Option<&'static str> = None;
            let mut z_schema: Option<String> = None;
            let mut z_name: Option<String> = None;
            if let Some(slot) = db_set.slot(crate::DatabaseId(i_db)) {
                z_schema = Some(slot.name.clone());
                if i_root == 1 {
                    z_type = Some("table");
                    z_name = Some(if i_db == 1 {
                        "sqlite_temp_master".to_owned()
                    } else {
                        "sqlite_master".to_owned()
                    });
                } else {
                    for t in &slot.schema.tables {
                        if t.root_pgno == i_root {
                            z_type = Some("table");
                            z_name = Some(t.name.clone());
                            break;
                        }
                    }
                    if z_name.is_none() {
                        for idx in &slot.schema.indexes {
                            if idx.root_pgno == i_root {
                                z_type = Some("index");
                                z_name = Some(idx.name.clone());
                            }
                        }
                    }
                }
            }
            let wr = i64::from(matches!(
                item.op.opcode,
                OP_OpenWrite | OP_Clear | OP_Destroy
            ));
            out.push((
                item.rowid,
                vec![
                    z_type.map_or(Value::Null, |s| Value::Text(s.to_owned())),
                    z_schema.map_or(Value::Null, Value::Text),
                    z_name.map_or(Value::Null, Value::Text),
                    Value::Integer(wr),
                    subprog_val,
                ],
            ));
        } else {
            let p4_val = match sqlite3_vdbe_display_p4_bytes(&item.op) {
                Some(b) => match String::from_utf8(b) {
                    Ok(s) => Value::Text(s),
                    Err(e) => Value::Blob(e.into_bytes()),
                },
                None => Value::Null,
            };
            #[cfg(feature = "stmt-scanstatus")]
            let (nexec, ncycle) = if subprog_val.is_null() {
                (
                    prog.scan_counters.exec_at(item.addr),
                    prog.scan_counters.cycle_at(item.addr),
                )
            } else {
                (0, 0)
            };
            #[cfg(not(feature = "stmt-scanstatus"))]
            let (nexec, ncycle) = (0, 0);
            let comment_val = if sqliters_types::explain_comments_enabled() {
                let p4_str = match &p4_val {
                    Value::Text(s) => s.as_str(),
                    _ => "",
                };
                match sqliters_vdbe::vdbeaux::sqlite3_vdbe_display_comment(
                    &item.op,
                    p4_str,
                    item.z_comment.as_deref(),
                ) {
                    Some(c) => Value::Text(c),
                    None => Value::Null,
                }
            } else {
                Value::Null
            };
            out.push((
                item.rowid,
                vec![
                    Value::Integer(i64::from(item.addr)),
                    Value::Text(OPCODE_NAME[item.op.opcode as usize].to_owned()),
                    Value::Integer(i64::from(item.op.p1)),
                    Value::Integer(i64::from(item.op.p2)),
                    Value::Integer(i64::from(item.op.p3)),
                    p4_val,
                    Value::Integer(i64::from(item.op.p5)),
                    comment_val,
                    subprog_val,
                    Value::Integer(nexec),
                    Value::Integer(ncycle),
                ],
            ));
        }
    }
    out
}

#[cfg(all(test, feature = "bytecode-vtab"))]
mod tests {
    use crate::Connection;
    use sqliters_types::Value;

    #[test]
    fn bytecode_and_tables_used_basic_and_errors() {
        let conn = Connection::open_in_memory().expect("open");
        conn.execute_batch(
            "CREATE TABLE t1(a INT PRIMARY KEY, b TEXT);
             CREATE INDEX i1 ON t1(b);
             CREATE TABLE log(x);
             CREATE TRIGGER tr1 AFTER INSERT ON t1 BEGIN INSERT INTO log VALUES(new.a); END;",
        )
        .expect("schema");

        // bytecode() basic SQL text
        let res = conn
            .query("SELECT opcode, subprog FROM bytecode('SELECT 1+2')", &[])
            .expect("bytecode query");
        assert!(res.rows.iter().any(|r| r[0] == Value::Text("Init".to_owned())));
        assert!(res.rows.iter().any(|r| r[0] == Value::Text("Add".to_owned())));
        assert!(res.rows.iter().all(|r| r[1] == Value::Null));

        // tables_used() with table + index
        let res = conn
            .query("SELECT type, schema, name, wr, subprog FROM tables_used('SELECT * FROM t1 WHERE b=1')", &[])
            .expect("tables_used query");
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.rows[0][0], Value::Text("table".to_owned()));
        assert_eq!(res.rows[0][1], Value::Text("main".to_owned()));
        assert_eq!(res.rows[0][2], Value::Text("t1".to_owned()));
        assert_eq!(res.rows[0][3], Value::Integer(0));
        assert_eq!(res.rows[0][4], Value::Null);
        assert_eq!(res.rows[1][0], Value::Text("index".to_owned()));
        assert_eq!(res.rows[1][1], Value::Text("main".to_owned()));
        assert_eq!(res.rows[1][2], Value::Text("i1".to_owned()));
        assert_eq!(res.rows[1][3], Value::Integer(0));
        assert_eq!(res.rows[1][4], Value::Null);

        // Trigger subprogram appears by default, omitted with subprog IS NULL
        let rows_all = conn
            .query(
                "SELECT name, wr, subprog FROM tables_used('INSERT INTO t1 VALUES(1, ''x'')') ORDER BY subprog NULLS FIRST, name",
                &[],
            )
            .expect("tables_used trigger");
        assert!(rows_all
            .rows
            .iter()
            .any(|r| r[0] == Value::Text("log".to_owned()) && r[2] == Value::Text("TRIGGER tr1".to_owned())));

        let rows_main_only = conn
            .query(
                "SELECT name, subprog FROM tables_used('INSERT INTO t1 VALUES(1, ''x'')') WHERE subprog IS NULL",
                &[],
            )
            .expect("tables_used subprog is null");
        assert!(rows_main_only.rows.iter().all(|r| r[1] == Value::Null));
        assert!(!rows_main_only.rows.iter().any(|r| r[0] == Value::Text("log".to_owned())));

        // Invalid SQL statement error matches C vdbevtab.c:366
        let err = conn
            .query("SELECT * FROM bytecode('NOT VALID SQL')", &[])
            .expect_err("invalid sql must error");
        assert_eq!(err.message, "argument to bytecode() is not a valid SQL statement");

        // Multiple conflicting stmt=? constraints yield 0 rows (vdbevtab.c:186)
        let res = conn
            .query(
                "SELECT count(*) FROM bytecode('SELECT 1') WHERE stmt='SELECT 1' AND stmt='SELECT 2'",
                &[],
            )
            .expect("multi stmt");
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0][0], Value::Integer(0));
    }
}
