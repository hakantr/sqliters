//! `sqliters` — Zero-dependency Rust port of SQLite 3.54.1's rollback-journal and WAL storage and SQL engine,
//! interoperable with SQLite Format 3 database files (`UTF-8`, `UTF-16le`, `UTF-16be`).
#![forbid(unsafe_code)]
//!
//! # Quick Start
//!
//! ```
//! use sqliters::{Connection, Value};
//!
//! let conn = Connection::open_in_memory()?;
//! conn.execute("
//!     PRAGMA foreign_keys = ON;
//!     CREATE TABLE departments (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
//!     CREATE TABLE employees (
//!         id INTEGER PRIMARY KEY,
//!         dept_id INTEGER NOT NULL REFERENCES departments(id) ON DELETE CASCADE,
//!         name TEXT NOT NULL
//!     );
//!     INSERT INTO departments VALUES (1, 'Ar-Ge');
//!     INSERT INTO employees VALUES (10, 1, 'Ada');
//! ")?;
//!
//! let res = conn.query(
//!     "SELECT e.name, d.name AS dept FROM employees e JOIN departments d ON d.id = e.dept_id WHERE d.id = ?1",
//!     &[Value::Integer(1)],
//! )?;
//! assert_eq!(res.column_names, vec!["name", "dept"]);
//! assert_eq!(res.rows.len(), 1);
//! assert_eq!(res.rows[0].get_str(0), Some("Ada"));
//! assert_eq!(res.rows[0].get_str(1), Some("Ar-Ge"));
//! # Ok::<(), sqliters::SqliteError>(())
//! ```
//!
//! # Architecture (`sqlite/src/*` -> `crates/sqliters-*`)
//! - [`types`] (`sqliters-types`): Error codes, limits, 9-byte big-endian varints, `Value` / `TypeAffinity` / `Collation` / `TextEncoding`, Format 4 records.
//! - [`vfs`] (`sqliters-vfs`): OS & in-memory Virtual File System with POSIX `fcntl` advisory byte-range locking (`os.h`, `os_unix.c`, `memvfs.c`).
//! - [`pager`] (`sqliters-pager`): 100-byte database header, page cache, rollback journal (`-journal`), lock-coordinated hot-journal recovery, and savepoints (`pager.c`, `pcache1.c`).
//! - [`btree`] (`sqliters-btree`): Table B+Trees (`0x05`/`0x0d`), Index B-Trees (`0x02`/`0x0a`), overflow chains, freelist, and `PRAGMA integrity_check` (`btree.c`).
//! - [`syntax`] (`sqliters-syntax`): SQLite 3.56.0 tokenizer and `is_complete` DFA (`tokenize.c`, `complete.c`).
//! - `sqliters-codegen`: Single Lemon `parse.y` SQL parser and VDBE bytecode generator (`parse.y`, `build.c`, `expr.c`, `select.c`, `where.c`, …).
//! - [`vdbe`] (`sqliters-vdbe`): Bytecode VM, cursors, sorter, scalar & aggregate SQL functions (`vdbe.c`, `func.c`, `date.c`).
//! - [`core`] (`sqliters-core`): `sqlite_schema` catalog, SQL-to-VDBE compiler, relational query engine, foreign keys, DDL/DML/PRAGMAs, and [`Connection`] / [`Statement`] API.

pub use sqliters_btree as btree;
pub use sqliters_core as core;
pub use sqliters_ext as ext;
pub use sqliters_pager as pager;
pub use sqliters_syntax as syntax;
pub use sqliters_types as types;
pub use sqliters_vdbe as vdbe;
pub use sqliters_vfs as vfs;

#[doc(hidden)]
pub use sqliters_core::TestBlobHandle;
pub use sqliters_core::{
    ThreadingMode,
    AuthorizerAction, AuthorizerCallback, AuthorizerResult, AutoVacuumPagesCallback, Backup, BackupStepResult, Blob,
    CloseError, CollationCallback, CollationDestroy, CollationRegistry, ColumnSchema, CommitHookCallback, Connection,
    ConnectionOpenOptions, DbStatModule, DeclaredVTabSchema, ExecutionContext,
    ExtensionCapabilities, ExtensionDescriptor, ExtensionRegistry,
    ForeignKeySchema, Fts5AuxRegistry, Fts5Module, Fts5VocabModule,
    FunctionRegistry, IndexSchema, InterruptHandle, JsonEachModule,
    JsonTreeModule, JsonbEachModule, JsonbTreeModule, MutationContext, MutationOrigin,
    MutationPipeline, MutationRow, PragmaVTabModule, PrepareMode, ProgressCallback,
    SQLITE_PREPARE_DONT_LOG, SQLITE_PREPARE_FROM_DDL, SQLITE_PREPARE_NORMALIZE, SQLITE_PREPARE_NO_VTAB,
    SQLITE_PREPARE_PERSISTENT, ProgressTracker, QueryOutput, QueryResult, RTreeCoordMode, RTreeModule, RollbackHookCallback,
    Row, SQLITE_DEFAULT_WAL_AUTOCHECKPOINT, SQLITE_MAX_TRIGGER_DEPTH, SQLITE_MAX_TRIGGER_STEPS,
    ScalarFunctionCallback, ScalarFunctionDef, Schema, Statement, StepResult, TableSchema,
    TraceHookCallback, TriggerEventKind, TriggerSchema, UpdateHookCallback, UpdateHookEvent,
    VTabInstanceKey, VTabRegistry, VirtualTableDef, WindowAggregateInstance, WindowFunctionDef,
};
#[cfg(feature = "ext-series")]
pub use sqliters_core::GenerateSeriesModule;
#[cfg(feature = "x-cdc")]
pub use sqliters_core::{CdcEvent, CdcFilter, CdcOperation, CdcSubscription};
#[cfg(feature = "x-resource-governor")]
pub use sqliters_core::QueryLimits;
#[cfg(feature = "rbu-code")]
pub use sqliters_core::rbu;
#[cfg(feature = "vec1")]
pub use sqliters_core::vec1;
pub use sqliters_pager::{
    AutoVacuumMode, DatabaseHeader, JournalMode, LockingMode, WalCheckpointMode,
    WalCheckpointResult,
};
pub use sqliters_syntax::{
    ColumnRef, ConflictAction, FkAction, QualifiedName, is_complete, is_empty_or_comment,
    split_first_statement, tokenize,
};
pub use sqliters_types::{
    AggregateStepId, Collation, ConflictResolutionEffect, CustomCollation, DatabaseId,
    DatabaseKind, ErrorCode, ExecutionServices, FunctionFlags, LockGeometry, MAX_DB_SLOTS, Pgno,
    Result, RowMutationEvent, RowMutationOp, RuntimeValue, SQLITE_DEFAULT_PAGE_SIZE,
    SQLITE_FILE_HEADER, SQLITE_MAX_ATTACHED, SQLITE_SOURCE_ID, SQLITE_VERSION,
    SQLITE_VERSION_NUMBER, SqliteError, StorageClass, TextEncoding, TypeAffinity, VTabConfigOption,
    VTabConflictMode, VTabConstraint, VTabConstraintOp, VTabConstraintUsage, VTabHostContext,
    VTabIndexInfo, VTabOrderBy, VTabRiskFlags, VTabUpdateOperation, Value, VirtualCursor,
    VirtualTable, VirtualTableModule, fallible_sort_by,
};
pub use sqliters_vdbe::BtreeAccess;
pub use sqliters_vfs::{LockLevel, MemoryVfs, OpenFlags, OsVfs, SyncFlags, Vfs, VfsFile};

/// Returns the SQLite library version string (`"3.56.0"`), matching `sqlite3_libversion()`.
///
/// ```
/// assert_eq!(sqliters::libversion(), "3.56.0");
/// assert_eq!(sqliters::libversion_number(), 3_056_000);
/// ```
#[inline]
pub const fn libversion() -> &'static str {
    SQLITE_VERSION
}

/// Returns the SQLite library version integer (`3_056_000`), matching `sqlite3_libversion_number()`.
#[inline]
pub const fn libversion_number() -> u32 {
    SQLITE_VERSION_NUMBER
}
