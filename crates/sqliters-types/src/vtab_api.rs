//! Core-independent virtual table traits and data structures (`sqlite/src/vtab.c`).
#![forbid(unsafe_code)]

use std::fmt;
use std::sync::Arc;

use crate::{ErrorCode, Result, RuntimeValue, SqliteError, Value};

/// Security classification for a virtual table module (`SQLITE_VTAB_RISK_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum VTabRiskFlags {
    /// Standard module: allowed inside views/triggers only when `PRAGMA trusted_schema = ON`.
    #[default]
    Normal,
    /// Safe inside views and triggers regardless of `PRAGMA trusted_schema`.
    Innocuous,
    /// Allowed only in direct top-level SQL; forbidden inside views and triggers.
    DirectOnly,
}

/// Configuration options passed to [`VTabHostContext::set_vtab_config`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VTabConfigOption {
    /// `SQLITE_VTAB_CONSTRAINT_SUPPORT`
    ConstraintSupport,
    /// `SQLITE_VTAB_INNOCUOUS`
    Innocuous,
    /// `SQLITE_VTAB_DIRECTONLY`
    DirectOnly,
    /// Not an `sqlite3_vtab_config` option: the module implements xFindFunction (the
    /// host hands it function calls whose first argument is a column of the table).
    FindFunction,
    /// Not an `sqlite3_vtab_config` option: the module's xColumn returns no value for a
    /// column an UPDATE does not assign (`sqlite3_vtab_nochange`) and its xUpdate does not
    /// use the value of such a column (`sqlite3_value_nochange`), as FTS5 does. The scan of
    /// an UPDATE then reads only the columns the statement names.
    NochangeUnread,
    /// `SQLITE_VTAB_USES_ALL_SCHEMAS`: a statement that uses the table opens a transaction
    /// on every database of the connection (`sqlite3VtabUsesAllSchemas`).
    UsesAllSchemas,
}

/// Active conflict-resolution mode reported by [`VTabHostContext::vtab_on_conflict`] (`sqlite3_vtab_on_conflict`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum VTabConflictMode {
    Rollback,
    Ignore,
    Fail,
    #[default]
    Abort,
    Replace,
}

/// Virtual table constraint operator (`SQLITE_INDEX_CONSTRAINT_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VTabConstraintOp {
    Eq,
    Gt,
    Le,
    Lt,
    Ge,
    Match,
    Like,
    Glob,
    Regexp,
    Ne,
    IsNot,
    IsNotNull,
    IsNull,
    Is,
    Limit,
    Offset,
    Function(u8),
}

impl VTabConstraintOp {
    /// The `SQLITE_INDEX_CONSTRAINT_*` code of the operator.
    pub fn c_code(self) -> u8 {
        match self {
            Self::Eq => 2,
            Self::Gt => 4,
            Self::Le => 8,
            Self::Lt => 16,
            Self::Ge => 32,
            Self::Match => 64,
            Self::Like => 65,
            Self::Glob => 66,
            Self::Regexp => 67,
            Self::Ne => 68,
            Self::IsNot => 69,
            Self::IsNotNull => 70,
            Self::IsNull => 71,
            Self::Is => 72,
            Self::Limit => 73,
            Self::Offset => 74,
            Self::Function(x) => x,
        }
    }
}

/// `SQLITE_INDEX_SCAN_UNIQUE`: the scan visits at most one row
pub const SQLITE_INDEX_SCAN_UNIQUE: u32 = 0x0000_0001;
/// `SQLITE_INDEX_SCAN_HEX`: display idxNum as hex in EXPLAIN QUERY PLAN
pub const SQLITE_INDEX_SCAN_HEX: u32 = 0x0000_0002;

/// Single `WHERE` or `LIMIT`/`OFFSET` constraint presented to [`VirtualTable::best_index`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VTabConstraint {
    /// Column index (`-1` for rowid, or non-negative column index; ignored for `Limit`/`Offset`).
    pub i_column: i32,
    /// Constraint operator.
    pub op: VTabConstraintOp,
    /// True if the constraint is usable by this plan.
    pub usable: bool,
    /// True if this equality constraint originates from an `IN (...)` list.
    pub in_values: bool,
}

/// Output usage specification filled by [`VirtualTable::best_index`] for a constraint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VTabConstraintUsage {
    /// 1-based index into the `args` slice passed to [`VirtualCursor::filter`], or `0` if unused.
    pub argv_index: usize,
    /// If true, the outer query engine may omit post-filtering for this constraint.
    pub omit: bool,
}

/// Single `ORDER BY` term presented to [`VirtualTable::best_index`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VTabOrderBy {
    /// Column index (`-1` for rowid, or non-negative column index).
    pub i_column: i32,
    /// True if `DESC`, false if `ASC`.
    pub desc: bool,
}

/// Index selection structure passed to [`VirtualTable::best_index`] (`sqlite3_index_info`).
#[derive(Debug, Clone, PartialEq)]
pub struct VTabIndexInfo {
    /// Input constraints.
    pub constraints: Vec<VTabConstraint>,
    /// Input `ORDER BY` terms.
    pub order_by: Vec<VTabOrderBy>,
    /// Output usage entries (parallel to `constraints`).
    pub constraint_usage: Vec<VTabConstraintUsage>,
    /// Module-chosen index identifier passed to [`VirtualCursor::filter`].
    pub idx_num: i32,
    /// Optional module-chosen index string passed to [`VirtualCursor::filter`].
    pub idx_str: Option<String>,
    /// `needToFreeIdxStr`: what the module set (C's modules set it with an allocated
    /// `idxStr`; R-Tree also without one). Only [`VirtualTable::best_index_calls`] reports it.
    pub need_to_free_idx_str: bool,
    /// True if the virtual table cursor guarantees rows are already ordered by `order_by`.
    pub order_by_consumed: bool,
    /// Estimated cost of the scan.
    pub estimated_cost: f64,
    /// Estimated row count of the scan.
    pub estimated_rows: i64,
    /// Optional index flags (`SQLITE_INDEX_SCAN_UNIQUE`, etc.).
    pub idx_flags: u32,
    /// Bitmask of columns referenced by the query (`colUsed`).
    pub col_used: u64,
    /// Module-private value handed to [`VirtualCursor::set_plan_hint`] before `filter`; it is
    /// not part of the plan the host reports (`idxNum` / `idxStr`).
    pub plan_hint: u64,
}

impl VTabIndexInfo {
    /// Creates a new `VTabIndexInfo` initialized for the given constraints and `ORDER BY` terms.
    pub fn new(constraints: Vec<VTabConstraint>, order_by: Vec<VTabOrderBy>) -> Self {
        let constraint_usage = vec![VTabConstraintUsage::default(); constraints.len()];
        Self {
            constraints,
            order_by,
            constraint_usage,
            idx_num: 0,
            idx_str: None,
            need_to_free_idx_str: false,
            order_by_consumed: false,
            estimated_cost: 1_000_000.0,
            estimated_rows: 1_000_000,
            idx_flags: 0,
            col_used: u64::MAX,
            plan_hint: 0,
        }
    }
}

impl Default for VTabIndexInfo {
    fn default() -> Self {
        Self::new(Vec::new(), Vec::new())
    }
}

/// Mutation operation passed to [`VirtualTable::update`] (`xUpdate`).
#[derive(Debug, Clone, PartialEq)]
pub enum VTabUpdateOperation {
    /// Delete the row identified by `old_rowid`.
    Delete { old_rowid: Value },
    /// Insert a new row with optional explicit rowid/PK and column values.
    Insert {
        new_rowid: Option<Value>,
        values: Vec<Value>,
    },
    /// Update an existing row identified by `old_rowid` with `new_rowid` and updated column values.
    Update {
        old_rowid: Value,
        new_rowid: Value,
        values: Vec<Value>,
    },
}

/// The connection lent to a virtual-table callback that C runs while a statement is being
/// prepared (xConnect, vtab.c:559; xBestIndex, where.c:1775): the callback may run SQL on it.
/// `db->pParse` is set then, so the statements it runs can not change the schema.
#[doc(hidden)]
pub trait LentSql {
    /// Prepares the first statement of `sql` and steps it (once with `first_row_only`, else to
    /// its end). Returns the bytes of `sql` it took, its column names and its rows.
    #[allow(clippy::type_complexity)]
    fn execute_one(
        &mut self,
        sql: &str,
        first_row_only: bool,
        binding: &mut dyn FnMut(&str) -> Option<Value>,
    ) -> Result<(usize, Vec<String>, Vec<Vec<Value>>)>;

    /// `sqlite3_prepare_v2()` (`v2`) or `sqlite3_prepare()` with `SQLITE_PREPARE_*` `flags`. The
    /// statement is the core's statement object, opaque here; it outlives the callback.
    fn prepare_stmt(&mut self, _sql: &str, _v2: bool, _flags: u32) -> Result<Box<dyn std::any::Any + Send>> {
        Err(SqliteError::misuse("no SQL access here"))
    }

    /// `sqlite3_finalize()` of a statement [`Self::prepare_stmt`] returned.
    fn finalize_stmt(&mut self, _stmt: Box<dyn std::any::Any + Send>) -> Result<()> {
        Err(SqliteError::misuse("no SQL access here"))
    }

    /// `sqlite3_step()`: the row it returned, `None` when the statement is done.
    fn step_stmt(&mut self, _stmt: &mut dyn std::any::Any) -> Result<Option<Vec<Value>>> {
        Err(SqliteError::misuse("no SQL access here"))
    }

    /// `sqlite3_reset()`.
    fn reset_stmt(&mut self, _stmt: &mut dyn std::any::Any) -> Result<()> {
        Err(SqliteError::misuse("no SQL access here"))
    }

    /// The identity of the lent connection (`db`), for a callback that finds its connection by
    /// a name of its own (a VFS script runs `db eval ...` on the connection whose pager called
    /// it). Zero where the lender does not say.
    fn connection_id(&self) -> u64 {
        0
    }
}

/// Controlled host execution context provided to virtual table callbacks during a host call.
pub trait VTabHostContext {
    /// The connection, for a constructor that runs SQL (xCreate/xConnect run while the
    /// statement that names the table is being prepared). `false`, without calling `f`, where no
    /// SQL can be run.
    #[doc(hidden)]
    fn with_lent_sql(&mut self, _f: &mut dyn FnMut(&mut dyn LentSql)) -> bool {
        false
    }
    /// Schema name where the virtual table resides (e.g. `"main"`, `"temp"`).
    fn db_name(&self) -> &str;
    /// Name of the virtual table instance.
    fn table_name(&self) -> &str;
    /// Declares the schema of the virtual table using a `CREATE TABLE ...` statement (`sqlite3_declare_vtab`).
    fn declare_vtab(&mut self, create_table_sql: &str) -> Result<()>;
    /// Sets virtual table configuration options (`sqlite3_vtab_config`).
    fn set_vtab_config(&mut self, opt: VTabConfigOption) -> Result<()>;
    /// Returns the active DML conflict resolution mode (`sqlite3_vtab_on_conflict`).
    fn vtab_on_conflict(&self) -> VTabConflictMode {
        VTabConflictMode::Abort
    }
    /// True if column `col_idx` of the row passed to an `Update` operation was not assigned by
    /// the UPDATE statement (`sqlite3_value_nochange`). Always false for other operations.
    fn vtab_nochange(&self, _col_idx: usize) -> bool {
        false
    }
    /// Runs `f` with a context of the same statement whose schema and table are those of
    /// another table of the connection (a module that reads the shadow tables of a table
    /// in another schema: `fts5vocab`).
    fn with_table(
        &mut self,
        db_name: &str,
        table_name: &str,
        f: &mut dyn FnMut(&mut dyn VTabHostContext) -> Result<()>,
    ) -> Result<()>;
    /// `sqlite3_table_column_metadata(db, zDb, zTable, zColumn, &zType, 0, 0, &bPk, 0)`: the
    /// declared type and PRIMARY KEY flag of a column of an ordinary table or virtual table
    /// (`db` `None`: every schema, in the usual order). A missing table or column (or a view)
    /// is SQLITE_ERROR.
    fn table_column_metadata(
        &mut self,
        _db: Option<&str>,
        _table: &str,
        _column: &str,
    ) -> Result<(Option<String>, bool)> {
        Err(SqliteError::new(ErrorCode::Error, "table_column_metadata is not available"))
    }
    /// Executes an internal SQL statement within the active connection/transaction context.
    fn execute_sql(&mut self, sql: &str, params: &[Value]) -> Result<usize>;
    /// Executes an internal SQL query within the active connection/transaction context and returns all rows.
    fn query_sql(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>>;
    /// [`VTabHostContext::execute_sql`] for a statement the module prepares with
    /// `sqlite3_prepare_v3(..., flags, ...)` (`SQLITE_PREPARE_*`: e.g. fts3's
    /// `sqlite3Fts3PrepareStmt` always sets `FROM_DDL`, and `NO_VTAB` unless the statement may
    /// use virtual tables).
    fn execute_sql_flags(&mut self, sql: &str, params: &[Value], _prepare_flags: u32) -> Result<usize> {
        self.execute_sql(sql, params)
    }
    /// [`VTabHostContext::execute_sql_counted`] with `sqlite3_prepare_v3()` flags.
    fn execute_sql_counted_flags(&mut self, sql: &str, params: &[Value], _prepare_flags: u32) -> Result<usize> {
        self.execute_sql_counted(sql, params)
    }
    /// [`VTabHostContext::query_sql`] with `sqlite3_prepare_v3()` flags, see [`Self::execute_sql_flags`].
    fn query_sql_flags(&mut self, sql: &str, params: &[Value], _prepare_flags: u32) -> Result<Vec<Vec<Value>>> {
        self.query_sql(sql, params)
    }
    /// The statement of an eponymous pragma table (pragma.c `pragmaVtabFilter`:
    /// `sqlite3_prepare_v2()` and `sqlite3_step()` on the connection): its rows. A prepare error
    /// carries the nested message; a step error only its code.
    fn query_pragma(&mut self, sql: &str) -> Result<Vec<Vec<Value>>> {
        self.query_sql(sql, &[])
    }

    /// Resolves a file name a module opens itself the way the host resolves its own file
    /// names (C: `fopen()` against the process working directory; the test harness keeps a
    /// working directory of its own per thread). The default is the name as given.
    fn resolve_path(&self, path: &std::path::Path) -> std::path::PathBuf {
        path.to_path_buf()
    }

    fn observes_progress(&self) -> bool {
        false
    }

    /// Run a module's ordinary lookup to its first row when progress is observed.
    /// The outer `None` leaves execution to the module's direct lookup.
    fn observe_shadow_lookup(
        &mut self,
        _sql: &str,
        _params: &[Value],
    ) -> Result<Option<Option<Vec<Value>>>> {
        Ok(None)
    }

    /// Observe a storage scan that collects the candidate rows for an outer write.
    /// `None` leaves execution to the module's usual scan.
    fn observe_shadow_write_scan(
        &mut self,
        _sql: &str,
        _params: &[Value],
    ) -> Result<Option<Vec<Vec<Value>>>> {
        Ok(None)
    }
    /// Executes ordinary SQL in the transaction currently being synchronized by xSync.
    #[doc(hidden)]
    fn execute_sync_sql(&mut self, _sql: &str, _params: &[Value]) -> Result<Vec<Vec<Value>>> {
        Err(crate::SqliteError::new(crate::ErrorCode::Locked, "database table is locked"))
    }
    /// Validates relation references in an internal statement prepared with `SQLITE_PREPARE_NO_VTAB`.
    fn validate_ordinary_sql(&mut self, _sql: &str) -> Result<()> {
        Ok(())
    }
    /// A counter of the connection that changes whenever its schema may have changed: a
    /// statement prepared before a change is prepared again when it is next stepped.
    fn schema_generation(&self) -> u64 {
        0
    }
    /// A counter that changes whenever a rollback has tripped every cursor of a database the
    /// connection has open, readers included (`sqlite3BtreeTripAllCursors` with writeOnly==0):
    /// a statement the module was stepping then fails at its next step.
    fn read_cursor_trips(&self) -> u64 {
        0
    }
    /// `db->flags & SQLITE_Defensive`.
    fn defensive(&self) -> bool {
        false
    }
    /// `sqlite3FindDbName(db, zName)`: the index of the database, or `None`.
    fn find_db_name(&self, _name: &str) -> Option<usize> {
        None
    }
    /// `db->aDb[iDb].zDbSName`.
    fn db_schema_name(&self, _i_db: usize) -> Option<String> {
        None
    }
    /// The page size, the page count and the lock-byte page of database `i_db`
    /// (`sqlite3BtreeGetPageSize`, `sqlite3BtreeLastPage`, `PENDING_BYTE/szPage+1`); `None`
    /// when it has no b-tree (`pBt==0`).
    fn db_page_geometry(&mut self, _i_db: usize) -> Result<Option<(u32, u32, u32)>> {
        Ok(None)
    }
    /// The content of page `pgno` of database `i_db` (`sqlite3PagerGet` + `sqlite3PagerGetData`).
    fn db_read_page(&mut self, _i_db: usize, _pgno: u32) -> Result<Vec<u8>> {
        Err(SqliteError::new(ErrorCode::Error, "no page access"))
    }
    /// dbstat.c `statNext()` over the b-tree of database `i_db` rooted at `root`, reading its
    /// pages with `sqlite3PagerGet` (dbstatGetPage): one row per page (or one for the b-tree
    /// when `is_agg`), `[kind, path, pageno, pagetype, ncell, payload, unused, mx_payload,
    /// pgoffset, pgsize, rowid]`; kind "row", or a last row "empty" (no pages) or "error".
    fn dbstat_btree_rows(&mut self, _i_db: usize, _root: u32, _is_agg: bool) -> Result<Vec<Vec<Value>>> {
        Err(SqliteError::new(ErrorCode::Error, "no page access"))
    }
    /// `sqlite3BtreeBeginTrans(pBt, 1, 0)` on every database that has a b-tree, in order;
    /// the first error stops it.
    fn db_begin_write_all(&mut self) -> Result<()> {
        Err(SqliteError::new(ErrorCode::Error, "no page access"))
    }
    /// `sqlite3PagerGet` + `sqlite3PagerWrite` of page `pgno` of database `i_db`, then the
    /// copy of `data` over it (`None`: made writable only).
    fn db_write_page(&mut self, _i_db: usize, _pgno: u32, _data: Option<&[u8]>) -> Result<()> {
        Err(SqliteError::new(ErrorCode::Error, "no page access"))
    }
    /// `if( pgno<sqlite3BtreeLastPage(pBt) ) sqlite3PagerTruncateImage(pPager, pgno)`.
    fn db_truncate_image(&mut self, _i_db: usize, _pgno: u32) -> Result<()> {
        Ok(())
    }
    /// Uses `SQLITE_PREPARE_NO_VTAB` semantics for counted SQL in this callback.
    fn restrict_counted_sql_to_ordinary_tables(&mut self) {}

    /// Reads the bytes of the blob (or text) stored in column `col_idx` of row `rowid` of a
    /// rowid shadow table into `out` (cleared first) — one row lookup, like
    /// `sqlite3_blob_reopen` + `sqlite3_blob_read` of the whole value. `false`: no such row,
    /// or the value is neither a blob nor text. `hint`: see [`ShadowHint`] (one per table,
    /// kept by the caller).
    fn shadow_blob_get(
        &mut self,
        shadow_table: &str,
        _hint: &mut ShadowHint,
        rowid: i64,
        col_idx: usize,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        out.clear();
        let Some(row) = self.shadow_get_rowid(shadow_table, rowid)? else {
            return Ok(false);
        };
        Ok(match row.get(col_idx) {
            Some(Value::Blob(b)) => {
                out.extend_from_slice(b);
                true
            }
            Some(Value::Text(s)) => {
                out.extend_from_slice(s.as_bytes());
                true
            }
            _ => false,
        })
    }

    /// One seek on a `WITHOUT ROWID` shadow table whose primary key is its first two
    /// columns: the row with the largest second key column `<= k1` (`le`), or the smallest
    /// one `> k1` (`!le`), among the rows whose first key column equals `k0` — what
    /// `SELECT * FROM t WHERE c0=? AND c1<=? ORDER BY c1 DESC LIMIT 1` (or `c1>? ORDER BY c1
    /// ASC LIMIT 1`) returns. `Ok(None)`: the host has no such path, the caller runs the SQL.
    fn shadow_wr_seek(
        &mut self,
        _shadow_table: &str,
        _k0: i64,
        _k1: &[u8],
        _le: bool,
    ) -> Result<Option<Option<Vec<Value>>>> {
        Ok(None)
    }

    /// Point-reads a single row by `rowid` from a standard rowid shadow table in `self.db_name()`.
    /// Defaults to `query_sql` so custom/mock [`VTabHostContext`] implementations work unchanged.
    fn shadow_get_rowid(&mut self, shadow_table: &str, rowid: i64) -> Result<Option<Vec<Value>>> {
        let db_q = quote_vtab_sql_ident(self.db_name());
        let tbl_q = quote_vtab_sql_ident(shadow_table);
        let sql = format!("SELECT * FROM {db_q}.{tbl_q} WHERE rowid = ?1");
        let mut rows = self.query_sql(&sql, &[Value::Integer(rowid)])?;
        Ok(rows.pop())
    }

    /// Inserts (or replaces when `or_replace` is `true`) a single row at `rowid` in `shadow_table`.
    /// `cols` matches the declared columns of `shadow_table` (with `rowid` at the `INTEGER PRIMARY KEY` slot).
    fn shadow_put_rowid(
        &mut self,
        shadow_table: &str,
        rowid: i64,
        cols: &[Value],
        or_replace: bool,
    ) -> Result<()> {
        let db_q = quote_vtab_sql_ident(self.db_name());
        let tbl_q = quote_vtab_sql_ident(shadow_table);
        let verb = if or_replace {
            "INSERT OR REPLACE"
        } else {
            "INSERT"
        };
        if cols.is_empty() {
            let sql = format!("{verb} INTO {db_q}.{tbl_q}(rowid) VALUES (?1)");
            self.execute_sql(&sql, &[Value::Integer(rowid)])?;
            return Ok(());
        }
        let mut ph = String::with_capacity(cols.len() * 4);
        for i in 0..cols.len() {
            if i > 0 {
                ph.push_str(", ");
            }
            ph.push('?');
            ph.push_str(&(i + 1).to_string());
        }
        let sql = format!("{verb} INTO {db_q}.{tbl_q} VALUES ({ph})");
        self.execute_sql(&sql, cols)?;
        Ok(())
    }

    /// Deletes a single row by `rowid` from `shadow_table`, returning `true` if a row was removed.
    fn shadow_delete_rowid(&mut self, shadow_table: &str, rowid: i64) -> Result<bool> {
        let db_q = quote_vtab_sql_ident(self.db_name());
        let tbl_q = quote_vtab_sql_ident(shadow_table);
        let sql = format!("DELETE FROM {db_q}.{tbl_q} WHERE rowid = ?1");
        Ok(self.execute_sql(&sql, &[Value::Integer(rowid)])? > 0)
    }

    /// Zero-allocation fast check: returns `Ok(Some(true))` if `rowid` in `shadow_table` has a
    /// `BLOB` at `col_idx` equal to `expected`, `Ok(Some(false))` if missing or different, or
    /// `Ok(None)` if unsupported so the caller falls back to `shadow_get_rowid`.
    fn shadow_rowid_blob_eq(
        &mut self,
        _shadow_table: &str,
        _rowid: i64,
        _col_idx: usize,
        _expected: &[u8],
    ) -> Result<Option<bool>> {
        Ok(None)
    }

    /// Returns `MAX(rowid)` from `shadow_table`, or `None` if the table is empty.
    fn shadow_max_rowid(&mut self, shadow_table: &str) -> Result<Option<i64>> {
        let db_q = quote_vtab_sql_ident(self.db_name());
        let tbl_q = quote_vtab_sql_ident(shadow_table);
        let sql = format!("SELECT max(rowid) FROM {db_q}.{tbl_q}");
        let rows = self.query_sql(&sql, &[])?;
        match rows.first().and_then(|r| r.first()) {
            Some(Value::Integer(v)) => Ok(Some(*v)),
            _ => Ok(None),
        }
    }

    // ---------------------------------------------------------------------------------------
    // Nested module statements, as C runs them (`sqlite3_step` of a statement the module
    // prepared on the host connection). Such a statement is a top-level statement of its own:
    // when it halts, `sqlite3VdbeHalt` stores its row count in `db->nChange` and adds it to
    // `db->nTotalChange`, and an `OP_Insert` it runs sets `db->lastRowid`. The methods below
    // have exactly those effects; `execute_sql` / `shadow_put_rowid` / `shadow_delete_rowid`
    // above hide them from the connection counters.
    // ---------------------------------------------------------------------------------------

    /// [`Self::execute_sql`] whose changes are counted on the connection (`changes()`,
    /// `total_changes()`) and whose inserts set `last_insert_rowid()`, as a statement stepped
    /// by a C module does.
    fn execute_sql_counted(&mut self, sql: &str, params: &[Value]) -> Result<usize> {
        self.execute_sql(sql, params)
    }

    /// Asks virtual table `table` of schema `db_name` (default: this table's schema) to write
    /// its pending in-memory data to its shadow tables (`VirtualTable::flush_before_shadow_access`),
    /// as `fts5VocabOpenMethod` does with the FTS5 table it reads (`sqlite3Fts5FlushToDisk`).
    fn flush_vtab_pending(&mut self, _db_name: Option<&str>, _table: &str) -> Result<()> {
        Ok(())
    }

    /// Whether a scalar SQL function called `name` is known to the connection (a statement
    /// that calls an unknown function cannot be prepared).
    fn sql_function_exists(&self, _name: &str) -> bool {
        true
    }

    /// `sqlite3_last_insert_rowid(db)`.
    fn last_insert_rowid(&mut self) -> i64 {
        match self.query_sql("SELECT last_insert_rowid()", &[]) {
            Ok(rows) => rows
                .first()
                .and_then(|r| r.first())
                .and_then(Value::as_i64)
                .unwrap_or(0),
            Err(_) => 0,
        }
    }

    /// `sqlite3_set_last_insert_rowid(db, rowid)`.
    fn set_last_insert_rowid(&mut self, _rowid: i64) {}

    /// Whether the host is tracking another statement's positioned cursor on this table.
    /// A statement that has buffered its result rows can keep this guard until it finishes.
    fn vtab_cursor_positioned(&self) -> bool {
        false
    }

    /// `sqlite3_blob_open(db, zDb, shadow_table, <column col_idx>, rowid, 0)` followed by
    /// `sqlite3_blob_bytes` and, when the size equals `out.len()`, `sqlite3_blob_read` of the
    /// whole value into `out`. `hint` is an opaque per-table cache slot owned by the caller
    /// (start it at [`ShadowHint::NONE`]); the host uses it to reach the table without looking
    /// its name up again.
    fn shadow_blob_read(
        &mut self,
        shadow_table: &str,
        _hint: &mut ShadowHint,
        rowid: i64,
        col_idx: usize,
        out: &mut [u8],
    ) -> Result<ShadowBlobRead> {
        let Some(row) = self.shadow_get_rowid(shadow_table, rowid)? else {
            return Ok(ShadowBlobRead::NoRow);
        };
        let bytes: &[u8] = match row.get(col_idx) {
            Some(Value::Blob(b)) => b,
            Some(Value::Text(s)) => s.as_bytes(),
            _ => return Ok(ShadowBlobRead::NotBlob),
        };
        if bytes.len() == out.len() {
            out.copy_from_slice(bytes);
        }
        Ok(ShadowBlobRead::Size(bytes.len()))
    }

    /// `sqlite3_blob_open(db, zDb, shadow_table, <column col_idx>, rowid, 1)` followed by
    /// `sqlite3_blob_write(pBlob, data, data.len(), offset)` and `sqlite3_blob_close`: the
    /// bytes of the stored value are overwritten where they are. It is not a statement, so
    /// nothing is counted. Returns `false` when there is no such row or the value is not a
    /// blob / text of at least `offset + data.len()` bytes.
    fn shadow_blob_write(
        &mut self,
        shadow_table: &str,
        _hint: &mut ShadowHint,
        rowid: i64,
        col_idx: usize,
        offset: usize,
        data: &[u8],
    ) -> Result<bool> {
        let Some(mut row) = self.shadow_get_rowid(shadow_table, rowid)? else {
            return Ok(false);
        };
        match row.get_mut(col_idx) {
            Some(Value::Blob(b)) if b.len() >= offset + data.len() => {
                b[offset..offset + data.len()].copy_from_slice(data);
            }
            _ => return Ok(false),
        }
        self.shadow_put_rowid(shadow_table, rowid, &row, true)?;
        Ok(true)
    }

    /// `SELECT <column col_idx> FROM shadow_table WHERE rowid = ?1` read with
    /// `sqlite3_column_int64`: `None` when there is no such row.
    fn shadow_int_read(
        &mut self,
        shadow_table: &str,
        _hint: &mut ShadowHint,
        rowid: i64,
        col_idx: usize,
    ) -> Result<Option<i64>> {
        let Some(row) = self.shadow_get_rowid(shadow_table, rowid)? else {
            return Ok(None);
        };
        Ok(Some(match row.get(col_idx) {
            Some(Value::Integer(i)) => *i,
            Some(Value::Real(f)) => *f as i64,
            _ => 0,
        }))
    }

    /// `INSERT INTO shadow_table VALUES(?1, ?2, ...)` (`replace`: `REPLACE INTO`) on a table
    /// whose first column is the INTEGER PRIMARY KEY and whose other columns have no declared
    /// type: `?1` is `rowid` (`None` binds NULL: a new rowid is chosen by `OP_NewRowid`), the
    /// rest `values`. `sql` is the text of that statement, used when the host cannot write
    /// the table directly. Counted as a nested statement; returns the rowid written
    /// (`sqlite3_last_insert_rowid`). An existing rowid without `replace` is SQLITE_CONSTRAINT.
    fn shadow_insert_row(
        &mut self,
        _shadow_table: &str,
        _hint: &mut ShadowHint,
        sql: &str,
        rowid: Option<i64>,
        values: &[Value],
        _replace: bool,
    ) -> Result<i64> {
        let mut row = Vec::with_capacity(values.len() + 1);
        row.push(rowid.map_or(Value::Null, Value::Integer));
        row.extend(values.iter().cloned());
        self.execute_sql_counted(sql, &row)?;
        Ok(self.last_insert_rowid())
    }

    /// `INSERT OR REPLACE INTO shadow_table VALUES(?1, ?2)` on a two-column table whose first
    /// column is the INTEGER PRIMARY KEY, with `?2` bound to a blob; `rowid == None` binds
    /// NULL (a new rowid is chosen by `OP_NewRowid`). Counted as a nested statement; returns
    /// the rowid written (`sqlite3_last_insert_rowid`).
    fn shadow_replace_blob(
        &mut self,
        shadow_table: &str,
        _hint: &mut ShadowHint,
        rowid: Option<i64>,
        blob: &[u8],
    ) -> Result<i64> {
        let db_q = quote_vtab_sql_ident(self.db_name());
        let tbl_q = quote_vtab_sql_ident(shadow_table);
        let sql = format!("INSERT OR REPLACE INTO {db_q}.{tbl_q} VALUES(?1, ?2)");
        let key = rowid.map_or(Value::Null, Value::Integer);
        self.execute_sql_counted(&sql, &[key, Value::Blob(blob.to_vec())])?;
        match rowid {
            Some(r) => Ok(r),
            None => {
                let rows = self.query_sql("SELECT last_insert_rowid()", &[])?;
                Ok(rows
                    .first()
                    .and_then(|r| r.first())
                    .and_then(Value::as_i64)
                    .unwrap_or(0))
            }
        }
    }

    /// `INSERT OR REPLACE INTO shadow_table VALUES(?1, ?2)` on a two-column table whose first
    /// column is the INTEGER PRIMARY KEY, with `?2` bound to an integer or NULL. Counted as a
    /// nested statement; returns the rowid written.
    fn shadow_replace_int(
        &mut self,
        shadow_table: &str,
        _hint: &mut ShadowHint,
        rowid: Option<i64>,
        value: Option<i64>,
    ) -> Result<i64> {
        let db_q = quote_vtab_sql_ident(self.db_name());
        let tbl_q = quote_vtab_sql_ident(shadow_table);
        let sql = format!("INSERT OR REPLACE INTO {db_q}.{tbl_q} VALUES(?1, ?2)");
        let key = rowid.map_or(Value::Null, Value::Integer);
        let val = value.map_or(Value::Null, Value::Integer);
        self.execute_sql_counted(&sql, &[key, val])?;
        match rowid {
            Some(r) => Ok(r),
            None => {
                let rows = self.query_sql("SELECT last_insert_rowid()", &[])?;
                Ok(rows
                    .first()
                    .and_then(|r| r.first())
                    .and_then(Value::as_i64)
                    .unwrap_or(0))
            }
        }
    }

    /// `DELETE FROM shadow_table WHERE rowid = ?1`, counted as a nested statement.
    fn shadow_delete_counted(
        &mut self,
        shadow_table: &str,
        _hint: &mut ShadowHint,
        rowid: i64,
    ) -> Result<()> {
        let db_q = quote_vtab_sql_ident(self.db_name());
        let tbl_q = quote_vtab_sql_ident(shadow_table);
        let sql = format!("DELETE FROM {db_q}.{tbl_q} WHERE rowid = ?1");
        self.execute_sql_counted(&sql, &[Value::Integer(rowid)])?;
        Ok(())
    }
}

/// Opaque cache slot a module keeps per shadow table for the direct shadow-table methods of
/// [`VTabHostContext`]. Only the host gives its fields a meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShadowHint {
    pub slot: u32,
    pub stamp: u64,
}

impl ShadowHint {
    /// A hint that refers to nothing yet.
    pub const NONE: Self = Self {
        slot: u32::MAX,
        stamp: 0,
    };
}

/// Outcome of [`VTabHostContext::shadow_blob_read`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShadowBlobRead {
    /// No row with that rowid (`sqlite3_blob_open` fails with SQLITE_ERROR).
    NoRow,
    /// The column holds NULL, an integer or a real ("cannot open value of type ...").
    NotBlob,
    /// Size of the value in bytes; the output buffer was filled iff it has that size.
    Size(usize),
}

fn quote_vtab_sql_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// Factory and metadata trait for a virtual table module (`sqlite3_module`).
pub trait VirtualTableModule: Send + Sync + 'static {
    /// Module name as referenced in `USING <name>` or eponymous queries.
    fn name(&self) -> &str;

    /// Default security risk classification for this module.
    fn risk_flags(&self) -> VTabRiskFlags {
        VTabRiskFlags::Normal
    }

    /// True if the module can be queried directly by its module name without `CREATE VIRTUAL TABLE`.
    fn is_eponymous(&self) -> bool {
        false
    }

    /// True if the module is eponymous-only (`CREATE VIRTUAL TABLE` is forbidden).
    fn is_eponymous_only(&self) -> bool {
        false
    }

    /// True if the module has no `xUpdate` method: its tables cannot be written
    /// (`vtabIsReadOnly`: "table %s may not be modified" when the statement is prepared).
    fn is_read_only(&self) -> bool {
        false
    }

    /// Creates a new persistent virtual table (`xCreate`).
    fn create(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>>;

    /// Connects to an existing or eponymous virtual table (`xConnect`).
    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>>;

    /// Suffixes of shadow tables managed by this module (e.g. `["data", "idx", "config"]`).
    fn shadow_table_suffixes(&self) -> &[&str] {
        &[]
    }
}

/// The calls a module can make back into the core while its `xBestIndex` runs:
/// `sqlite3_vtab_in()`, `sqlite3_vtab_rhs_value()`, `sqlite3_vtab_distinct()`,
/// `sqlite3_vtab_collation()`. Constraint numbers index [`VTabIndexInfo::constraints`].
pub trait VTabIndexInfoCalls {
    /// `sqlite3_vtab_in(pIdxInfo, iCons, bHandle)`: true if constraint `i_cons` is really an
    /// `IN (...)` constraint; `b_handle` 1 asks to receive the whole list (0: one value at a
    /// time, -1: only ask).
    fn vtab_in(&mut self, i_cons: usize, b_handle: i32) -> bool;
    /// `sqlite3_vtab_rhs_value(pIdxInfo, iCons, &pVal)`: the right-hand value of constraint
    /// `i_cons` if it is known while the statement is prepared.
    fn rhs_value(&mut self, i_cons: usize) -> Option<Value>;
    /// `sqlite3_vtab_distinct(pIdxInfo)`
    fn distinct(&self) -> i32;
    /// `sqlite3_vtab_collation(pIdxInfo, iCons)`: the collating sequence of constraint `i_cons`
    fn collation(&mut self, i_cons: usize) -> String;
}

type VTabScalarCallback = dyn Fn(&[RuntimeValue]) -> Result<RuntimeValue> + Send + Sync;
type VTabScalarHostCallback =
    dyn Fn(&mut dyn VTabHostContext, &[RuntimeValue]) -> Result<RuntimeValue> + Send + Sync;

/// A scalar implementation selected by `xFindFunction` for a prepared call site.
#[derive(Clone)]
pub struct VTabScalarFunction {
    result_code: i32,
    callback: Arc<VTabScalarCallback>,
    /// A function that reads the module's tables as it runs (C: the function runs on the
    /// connection `sqlite3_context` belongs to and the module's cursor reaches `db`): the
    /// schema and name of the table whose host context it is given, and the function.
    host: Option<(String, String, Arc<VTabScalarHostCallback>)>,
}

impl VTabScalarFunction {
    /// `result_code` is the nonzero result of `xFindFunction`. A value at or above
    /// `SQLITE_INDEX_CONSTRAINT_FUNCTION` can also be considered for a virtual scan constraint.
    pub fn new(
        result_code: i32,
        callback: impl Fn(&[RuntimeValue]) -> Result<RuntimeValue> + Send + Sync + 'static,
    ) -> Self {
        Self { result_code, callback: Arc::new(callback), host: None }
    }

    /// Like [`Self::new`] for a function that needs the host context of table `table` of
    /// schema `db` (the function of FTS3 reads the content, docsize and index tables).
    pub fn new_with_host(
        result_code: i32,
        db: &str,
        table: &str,
        callback: impl Fn(&mut dyn VTabHostContext, &[RuntimeValue]) -> Result<RuntimeValue> + Send + Sync + 'static,
    ) -> Self {
        Self {
            result_code,
            callback: Arc::new(|_| {
                Err(SqliteError::new(ErrorCode::Internal, "virtual table function called without its host"))
            }),
            host: Some((db.to_owned(), table.to_owned(), Arc::new(callback))),
        }
    }

    pub fn result_code(&self) -> i32 {
        self.result_code
    }

    /// The schema and table name whose host context [`Self::call_with_host`] needs, if any.
    pub fn host_target(&self) -> Option<(&str, &str)> {
        self.host.as_ref().map(|(d, t, _)| (d.as_str(), t.as_str()))
    }

    pub fn call(&self, args: &[RuntimeValue]) -> Result<RuntimeValue> {
        crate::error::catch_callback_panic("vtab xFindFunction scalar", || (self.callback)(args))
    }

    /// Calls a function made by [`Self::new_with_host`] with the host context of its table.
    pub fn call_with_host(&self, ctx: &mut dyn VTabHostContext, args: &[RuntimeValue]) -> Result<RuntimeValue> {
        match &self.host {
            Some((_, _, f)) => crate::error::catch_callback_panic("vtab xFindFunction scalar", || f(ctx, args)),
            None => self.call(args),
        }
    }
}

impl fmt::Debug for VTabScalarFunction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VTabScalarFunction")
            .field("result_code", &self.result_code)
            .finish_non_exhaustive()
    }
}

impl PartialEq for VTabScalarFunction {
    fn eq(&self, other: &Self) -> bool {
        self.result_code == other.result_code && Arc::ptr_eq(&self.callback, &other.callback)
    }
}

impl Eq for VTabScalarFunction {}

/// Connected virtual table instance (`sqlite3_vtab`).
pub trait VirtualTable: Send + Sync {
    /// Whether this instance implements [`Self::find_function`].
    fn has_scalar_overloads(&self) -> bool {
        false
    }

    /// Resolves the optional scalar implementation for a call on a column of this instance.
    /// The prepared statement retains that implementation independently of later lookups.
    fn find_function(&self, _name: &str, _n_arg: usize) -> Option<VTabScalarFunction> {
        None
    }

    /// [`Self::find_function`] for a module whose xFindFunction runs SQL on the connection
    /// (`sql`): the generator lends it while it resolves the function name
    /// (`sqlite3VtabOverloadFunction`, vtab.c:1241).
    #[doc(hidden)]
    fn find_function_lent(&self, name: &str, n_arg: usize, _sql: &mut dyn LentSql) -> Option<VTabScalarFunction> {
        self.find_function(name, n_arg)
    }

    /// Evaluates query constraints and populates `info` (`xBestIndex`).
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()>;

    /// Engine xBestIndex with the literal RHS lookup and grouping metadata available to the
    /// planner. The grouping order, when present, is separate from the explicit query order
    /// in `info.order_by`.
    fn best_index_engine(
        &self,
        info: &mut VTabIndexInfo,
        _rhs_value: &dyn Fn(usize) -> Option<Value>,
        _distinct: i32,
        _grouping_order: Option<&[VTabOrderBy]>,
    ) -> Result<()> {
        self.best_index(info)
    }

    /// [`Self::best_index`] as the SQL compiler that is a port of C's code generator calls
    /// it: with access to the `sqlite3_vtab_*()` calls of `xBestIndex`. A module that makes
    /// such calls overrides this method.
    fn best_index_calls(&self, info: &mut VTabIndexInfo, _calls: &mut dyn VTabIndexInfoCalls) -> Result<()> {
        self.best_index(info)
    }

    /// [`Self::best_index_calls`] for a module whose xBestIndex runs SQL on the connection
    /// (`sql`): the generator lends it while it plans (where.c:1775).
    #[doc(hidden)]
    fn best_index_lent(
        &self,
        info: &mut VTabIndexInfo,
        calls: &mut dyn VTabIndexInfoCalls,
        _sql: &mut dyn LentSql,
    ) -> Result<()> {
        self.best_index_calls(info, calls)
    }

    /// Opens a new cursor over this virtual table (`xOpen`).
    fn open(&self) -> Result<Box<dyn VirtualCursor>>;

    /// Performs an `INSERT`, `UPDATE`, or `DELETE` operation (`xUpdate`).
    /// Returns `Ok(Some(rowid))` when inserting a row into a rowid virtual table.
    fn update(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        _op: VTabUpdateOperation,
    ) -> Result<Option<i64>> {
        Err(SqliteError::new(
            ErrorCode::ReadOnly,
            "table may not be modified",
        ))
    }

    /// Begins a transaction on this virtual table (`xBegin`).
    fn begin(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        Ok(())
    }

    /// Two-phase commit prepare/sync hook (`xSync`).
    fn sync(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        Ok(())
    }

    /// Commits a transaction on this virtual table (`xCommit`).
    fn commit(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        Ok(())
    }

    /// Rolls back a transaction on this virtual table (`xRollback`).
    fn rollback(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        Ok(())
    }

    /// Starts or records savepoint `idx` (`xSavepoint`).
    fn savepoint(&mut self, _ctx: &mut dyn VTabHostContext, _idx: usize) -> Result<()> {
        Ok(())
    }

    /// Releases savepoint `idx` (`xRelease`).
    fn release(&mut self, _ctx: &mut dyn VTabHostContext, _idx: usize) -> Result<()> {
        Ok(())
    }

    /// Rolls back to savepoint `idx` (`xRollbackTo`).
    fn rollback_to(&mut self, _ctx: &mut dyn VTabHostContext, _idx: usize) -> Result<()> {
        Ok(())
    }

    /// `pModule->xRename!=0`: whether this table implements [`Self::rename`]. ALTER TABLE ...
    /// RENAME TO codes `OP_VRename` only for such a table (alter.c `sqlite3AlterRenameTable`).
    fn has_rename(&self) -> bool {
        false
    }

    /// Notifies the virtual table that it is being renamed to `new_name` (`xRename`).
    fn rename(&mut self, _ctx: &mut dyn VTabHostContext, _new_name: &str) -> Result<()> {
        Ok(())
    }

    /// Destroys persistent storage when `DROP TABLE` is executed (`xDestroy`).
    fn destroy(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        Ok(())
    }

    /// Disconnects the in-memory virtual table instance (`xDisconnect`).
    fn disconnect(&mut self) -> Result<()> {
        Ok(())
    }

    /// `xIntegrity` (run by `PRAGMA integrity_check` / `quick_check` for a connected table):
    /// `Ok(None)` when nothing is wrong, `Ok(Some(text))` for a problem to report as a result
    /// row of the pragma, `Err` to fail the pragma.
    fn integrity(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        _schema: &str,
        _table: &str,
        _is_quick: bool,
    ) -> Result<Option<String>> {
        Ok(None)
    }

    /// Flushes any pending in-memory shadow mutations before external SQL reads or modifies a shadow table.
    fn flush_before_shadow_access(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        Ok(())
    }

    /// Invalidates any in-memory shadow-table cache when external SQL touches shadow tables directly.
    fn invalidate_shadow_cache(&mut self) {}
}

/// Cursor over a virtual table (`sqlite3_vtab_cursor`).
pub trait VirtualCursor: Send + Sync {
    /// Initializes or resets the cursor scan with arguments selected by `best_index` (`xFilter`).
    fn filter(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()>;

    /// `xFilter` as the port of C's VDBE calls it (`OP_VFilter`): `idx_num` / `idx_str` and the
    /// order of `args` are those of the plan of [`VirtualTable::best_index_calls`] (C's
    /// xBestIndex), which can differ from the plan of [`VirtualTable::best_index`] that
    /// [`Self::filter`] receives from the core's executor. `in_lists[i]` holds the values of
    /// argument `i` when it is the `ValueList` of an IN operator the module took whole
    /// (`sqlite3_vtab_in(.., 1)`, `sqlite3_vtab_in_first` / `_next`). The default is
    /// [`Self::filter`] (modules whose two plans are the same).
    fn filter_c(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        idx_str: Option<&str>,
        args: &[Value],
        _in_lists: &[Option<Vec<Value>>],
    ) -> Result<()> {
        self.filter(ctx, idx_num, idx_str, args)
    }

    /// Receives [`VTabIndexInfo::plan_hint`] of the chosen plan right before `filter`.
    fn set_plan_hint(&mut self, _hint: u64) {}

    /// Tells the cursor, right before `filter`, which columns the statement can ask for
    /// (bit `i` = column `i`, bit 63 = every column from 63 on).
    fn set_fetch_mask(&mut self, _mask: u64) {}

    /// Asks the cursor to work row by row: `filter` only positions it on the first row and
    /// the host then calls [`Self::next_ctx`], [`Self::column_ctx`] and [`Self::rowid_ctx`]
    /// while it is on a row. Returns whether the cursor supports it
    /// (a cursor that does not keeps answering from what `filter` read).
    fn set_lazy(&mut self, _lazy: bool) -> bool {
        false
    }

    /// Whether the host should register this positioned cursor when checking for writes.
    /// A live scan whose table checks its own read references can use those directly.
    fn needs_host_write_guard(&self) -> bool {
        true
    }

    /// Takes back [`Self::set_lazy`] on a filtered cursor that has not been stepped: the
    /// rest of the scan is read now and the cursor answers from it afterwards.
    fn unlazy(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        Ok(())
    }

    /// Advances the cursor to the next row (`xNext`).
    fn next(&mut self) -> Result<()>;

    /// [`Self::next`] with access to the host (a cursor that reads its shadow tables as it
    /// steps).
    fn next_ctx(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        self.next()
    }

    /// [`Self::column`] with access to the host.
    /// The subtypes (`sqlite3_value_subtype`) of the values the next `filter` call gets, one
    /// per argument; only called when one of them is not 0.
    fn set_arg_subtypes(&mut self, _subtypes: &[u8]) {}

    /// Ephemeral typed pointers passed as SQL NULL in the next `filter` argument list.
    fn set_arg_pointers(&mut self, _pointers: &[Option<crate::RuntimePointer>]) {}

    /// Passes over rows without reading them: counts the row the cursor is on and steps
    /// (`xNext`), again and again, until `max` rows are counted or the cursor is at its end.
    /// The steps are exactly the `next_ctx` calls the caller would make. `None`: not
    /// offered, the caller steps row by row. Must not be called at `eof()`.
    fn count_rows(&mut self, _ctx: &mut dyn VTabHostContext, _max: u64) -> Result<Option<u64>> {
        Ok(None)
    }

    fn column_ctx(&mut self, _ctx: &mut dyn VTabHostContext, col_idx: usize) -> Result<Value> {
        self.column(col_idx)
    }

    /// Returns true when the cursor has no current row (`xEof`).
    fn eof(&self) -> bool;

    /// Returns the value of column `col_idx` for the current row (`xColumn`).
    fn column(&self, col_idx: usize) -> Result<Value>;

    /// The bytes of a TEXT column value that are not valid UTF-8 (`sqlite3_result_text()` takes
    /// any bytes), when [`Self::column`] returned the lossy text of them. `None` when the
    /// value is exactly what `column` returned.
    fn column_raw_text(&self, _col_idx: usize) -> Option<Vec<u8>> {
        None
    }

    /// The typed pointer `xColumn` returns for column `col_idx` of the current row
    /// (`sqlite3_result_pointer()`, which the VDBE stores as `sqlite3VdbeMemSetPointer()`):
    /// when `Some`, it replaces the value [`Self::column`] returned (NULL). FTS3 returns its
    /// cursor so its auxiliary functions find it again (`sqlite3_value_pointer(.., "fts3cursor")`).
    fn column_pointer(&self, _col_idx: usize) -> Option<crate::RuntimePointer> {
        None
    }

    /// Returns the ephemeral result subtype (`sqlite3_result_subtype`) for column `col_idx`
    /// of the current row (`0` when no subtype applies, e.g. `74` for JSON values).
    fn column_subtype(&self, _col_idx: usize) -> u8 {
        0
    }

    /// Returns the 64-bit rowid for the current row (`xRowid`).
    fn rowid(&self) -> Result<i64>;

    /// [`Self::rowid`] with access to the host for cursors that read their shadow tables.
    fn rowid_ctx(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<i64> {
        self.rowid()
    }
}
