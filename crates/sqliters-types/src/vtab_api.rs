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

/// One prepared statement snapshot returned by the `sqlite_stmt` virtual table
/// (`ext/misc/stmt.c:218`, `sqlite3_next_stmt` + `sqlite3_stmt_status`).
#[derive(Debug, Clone)]
pub struct StmtVtabRow {
    pub sql: Option<String>,
    pub ncol: i32,
    pub ro: i32,
    pub busy: i32,
    pub nscan: i32,
    pub nsort: i32,
    pub naidx: i32,
    pub nstep: i32,
    pub reprep: i32,
    pub run: i32,
    pub mem: i32,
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
    /// A module that prepares a statement and steps it as two separate C calls (`rc =
    /// sqlite3_prepare_v2(...)` with `sqlite3_errmsg()` on failure, then `sqlite3_step()` /
    /// `sqlite3_finalize()` whose code alone it keeps): the outer `Err` is the prepare error
    /// (message of the nested statement), the inner one the step error.
    fn query_sql_staged(&mut self, sql: &str, params: &[Value]) -> Result<Result<Vec<Vec<Value>>>> {
        Ok(self.query_sql(sql, params))
    }
    /// [`VTabHostContext::query_sql`] with `sqlite3_prepare_v3()` flags, see [`Self::execute_sql_flags`].
    fn query_sql_flags(&mut self, sql: &str, params: &[Value], _prepare_flags: u32) -> Result<Vec<Vec<Value>>> {
        self.query_sql(sql, params)
    }
    /// Prepares `sql` with `prepare_flags` and immediately finalizes it (`sqlite3_prepare_v3` +
    /// `sqlite3_finalize`), returning any prepare error without executing the statement.
    fn prepare_check_flags(&mut self, sql: &str, prepare_flags: u32) -> Result<()> {
        self.query_sql_flags(sql, &[], prepare_flags).map(|_| ())
    }
    /// A module that steps a statement once and resets it (`if( SQLITE_ROW==sqlite3_step(p) ){
    /// ..column.. } sqlite3_reset(p)`, e.g. fts5's `PRAGMA data_version`): the first row, with
    /// no second step. `query_sql_flags` with the machine stopping after the first row.
    fn query_sql_first_row_flags(&mut self, sql: &str, params: &[Value], prepare_flags: u32) -> Result<Option<Vec<Value>>> {
        Ok(self.query_sql_flags(sql, params, prepare_flags)?.into_iter().next())
    }
    /// [`Self::query_sql_first_row_flags`] reading only column 0 as an integer (C:
    /// `sqlite3_column_int64(p, 0)`), avoiding intermediate `Vec<Vec<Value>>` allocations.
    fn query_sql_first_int_flags(&mut self, sql: &str, params: &[Value], prepare_flags: u32) -> Result<Option<i64>> {
        let row = self.query_sql_first_row_flags(sql, params, prepare_flags)?;
        Ok(row.map(|r| match r.first() {
            Some(Value::Integer(v)) => *v,
            Some(Value::Real(f)) => *f as i64,
            _ => 0,
        }))
    }
    /// [`Self::query_sql_first_row_flags`] copying column 0 bytes into `out` (C:
    /// `sqlite3_column_blob(p, 0)` / `sqlite3_column_bytes(p, 0)`). Returns `Ok(true)` if a row
    /// was returned, `Ok(false)` on `SQLITE_DONE`.
    fn query_sql_first_blob_flags(
        &mut self,
        sql: &str,
        params: &[Value],
        prepare_flags: u32,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        out.clear();
        let Some(row) = self.query_sql_first_row_flags(sql, params, prepare_flags)? else {
            return Ok(false);
        };
        match row.first() {
            Some(Value::Blob(b) | Value::RawText(b)) => out.extend_from_slice(b),
            Some(Value::Text(t)) => out.extend_from_slice(t.as_bytes()),
            _ => {}
        }
        Ok(true)
    }
    /// [`Self::query_sql_first_row_flags`] returning the [`RuntimePointer`] attached to column 0
    /// of the first row (C: `sqlite3_value_pointer(sqlite3_column_value(pStmt, 0), ...)`), or
    /// `Ok(None)` if no row was returned or column 0 carries no pointer.
    fn query_sql_first_pointer(&mut self, _sql: &str, _params: &[Value]) -> Result<Option<crate::RuntimePointer>> {
        Ok(None)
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
    /// Monotonic tuple `(total_changes, schema_generation, raw_data_version_sum)` that changes
    /// whenever any statement on this connection or an external connection modifies tables or
    /// schema, used by virtual tables (R-Tree / FTS5) to validate in-memory read caches.
    fn mutation_stamp(&self) -> (u64, u64, u32) {
        (0, 0, 0)
    }
    /// `db->flags & SQLITE_Defensive`.
    fn defensive(&self) -> bool {
        false
    }
    /// Sets `SQLITE_DBCONFIG_DEFENSIVE` and returns the previous value.
    fn set_defensive(&mut self, _on: bool) -> bool {
        false
    }
    /// Sets `SQLITE_DBCONFIG_WRITABLE_SCHEMA` and returns the previous value.
    fn set_writable_schema(&mut self, _on: bool) -> bool {
        false
    }
    /// Live prepared statements on this connection (`sqlite3_next_stmt` order: newest first),
    /// for the `sqlite_stmt` virtual table (`ext/misc/stmt.c:218`).
    fn stmt_vtab_rows(&mut self) -> Vec<StmtVtabRow> {
        Vec::new()
    }
    /// Connection-level status counters (`sqlite3_db_status64`), for `sqlite_memstat`
    /// (`ext/misc/memstat.c:250`).
    fn db_status64(&mut self, _op: i32, _reset: bool) -> Result<(i64, i64)> {
        Ok((0, 0))
    }
    /// Prepares `sql` on the connection and lists rows for `bytecode()` / `tables_used()`
    /// (`vdbevtab.c:366-409`, `vdbeaux.c:2331-2446`). Returns `Ok(None)` when `sql` is not a
    /// valid non-empty SQL statement (caller reports `"argument to ...() is not a valid SQL statement"`).
    fn bytecode_vtab_rows(
        &mut self,
        _sql: &str,
        _is_tables_used: bool,
        _show_subprograms: bool,
    ) -> Result<Option<Vec<(i64, Vec<Value>)>>> {
        Ok(None)
    }
    /// Lists rows for `bytecode()` / `tables_used()` from an ephemeral `"stmt-pointer"`
    /// (`vdbevtab.c:395`). Returns `Ok(None)` if the pointer is not a valid statement pointer.
    fn bytecode_vtab_rows_from_pointer(
        &mut self,
        _ptr: &crate::RuntimePointer,
        _is_tables_used: bool,
        _show_subprograms: bool,
    ) -> Result<Option<Vec<(i64, Vec<Value>)>>> {
        Ok(None)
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

    /// `sqlite3_blob_open(db, zDb, zTable, zColumn, iRow, wrFlag, &pBlob)` on this table's
    /// schema (vdbeblob.c:121-363): the handle runs vdbeblob.c's program on the connection.
    /// The handle is dropped where C closes it with `sqlite3_blob_close()` of a read-only
    /// handle; [`Self::blob_close`] closes it at once.
    fn blob_open(
        &mut self,
        _table: &str,
        _column: &str,
        _rowid: i64,
        _write: bool,
    ) -> Result<ModuleBlob> {
        Err(SqliteError::misuse("no blob access here"))
    }

    /// `sqlite3_blob_reopen(pBlob, iRow)`.
    fn blob_reopen(&mut self, _blob: &mut ModuleBlob, _rowid: i64) -> Result<()> {
        Err(SqliteError::misuse("no blob access here"))
    }

    /// `sqlite3_blob_bytes(pBlob)`.
    fn blob_bytes(&self, _blob: &ModuleBlob) -> usize {
        0
    }

    /// `sqlite3_blob_read(pBlob, z, n, iOffset)`.
    fn blob_read(&mut self, _blob: &mut ModuleBlob, _buf: &mut [u8], _offset: usize) -> Result<()> {
        Err(SqliteError::misuse("no blob access here"))
    }

    /// `sqlite3_blob_write(pBlob, z, n, iOffset)`.
    fn blob_write(&mut self, _blob: &mut ModuleBlob, _data: &[u8], _offset: usize) -> Result<()> {
        Err(SqliteError::misuse("no blob access here"))
    }

    /// `sqlite3_blob_close(pBlob)`.
    fn blob_close(&mut self, _blob: ModuleBlob) -> Result<()> {
        Ok(())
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

}

/// An open `sqlite3_blob` of a module; the core owns what is inside.
pub struct ModuleBlob(pub Box<dyn std::any::Any + Send>);

impl std::fmt::Debug for ModuleBlob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ModuleBlob")
    }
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

    /// Optional error message to return if `xBestIndex` is re-entered on this same virtual table
    /// while an outer `best_index_lent` is still on the call stack (e.g., FTS5 `pConfig->bLock`
    /// check for recursively defined external content tables, `fts5_main.c:648`, trunk `ef6e3ba`).
    #[doc(hidden)]
    fn reentrant_best_index_error(&self) -> Option<&'static str> {
        None
    }

    /// Opens a new cursor over this virtual table (`xOpen`).
    fn open(&self) -> Result<Box<dyn VirtualCursor>>;

    /// [`Self::open`] with access to the host connection (e.g. a module whose `xOpen` runs SQL).
    fn open_ctx(&self, _ctx: &mut dyn VTabHostContext) -> Result<Box<dyn VirtualCursor>> {
        self.open()
    }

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

    /// Optional error returned when a transaction/update callback (`xSavepoint`, `xRelease`,
    /// `xRollbackTo`, `xUpdate`) attempts to re-enter this virtual table while it is already
    /// executing a callback (e.g. `vec1` `vec1CheckRecursion`, trunk `8b7c885` / `9c1e089`).
    fn reentrant_error(&self) -> Option<SqliteError> {
        None
    }

    /// Optional stateless `xBestIndex` callback used when this table is checked out
    /// (e.g. a trigger on a shadow table preparing a query against `vec1(...)` during
    /// `xUpdate`). In C, `vec1BestIndexMethod` does not check `bBusy` and succeeds at
    /// prepare time so the reentrancy error fires at execution time (`xSavepoint`/`xFilter`).
    fn reentrant_best_index_fn(
        &self,
    ) -> Option<fn(&mut VTabIndexInfo, &mut dyn VTabIndexInfoCalls) -> Result<()>> {
        None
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

    /// [`Self::disconnect`] with access to the host connection (trunk d574594: `xDisconnect` may
    /// invoke recursive SQL on the connection).
    fn disconnect_ctx(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        self.disconnect()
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

    /// [`Self::eof`] with access to the host connection.
    fn eof_ctx(&mut self, _ctx: &mut dyn VTabHostContext) -> bool {
        self.eof()
    }

    /// Closes the cursor (`xClose`) with access to the host connection.
    fn close_ctx(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        Ok(())
    }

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
