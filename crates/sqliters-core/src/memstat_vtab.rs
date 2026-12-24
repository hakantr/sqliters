//! The `sqlite_memstat` eponymous-only virtual table (`sqlite/ext/misc/memstat.c:1-435`):
//! exposes `sqlite3_status64()` and `sqlite3_db_status()` counters as rows
//! `(name, schema, value, hiwtr)`.
#![forbid(unsafe_code)]

use sqliters_types::membudget;
use sqliters_types::{
    ErrorCode, Result, SqliteError, Value, VTabHostContext, VTabIndexInfo, VirtualCursor,
    VirtualTable, VirtualTableModule,
};

// Column numbers (`ext/misc/memstat.c:75-78`)
const MSV_COLUMN_NAME: usize = 0;
const MSV_COLUMN_SCHEMA: usize = 1;
const MSV_COLUMN_VALUE: usize = 2;
const MSV_COLUMN_HIWTR: usize = 3;

// Interface types (`ext/misc/memstat.c:171-173`)
const MSV_GSTAT: u8 = 0;
const MSV_DB: u8 = 1;

// `SQLITE_DBSTATUS_*` opcodes (`sqlite.h`)
const SQLITE_DBSTATUS_LOOKASIDE_USED: i32 = 0;
const SQLITE_DBSTATUS_CACHE_USED: i32 = 1;
const SQLITE_DBSTATUS_SCHEMA_USED: i32 = 2;
const SQLITE_DBSTATUS_STMT_USED: i32 = 3;
const SQLITE_DBSTATUS_LOOKASIDE_HIT: i32 = 4;
const SQLITE_DBSTATUS_LOOKASIDE_MISS_SIZE: i32 = 5;
const SQLITE_DBSTATUS_LOOKASIDE_MISS_FULL: i32 = 6;
const SQLITE_DBSTATUS_CACHE_HIT: i32 = 7;
const SQLITE_DBSTATUS_CACHE_MISS: i32 = 8;
const SQLITE_DBSTATUS_CACHE_WRITE: i32 = 9;
const SQLITE_DBSTATUS_DEFERRED_FKS: i32 = 10;
const SQLITE_DBSTATUS_CACHE_USED_SHARED: i32 = 11;
const SQLITE_DBSTATUS_CACHE_SPILL: i32 = 12;

struct MemstatColumn {
    name: &'static str,
    e_type: u8,
    /// Bitmask of NULL columns: bit 1 (`2`) = schema, bit 2 (`4`) = value, bit 3 (`8`) = hiwtr.
    m_null: u8,
    e_op: i32,
}

/// `aMemstatColumn[]` (`ext/misc/memstat.c:186-210`).
const MEMSTAT_COLUMNS: &[MemstatColumn] = &[
    MemstatColumn {
        name: "MEMORY_USED",
        e_type: MSV_GSTAT,
        m_null: 2,
        e_op: membudget::STATUS_MEMORY_USED,
    },
    MemstatColumn {
        name: "MALLOC_SIZE",
        e_type: MSV_GSTAT,
        m_null: 6,
        e_op: membudget::STATUS_MALLOC_SIZE,
    },
    MemstatColumn {
        name: "MALLOC_COUNT",
        e_type: MSV_GSTAT,
        m_null: 2,
        e_op: membudget::STATUS_MALLOC_COUNT,
    },
    MemstatColumn {
        name: "PAGECACHE_USED",
        e_type: MSV_GSTAT,
        m_null: 2,
        e_op: membudget::STATUS_PAGECACHE_USED,
    },
    MemstatColumn {
        name: "PAGECACHE_OVERFLOW",
        e_type: MSV_GSTAT,
        m_null: 2,
        e_op: membudget::STATUS_PAGECACHE_OVERFLOW,
    },
    MemstatColumn {
        name: "PAGECACHE_SIZE",
        e_type: MSV_GSTAT,
        m_null: 6,
        e_op: membudget::STATUS_PAGECACHE_SIZE,
    },
    MemstatColumn {
        name: "PARSER_STACK",
        e_type: MSV_GSTAT,
        m_null: 6,
        e_op: membudget::STATUS_PARSER_STACK,
    },
    MemstatColumn {
        name: "DB_LOOKASIDE_USED",
        e_type: MSV_DB,
        m_null: 2,
        e_op: SQLITE_DBSTATUS_LOOKASIDE_USED,
    },
    MemstatColumn {
        name: "DB_LOOKASIDE_HIT",
        e_type: MSV_DB,
        m_null: 6,
        e_op: SQLITE_DBSTATUS_LOOKASIDE_HIT,
    },
    MemstatColumn {
        name: "DB_LOOKASIDE_MISS_SIZE",
        e_type: MSV_DB,
        m_null: 6,
        e_op: SQLITE_DBSTATUS_LOOKASIDE_MISS_SIZE,
    },
    MemstatColumn {
        name: "DB_LOOKASIDE_MISS_FULL",
        e_type: MSV_DB,
        m_null: 6,
        e_op: SQLITE_DBSTATUS_LOOKASIDE_MISS_FULL,
    },
    MemstatColumn {
        name: "DB_CACHE_USED",
        e_type: MSV_DB,
        m_null: 10,
        e_op: SQLITE_DBSTATUS_CACHE_USED,
    },
    MemstatColumn {
        name: "DB_CACHE_USED_SHARED",
        e_type: MSV_DB,
        m_null: 10,
        e_op: SQLITE_DBSTATUS_CACHE_USED_SHARED,
    },
    MemstatColumn {
        name: "DB_SCHEMA_USED",
        e_type: MSV_DB,
        m_null: 10,
        e_op: SQLITE_DBSTATUS_SCHEMA_USED,
    },
    MemstatColumn {
        name: "DB_STMT_USED",
        e_type: MSV_DB,
        m_null: 10,
        e_op: SQLITE_DBSTATUS_STMT_USED,
    },
    MemstatColumn {
        name: "DB_CACHE_HIT",
        e_type: MSV_DB,
        m_null: 10,
        e_op: SQLITE_DBSTATUS_CACHE_HIT,
    },
    MemstatColumn {
        name: "DB_CACHE_MISS",
        e_type: MSV_DB,
        m_null: 10,
        e_op: SQLITE_DBSTATUS_CACHE_MISS,
    },
    MemstatColumn {
        name: "DB_CACHE_WRITE",
        e_type: MSV_DB,
        m_null: 10,
        e_op: SQLITE_DBSTATUS_CACHE_WRITE,
    },
    MemstatColumn {
        name: "DB_CACHE_SPILL",
        e_type: MSV_DB,
        m_null: 10,
        e_op: SQLITE_DBSTATUS_CACHE_SPILL,
    },
    MemstatColumn {
        name: "DB_DEFERRED_FKS",
        e_type: MSV_DB,
        m_null: 10,
        e_op: SQLITE_DBSTATUS_DEFERRED_FKS,
    },
];

/// `memstatModule` (`ext/misc/memstat.c:373`): eponymous-only virtual table (`xCreate == 0`).
#[derive(Debug, Default, Clone, Copy)]
pub struct MemstatVtabModule {
    module_name: &'static str,
}

impl MemstatVtabModule {
    pub const fn new(module_name: &'static str) -> Self {
        Self { module_name }
    }
}

impl VirtualTableModule for MemstatVtabModule {
    fn name(&self) -> &str {
        self.module_name
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    fn is_eponymous_only(&self) -> bool {
        true
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn create(
        &self,
        _ctx: &mut dyn VTabHostContext,
        _args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        Err(SqliteError::new(
            ErrorCode::Error,
            format!("cannot create a {} virtual table", self.module_name),
        ))
    }

    /// `memstatConnect()` (`ext/misc/memstat.c:66-90`).
    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        _args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        ctx.declare_vtab("CREATE TABLE x(name,schema,value,hiwtr)")?;
        Ok(Box::new(MemstatVtabTable))
    }
}

#[derive(Debug, Default)]
struct MemstatVtabTable;

impl VirtualTable for MemstatVtabTable {
    /// `memstatBestIndex()` (`ext/misc/memstat.c:358-367`).
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        info.estimated_cost = 500.0;
        info.estimated_rows = 500;
        Ok(())
    }

    /// `memstatOpen()` (`ext/misc/memstat.c:104-112`).
    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(MemstatVtabCursor {
            rows: Vec::new(),
            pos: 0,
        }))
    }
}

struct MemstatRow {
    rowid: i64,
    col_idx: usize,
    schema: Option<String>,
    val: i64,
    hiwtr: i64,
}

struct MemstatVtabCursor {
    rows: Vec<MemstatRow>,
    pos: usize,
}

impl VirtualCursor for MemstatVtabCursor {
    /// `memstatFilter()` + `memstatFindSchemas()` + `memstatNext()` (`ext/misc/memstat.c:129-269, 338-349`).
    fn filter(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        _idx_num: i32,
        _idx_str: Option<&str>,
        _args: &[Value],
    ) -> Result<()> {
        let db_rows = ctx.query_sql("PRAGMA database_list", &[])?;
        let schemas: Vec<String> = db_rows
            .into_iter()
            .filter_map(|r| r.get(1).map(Value::to_text_lossy))
            .collect();

        self.rows.clear();
        self.rows.reserve(MEMSTAT_COLUMNS.len());
        for (idx, col) in MEMSTAT_COLUMNS.iter().enumerate() {
            let i_rowid = (idx + 1) as i64;
            let per_schema = (col.m_null & 2) == 0 && !schemas.is_empty();
            let count = if per_schema { schemas.len() } else { 1 };
            for i_db in 0..count {
                let (val, hiwtr) = match col.e_type {
                    MSV_GSTAT => membudget::status(col.e_op, false).unwrap_or((0, 0)),
                    MSV_DB => ctx.db_status64(col.e_op, false).unwrap_or((0, 0)),
                    _ => (0, 0),
                };
                self.rows.push(MemstatRow {
                    rowid: i_rowid * 1000 + (i_db as i64),
                    col_idx: idx,
                    schema: if per_schema {
                        schemas.get(i_db).cloned()
                    } else {
                        None
                    },
                    val,
                    hiwtr,
                });
            }
        }
        self.pos = 0;
        Ok(())
    }

    /// `memstatNext()` (`ext/misc/memstat.c:224-269`).
    fn next(&mut self) -> Result<()> {
        if self.pos < self.rows.len() {
            self.pos += 1;
        }
        Ok(())
    }

    /// `memstatEof()` (`ext/misc/memstat.c:326-329`).
    fn eof(&self) -> bool {
        self.pos >= self.rows.len()
    }

    /// `memstatColumn()` (`ext/misc/memstat.c:276-309`).
    fn column(&self, col_idx: usize) -> Result<Value> {
        let Some(row) = self.rows.get(self.pos) else {
            return Ok(Value::Null);
        };
        let def = &MEMSTAT_COLUMNS[row.col_idx];
        if (def.m_null & (1u8 << col_idx)) != 0 {
            return Ok(Value::Null);
        }
        Ok(match col_idx {
            MSV_COLUMN_NAME => Value::Text(def.name.to_owned()),
            MSV_COLUMN_SCHEMA => match &row.schema {
                Some(s) => Value::Text(s.clone()),
                None => Value::Null,
            },
            MSV_COLUMN_VALUE => Value::Integer(row.val),
            MSV_COLUMN_HIWTR => Value::Integer(row.hiwtr),
            _ => Value::Null,
        })
    }

    /// `memstatRowid()` (`ext/misc/memstat.c:316-320`).
    fn rowid(&self) -> Result<i64> {
        Ok(self.rows.get(self.pos).map_or(0, |r| r.rowid))
    }
}

#[cfg(test)]
mod tests {
    use crate::Connection;
    use sqliters_types::Value;

    #[test]
    fn sqlite_memstat_reports_20_rows_and_null_masks() {
        let conn = Connection::open_in_memory().unwrap();
        let rows = conn
            .query(
                "SELECT rowid, name, schema, typeof(value), typeof(hiwtr) FROM sqlite_memstat",
                &[],
            )
            .unwrap()
            .rows;
        assert_eq!(rows.len(), 20);
        assert_eq!(rows[0].values()[0], Value::Integer(1000));
        assert_eq!(rows[0].values()[1], Value::Text("MEMORY_USED".to_owned()));
        assert_eq!(rows[0].values()[2], Value::Null);
        assert_eq!(rows[0].values()[3], Value::Text("integer".to_owned()));
        assert_eq!(rows[0].values()[4], Value::Text("integer".to_owned()));
        // MALLOC_SIZE has mNull=6 -> schema NULL, value NULL, hiwtr integer
        assert_eq!(rows[1].values()[1], Value::Text("MALLOC_SIZE".to_owned()));
        assert_eq!(rows[1].values()[3], Value::Text("null".to_owned()));
        assert_eq!(rows[1].values()[4], Value::Text("integer".to_owned()));
        // DB_CACHE_USED has mNull=10 -> schema NULL, value integer, hiwtr NULL
        assert_eq!(rows[11].values()[1], Value::Text("DB_CACHE_USED".to_owned()));
        assert_eq!(rows[11].values()[3], Value::Text("integer".to_owned()));
        assert_eq!(rows[11].values()[4], Value::Text("null".to_owned()));
        // Alias `memstat` also works
        let alias_cnt = conn.query("SELECT count(*) FROM memstat", &[]).unwrap().rows;
        assert_eq!(alias_cnt[0].values()[0], Value::Integer(20));
    }
}
