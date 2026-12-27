//! Multi-database slot manager (`db->aDb` in `sqlite/src/sqliteInt.h`, `attach.c`, `build.c`).
//!
//! Slot layout matches SQLite 3.54.1:
//! - Slot `0` ([`DatabaseId::MAIN`]): `"main"` — always present and open.
//! - Slot `1` ([`DatabaseId::TEMP`]): `"temp"` — name `"temp"` is always reserved in slot `1`, while
//!   its [`Btree`] is lazily opened on first access (`sqlite3OpenTempDatabase`).
//! - Slots `2..nDb`: attached databases (up to `max_attached`, default [`SQLITE_MAX_ATTACHED`] = `10`).
//!   Detaching slot `k >= 2` shifts slots `(k + 1)..nDb` left by 1 (`sqlite3CollapseDatabaseArray`).
#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use sqliters_btree::{AutoVacuumPagesCallback, Btree};
use sqliters_pager::{AutoVacuumMode, LockingMode, PagerOpenOptions, TransactionState, WalCheckpointMode};
use sqliters_syntax::{QualifiedName, TriggerTiming};
use sqliters_types::{
    DatabaseId, DatabaseKind, ErrorCode, LockGeometry, Result, SQLITE_MAX_ATTACHED, SQLITE_MAX_FUNCTION_ARG, SqliteError,
    TextEncoding,
};
use sqliters_vdbe::BtreeAccess;
use sqliters_vfs::Vfs;

use crate::schema::{Schema, TableSchema, ViewSchema};
use crate::trigger::{
    SQLITE_MAX_TRIGGER_DEPTH, SQLITE_MAX_TRIGGER_STEPS, TriggerSchema,
    is_reserved_trigger_or_system_name,
};

/// Resolved relation (either a table or a view) located in [`DatabaseSet`].
#[derive(Debug, Clone)]
pub enum ResolvedRelation {
    Table(Box<TableSchema>),
    View(Box<ViewSchema>),
}

/// Borrowed relation reference located in [`DatabaseSet`] without cloning [`TableSchema`] or [`ViewSchema`].
#[derive(Debug, Clone, Copy)]
pub enum RelationRef<'a> {
    CatalogTable,
    Table(&'a TableSchema),
    View(&'a ViewSchema),
}

/// Connection-unique monotonic identity for a database schema instance.
///
/// Unlike numeric [`DatabaseId`] slot indices — which shift left when an earlier attached
/// database is detached (`sqlite3CollapseDatabaseArray`) — a [`SchemaInstanceId`] is never reused
/// on the same connection. Lifecycle hooks such as [`DatabaseSet::detach_temp_triggers`] match
/// against [`SchemaInstanceId`] (`Trigger::pTabSchema` in `attach.c:63-74`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SchemaInstanceId(pub u64);

/// Connection `PRAGMA temp_store` backing policy (`0 = DEFAULT`, `1 = FILE`, `2 = MEMORY`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TempStoreMode {
    /// Default compile-time temporary storage (`SQLITE_TEMP_STORE = 1` -> file-backed).
    #[default]
    Default = 0,
    /// Explicit file-backed temporary storage (`PRAGMA temp_store = FILE` / `1`).
    File = 1,
    /// Explicit heap-memory temporary storage (`PRAGMA temp_store = MEMORY` / `2`).
    Memory = 2,
}

impl TempStoreMode {
    /// Returns `true` when temporary databases should use in-memory backing (`MEMORY`).
    #[inline]
    pub const fn is_memory(self) -> bool {
        matches!(self, Self::Memory)
    }

    /// Numeric value reported by `PRAGMA temp_store`.
    #[inline]
    pub const fn as_int(self) -> i64 {
        self as i64
    }

    /// Parses a `PRAGMA temp_store = ...` value matching `getTempStore` (`pragma.c:141-151`).
    pub fn from_pragma_str(s: &str) -> Self {
        match sqliters_codegen::pragma::get_temp_store(s) {
            1 => Self::File,
            2 => Self::Memory,
            _ => Self::Default,
        }
    }
}

/// Metadata binding a `TEMP` trigger to the [`SchemaInstanceId`] of its target table (`pTabSchema`).
///
/// When the referenced attached database is detached, [`DatabaseSet::detach_temp_triggers`]
/// redirects `target_schema_instance_id` to `TEMP`'s [`SchemaInstanceId`] (`attach.c:63-74`) so
/// a subsequently attached database reusing the same numeric [`DatabaseId`] slot never inherits
/// stale trigger bindings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TempTriggerBinding {
    pub trigger_name: String,
    pub target_schema_instance_id: SchemaInstanceId,
    pub target_table_name: String,
}

/// Default maximum page count per database (`SQLITE_MAX_PAGE_COUNT` in `sqliteLimit.h`).
pub const SQLITE_MAX_PAGE_COUNT: u32 = 0xffff_fffe;

/// The `sqlite_stat1` rows `sqlite3AnalysisLoad()` reads (`SELECT tbl,idx,stat FROM
/// "%w".sqlite_stat1`, analyze.c:1850), in the order that scan returns them.
pub(crate) type StatRows = Vec<(String, Option<String>, String)>;

/// What a load of C's schema reads from the b-tree in its read transaction: the rows of
/// `SELECT*FROM"%w".sqlite_master ORDER BY rowid` (prepare.c:392) and the `sqlite_stat1` rows
/// `sqlite3AnalysisLoad()` reads right after them (prepare.c:550).
#[derive(Clone, Default)]
pub(crate) struct LoadRows {
    pub rows: Vec<sqliters_codegen::build_tab::SchemaRow>,
    pub stat: StatRows,
    #[cfg(feature = "stat4")]
    pub stat4: Vec<sqliters_codegen::sqliteint::Stat4Row>,
    /// The records of the same scan (rowid, payload), for the catalog the old loader keeps: it
    /// is built from the rows of this one read, not from a second scan of the b-tree.
    pub raw: Vec<(i64, Vec<u8>)>,
    /// The payloads of the `sqlite_stat1` scan (root page, records) when it was a rowid table.
    pub stat_raw: Option<(u32, Vec<Vec<u8>>)>,
}

/// History of `Schema.tblHash` mutations (initial names in rowid order, then `(inserted, name)` log).
pub(crate) type TblHashLog = (Vec<String>, Vec<(bool, String)>);

/// Shared in-memory schema state stored in [`sqliters_btree::SharedSlot`] (`BtShared.pSchema`
/// in `sqlite/src/btreeInt.h:448` / `sqlite3BtreeSchema`, `btree.c:11586`).
///
/// Only sharable b-trees (`slot.btree.as_ref().and_then(|bt| bt.shared_slot())`) use this;
/// `TEMP` (slot 1) is never sharable. The state stays alive as long as `BtShared.nRef > 0`
/// (`removeFromSharingList`, `btree.c:2866-2900`) and is dropped automatically when the last
/// connection sharing the cache closes.
#[derive(Default)]
pub(crate) struct SharedSchemaState {
    pub schema: Schema,
    pub c_loaded: bool,
    pub c_generation: i32,
    pub c_clear_seq: u64,
    pub version: u64,
    pub rows: Option<LoadRows>,
    pub c_stat_reverse: bool,
    pub c_tbl_hash: Option<TblHashLog>,
    pub c_rowest_clamped: bool,
    pub c_rowest_tables: std::collections::HashSet<String>,
}


/// Single entry in [`DatabaseSet`] (`struct Db` in `sqlite/src/sqliteInt.h`).
pub struct DbSlot {
    /// Schema name (`"main"`, `"temp"`, or attached alias).
    pub name: String,
    /// Underlying [`Btree`] (`None` only for unopened `"temp"` in slot `1`).
    pub btree: Option<Btree>,
    /// Parsed in-memory catalog for this database slot.
    pub schema: Schema,
    /// `sqlite3ResetOneSchema()` cleared this database's schema while a statement failed
    /// (`resetSchemaOnFault`, vdbe.c:9656): the catalogue is read again from the file once the
    /// statement's rollback has restored it.
    pub reset_on_fault: bool,
    /// Monotonic unique identity for this slot's schema lifetime.
    pub schema_instance_id: SchemaInstanceId,
    /// C's `Schema.iGeneration`: the number of times a loaded schema of this database was
    /// cleared (`sqlite3SchemaClear`); operand P4 of `OP_Transaction` in C's programs.
    pub c_generation: i32,
    /// C's `DB_SchemaLoaded` of this database as far as the core can tell: a statement that
    /// reads the schema was prepared since the schema was last cleared.
    pub c_loaded: bool,
    /// The number of times C's schema of this database was cleared (sqlite3SchemaClear, also
    /// when it was not loaded): the generator's kept schema objects of the database are loaded
    /// again after each.
    pub(crate) c_clear_seq: u64,
    /// `sqlite_stat1` of this database was written by a statement and not read back by ANALYZE
    /// since: C's in-memory statistics may differ from the core's (which may have re-read
    /// them). C's code generator (the port) then reports the tables of this database as
    /// unsupported.
    pub c_stat_dirty: bool,
    /// Tables and indexes (lower case; an index as "<table>\u{1}<index>") that had
    /// statistics the last time C read `sqlite_stat1` into its current schema objects.
    pub c_stat_seen: std::collections::HashSet<String>,
    /// Tables whose statistics C keeps from an earlier read although the row is gone
    /// (`sqlite3AnalysisLoad()` does not reset `Table.nRowLogEst`, `szTabRow`, nor the
    /// `unordered` / `noskipscan` / `sz=` state of an index): the port reports them as
    /// unsupported until C's schema is reset or the table object is dropped.
    pub c_stat_stale: std::collections::HashSet<String>,
    /// Tables (lower case) created by a CREATE TABLE statement of this connection since C last
    /// ran `sqlite3AnalysisLoad()` on this database: their indexes still carry the row
    /// estimates `sqlite3CreateIndex()` gave them (`sqlite3DefaultRowEst()` with the key
    /// column count of that moment - before `convertToWithoutRowidTable()` removed redundant
    /// PRIMARY KEY columns), because the "set appropriate defaults on all indexes not in the
    /// sqlite_stat1 table" pass has not seen them yet.
    pub c_incremental: std::collections::HashSet<String>,
    /// `PRAGMA reverse_unordered_selects` (SQLITE_ReverseOrder) at C's last
    /// `sqlite3AnalysisLoad()` of this database: analysisLoader() then read the sqlite_stat1
    /// rows in reverse rowid order, and the last row of a table sets its `nRowLogEst`.
    pub c_stat_reverse: bool,
    /// C's `Schema.tblHash` history since the schema was last loaded, when it is not the hash
    /// of a fresh load (`None`: a load of the current objects in rowid order gives C's hash):
    /// the names (tables, views, virtual tables) of the last load in rowid order, then the
    /// names inserted (`true`, OP_ParseSchema) and removed (`false`, OP_DropTable) since. The
    /// iteration order of the hash (ANALYZE, REINDEX) depends on it.
    pub c_tbl_hash: Option<(Vec<String>, Vec<(bool, String)>)>,
    /// ALTER TABLE RENAME TO / RENAME COLUMN / DROP COLUMN ran its "after rename" schema test
    /// (`renameTestSchema()`) after C reloaded this schema: `sqlite_rename_test()` parsed every
    /// CREATE INDEX statement, and `sqlite3CreateIndex()` -> `sqlite3DefaultRowEst()` raised
    /// the `nRowLogEst` of each indexed table to at least 99 (until C next reads the
    /// statistics or reloads the schema).
    pub c_rowest_clamped: bool,
    /// Tables (lower case) whose `nRowLogEst` the prepare of a CREATE INDEX statement raised to
    /// 99 in C (`sqlite3CreateIndex()` -> `sqlite3DefaultRowEst()` on the live table) since C
    /// last read the statistics or loaded this schema.
    pub c_rowest_tables: std::collections::HashSet<String>,
    /// Tables (lower case) with `TF_MaybeReanalyze` on C's live table: the planner used their
    /// statistics since C loaded this schema (where.c). Written while a statement is prepared
    /// (the generator sees the connection read-only), read by "PRAGMA optimize".
    pub c_maybe_reanalyze: std::sync::Mutex<std::collections::HashSet<String>>,
    /// The rows of `SELECT*FROM"%w".sqlite_master ORDER BY rowid` (prepare.c:392) read from the
    /// schema table b-tree for the load of C's schema the next prepare does
    /// ([`DbSlot::c_prefetch_schema_rows`]), with the generation they were read at. The
    /// generator sees the connection read-only, so the scan is done before the prepare.
    pub(crate) c_schema_rows: std::sync::Mutex<Option<(u64, LoadRows)>>,
    /// The kept rows were handed to a load of C's schema (a prepare that was lent the
    /// connection): they are dropped when that prepare ends.
    pub(crate) c_schema_rows_used: std::sync::atomic::AtomicBool,
    /// The `sqlite_stat1` rows of the load in progress (`sqlite3AnalysisLoad()` reads them
    /// right after the schema rows, prepare.c:550, analyze.c:1850): handed over by the
    /// generator's `Host::schema_rows`, taken by its `Host::stat1_rows`.
    pub(crate) c_stat_load: std::sync::Mutex<Option<StatRows>>,
    /// The `sqlite_stat4` rows of the load in progress (`analyze.c:1898`).
    #[cfg(feature = "stat4")]
    pub(crate) c_stat4_load: std::sync::Mutex<Option<Vec<sqliters_codegen::sqliteint::Stat4Row>>>,
    /// Whether URI `8_3_names=1` short super-journal/sidecar naming is enabled on this slot.
    pub enable_8_3_names: bool,
    /// Whether this database handle was opened with `SQLITE_OPEN_URI` (`btree.c:2634`).
    pub opened_with_uri: bool,
    /// Number of active [`crate::backup::Backup`] handles using this slot as source or destination.
    pub active_backups: usize,
    /// Leaf dirty-page/restart trackers registered by active [`crate::backup::Backup`] handles reading this slot.
    pub backup_trackers: Vec<Arc<std::sync::Mutex<sqliters_btree::BackupTracker>>>,
    /// Last [`SharedSchemaState::version`] synchronized into this slot (for sharable b-trees).
    pub(crate) shared_schema_version: u64,
}

impl DbSlot {
    /// sqlite3SchemaClear: discard the generator's loaded-schema metadata.
    /// The generator's kept schema objects of this database are loaded again (a reset of C's
    /// schema: see `c_clear_seq`).
    pub(crate) fn note_c_schema_reset(&mut self) {
        self.c_clear_seq += 1;
    }

    /// Puts `schema` in place of the catalog of this database. The generator's kept schema
    /// objects are then those of a schema C has reset (`sqlite3ResetOneSchema()` /
    /// `sqlite3SchemaClear()`, build.c:652-690) and are loaded again by the next prepare.
    pub(crate) fn replace_schema(&mut self, schema: Schema) {
        self.schema = schema;
        self.note_c_schema_reset();
    }

    pub(crate) fn c_clear_schema(&mut self) {
        self.note_c_schema_reset();
        let was_local_loaded = self.c_loaded;
        if let Some(shared_slot) = self.btree.as_ref().and_then(|bt| bt.shared_slot()).cloned() {
            let new_ver = shared_slot.with_shared_schema(SharedSchemaState::default, |st| {
                let was_loaded = was_local_loaded || st.c_loaded;
                if was_loaded {
                    st.c_generation = st.c_generation.max(self.c_generation) + 1;
                    self.c_generation = st.c_generation;
                }
                st.c_loaded = false;
                st.schema = Schema::default();
                st.rows = None;
                st.c_clear_seq = st.c_clear_seq.max(self.c_clear_seq) + 1;
                st.c_tbl_hash = None;
                st.c_rowest_clamped = false;
                st.c_rowest_tables.clear();
                st.version += 1;
                st.version
            });
            self.shared_schema_version = new_ver;
            self.c_loaded = false;
            self.c_stat_dirty = false;
            self.c_stat_seen.clear();
            self.c_stat_stale.clear();
            self.c_incremental.clear();
            self.c_tbl_hash = None;
            self.c_rowest_clamped = false;
            self.c_rowest_tables.clear();
            self.c_maybe_reanalyze.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
            *self.c_schema_rows.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            return;
        }
        if !self.c_loaded {
            return;
        }
        self.c_generation += 1;
        self.c_loaded = false;
        self.c_stat_dirty = false;
        self.c_stat_seen.clear();
        self.c_stat_stale.clear();
        self.c_incremental.clear();
        self.c_tbl_hash = None;
        self.c_rowest_clamped = false;
        self.c_rowest_tables.clear();
        self.c_maybe_reanalyze.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    }

    /// Pulls shared-cache in-memory schema state (`BtShared.pSchema`, `sqlite3BtreeSchema`)
    /// into this slot whenever another connection sharing the same `SharedSlot` loaded,
    /// modified, or cleared the schema. Must be called while `self.btree` holds its mutex.
    pub(crate) fn sync_from_shared_schema(&mut self) {
        let Some(shared_slot) = self.btree.as_ref().and_then(|bt| bt.shared_slot()).cloned() else {
            return;
        };
        let pulled = shared_slot.with_shared_schema(SharedSchemaState::default, |st| {
            if st.version == self.shared_schema_version {
                return None;
            }
            Some((
                st.version,
                st.schema.clone(),
                st.c_loaded,
                st.c_generation,
                st.c_clear_seq,
                st.rows.clone(),
                st.c_stat_reverse,
                st.c_tbl_hash.clone(),
                st.c_rowest_clamped,
                st.c_rowest_tables.clone(),
            ))
        });
        let Some((
            version,
            schema,
            c_loaded,
            c_generation,
            c_clear_seq,
            rows,
            c_stat_reverse,
            c_tbl_hash,
            c_rowest_clamped,
            c_rowest_tables,
        )) = pulled
        else {
            return;
        };
        self.schema = schema;
        self.c_loaded = c_loaded;
        self.c_generation = c_generation;
        // Bump `c_clear_seq` so this connection's local codegen `SchemaCache` rebuilds from
        // the shared in-memory schema (`rows`) on next prepare.
        self.c_clear_seq = self.c_clear_seq.max(c_clear_seq) + 1;
        self.c_stat_reverse = c_stat_reverse;
        self.c_tbl_hash = c_tbl_hash;
        self.c_rowest_clamped = c_rowest_clamped;
        self.c_rowest_tables = c_rowest_tables;
        self.shared_schema_version = version;
        if c_loaded {
            if let Some(rows) = rows {
                self.c_store_schema_rows(rows);
            }
        } else {
            *self.c_schema_rows.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }

    /// Publishes this slot's loaded/updated in-memory schema into `SharedSlot::shared_schema`
    /// (`BtShared.pSchema`) so other connections sharing the cache observe it without reloading
    /// from disk (`shared8.test`).
    pub(crate) fn publish_to_shared_schema(&mut self, rows: Option<LoadRows>) {
        let Some(shared_slot) = self.btree.as_ref().and_then(|bt| bt.shared_slot()).cloned() else {
            return;
        };
        let rows = rows.or_else(|| self.c_peek_schema_rows());
        let new_ver = shared_slot.with_shared_schema(SharedSchemaState::default, |st| {
            st.schema = self.schema.clone();
            st.c_loaded = self.c_loaded;
            st.c_generation = self.c_generation;
            st.c_clear_seq = st.c_clear_seq.max(self.c_clear_seq);
            if let Some(r) = rows {
                st.rows = Some(r);
            }
            st.c_stat_reverse = self.c_stat_reverse;
            st.c_tbl_hash = self.c_tbl_hash.clone();
            st.c_rowest_clamped = self.c_rowest_clamped;
            st.c_rowest_tables = self.c_rowest_tables.clone();
            st.version += 1;
            st.version
        });
        self.shared_schema_version = new_ver;
    }

    /// Reads current `sqlite_master` + `sqlite_stat1` rows from an active b-tree transaction
    /// and publishes the updated schema into `SharedSlot::shared_schema`.
    pub(crate) fn publish_shared_schema_from_btree(&mut self) {
        if self.btree.as_ref().and_then(|bt| bt.shared_slot()).is_none() {
            return;
        }
        let rows = if let Some(bt) = self.btree.as_mut()
            && bt.holds_mutex()
        {
            if let Ok((mut srows, raw)) = Self::read_schema_rows(bt) {
                let (stat, stat_raw) = Self::read_stat1_rows(bt, &srows);
                #[cfg(feature = "stat4")]
                let stat4 = Self::read_stat4_rows(bt, &srows);
                for t in self.schema.tables.iter().filter(|t| t.imposter != 0) {
                    srows.push(sqliters_codegen::build_tab::SchemaRow {
                        ty: "table".into(),
                        name: t.name.clone(),
                        tbl_name: t.name.clone(),
                        rootpage: t.root_pgno,
                        sql: Some(t.raw_sql.clone()),
                        ..Default::default()
                    });
                }
                Some(LoadRows {
                    rows: srows,
                    stat,
                    #[cfg(feature = "stat4")]
                    stat4,
                    raw,
                    stat_raw,
                })
            } else {
                None
            }
        } else {
            None
        };
        self.publish_to_shared_schema(rows);
    }

    /// Updates `SharedSlot::shared_schema` after `OP_DropTable` / `OP_DropIndex` /
    /// `OP_DropTrigger` unlinks an object from `self.schema` without re-reading disk.
    pub(crate) fn publish_shared_schema_unlink(&mut self, opcode: u8, name: &str) {
        let Some(shared_slot) = self.btree.as_ref().and_then(|bt| bt.shared_slot()).cloned() else {
            return;
        };
        let is = |n: &str| n.eq_ignore_ascii_case(name);
        let new_ver = shared_slot.with_shared_schema(SharedSchemaState::default, |st| {
            st.schema = self.schema.clone();
            st.c_loaded = self.c_loaded;
            st.c_generation = self.c_generation;
            st.c_clear_seq = st.c_clear_seq.max(self.c_clear_seq);
            st.c_tbl_hash = self.c_tbl_hash.clone();
            st.c_rowest_clamped = self.c_rowest_clamped;
            st.c_rowest_tables = self.c_rowest_tables.clone();
            if let Some(ref mut lr) = st.rows {
                if opcode == sqliters_vdbe::opcodes::OP_DropTable {
                    lr.rows.retain(|r| {
                        !(is(&r.name) && matches!(r.ty.as_str(), "table" | "view"))
                            && !(r.ty == "index" && is(&r.tbl_name))
                    });
                    lr.stat.retain(|r| !is(&r.0));
                } else if opcode == sqliters_vdbe::opcodes::OP_DropIndex {
                    lr.rows.retain(|r| !(r.ty == "index" && is(&r.name)));
                    lr.stat.retain(|r| r.1.as_deref().is_none_or(|i| !is(i)));
                } else {
                    lr.rows.retain(|r| !(r.ty == "trigger" && is(&r.name)));
                }
            }
            st.version += 1;
            st.version
        });
        self.shared_schema_version = new_ver;
    }

    /// Keeps `SharedSchemaState.schema.schema_cookie` in sync after `OP_SetCookie(1, ...)`.
    pub(crate) fn publish_cookie_to_shared_schema(&mut self) {
        let Some(shared_slot) = self.btree.as_ref().and_then(|bt| bt.shared_slot()).cloned() else {
            return;
        };
        let cookie = self.schema.schema_cookie;
        let new_ver = shared_slot.with_shared_schema(SharedSchemaState::default, |st| {
            st.schema.schema_cookie = cookie;
            st.version += 1;
            st.version
        });
        self.shared_schema_version = new_ver;
    }

    /// Returns the in-memory `LoadRows` kept on `SharedSlot::shared_schema` when this slot is
    /// sharable and loaded (`shared8.test`: codegen populates its local `SchemaCache` without
    /// re-reading a wiped disk `sqlite_master`).
    pub(crate) fn shared_schema_rows(&self) -> Option<LoadRows> {
        let shared_slot = self.btree.as_ref().and_then(|bt| bt.shared_slot())?;
        shared_slot.with_shared_schema(SharedSchemaState::default, |st| {
            st.c_loaded.then(|| st.rows.clone()).flatten()
        })
    }

    /// `sqlite3InitOne()` (prepare.c:392-402): the rows of `SELECT*FROM"%w".sqlite_master ORDER BY
    /// rowid` (`WHERE type<>'trigger'` on a read-only database, prepare.c:394-399), read from the
    /// schema table b-tree as `sqlite3_exec()` hands them to `sqlite3InitCallback()`: every
    /// column as text (a BLOB is its bytes), the statement ending at its first NUL (`argv[]` are C
    /// strings). The caller has the b-tree in a read transaction.
    pub(crate) fn read_schema_rows(
        bt: &mut Btree,
    ) -> sqliters_types::Result<(Vec<sqliters_codegen::build_tab::SchemaRow>, Vec<(i64, Vec<u8>)>)> {
        use sqliters_types::Value;
        let enc = bt.encoding();
        let writable_schema = bt.writable_schema();
        // prepare.c:404 (trunk 5291906): read all rows on read-only DBs too; sqlite3InitCallback
        // skips only trigger rows whose SQL starts with "CREATE TRIGGER ".
        let raw = crate::schema::scan_table_incremental(bt, 1)?;
        let mut rows = Vec::with_capacity(raw.len());
        for (_, payload) in &raw {
            let cols = sqliters_types::record::decode_record_with_encoding(payload, enc)?;
            // (prepare.c:114 argv[3]==0: corruptSchema(), reported by the load that gates the
            // schema; with PRAGMA writable_schema the row is left out)
            let root_null = cols.get(3).is_none_or(|v| matches!(v, Value::Null));
            if root_null && writable_schema {
                continue;
            }
            let text = |v: Option<&Value>| match v {
                Some(Value::Blob(b)) => Some(String::from_utf8_lossy(b).into_owned()),
                Some(Value::Null) | None => None,
                Some(other) => Some(other.as_str().map_or_else(|| other.to_text_lossy(), str::to_owned)),
            };
            // sqlite3GetUInt32(argv[3], ..)
            let rootpage = match cols.get(3) {
                Some(Value::Text(t)) => t.trim().parse::<u32>().unwrap_or(0),
                Some(other) => other.as_i64().unwrap_or(0) as u32,
                None => 0,
            };
            let sql = text(cols.get(4)).map(|mut t| {
                if let Some(n) = t.find('\0') {
                    t.truncate(n);
                }
                t
            });
            let sql_raw = if enc == sqliters_types::TextEncoding::Utf8 {
                Self::extract_record_raw_bytes(payload, 4).filter(|b| std::str::from_utf8(b).is_err())
            } else {
                None
            };
            // sqlite3GetUInt32(argv[3], &db->init.newTnum)==0 (prepare.c:135)
            let root_invalid = match cols.get(3) {
                Some(Value::Text(t)) => t.trim().parse::<u32>().is_err(),
                Some(other) => other.as_i64().is_none_or(|v| u32::try_from(v).is_err()),
                None => false,
            };
            rows.push(sqliters_codegen::build_tab::SchemaRow {
                ty: text(cols.first()).unwrap_or_default(),
                name: text(cols.get(1)).unwrap_or_default(),
                tbl_name: text(cols.get(2)).unwrap_or_default(),
                rootpage,
                sql,
                sql_raw,
                name_null: matches!(cols.get(1), None | Some(Value::Null)),
                root_null,
                root_invalid,
            });
        }
        Ok((rows, raw))
    }

    /// Extracts the raw bytes of a TEXT/BLOB column from a serialized SQLite record (up to the
    /// first NUL byte) without lossy UTF-8 conversion, preserving invalid UTF-8 DDL bytes on
    /// `sqlite_schema` loads (`alter-11.*`).
    fn extract_record_raw_bytes(record: &[u8], col_idx: usize) -> Option<Vec<u8>> {
        let (hdr_size_u64, mut hdr_pos) = sqliters_types::varint::get_varint(record).ok()?;
        let hdr_size = usize::try_from(hdr_size_u64).ok()?;
        if hdr_size > record.len() || hdr_pos > hdr_size {
            return None;
        }
        let mut body_pos = hdr_size;
        let mut idx = 0usize;
        while hdr_pos < hdr_size {
            let (st, used) = sqliters_types::varint::get_varint(&record[hdr_pos..hdr_size]).ok()?;
            hdr_pos += used;
            let len = sqliters_types::record::serial_type_len(st).ok()?;
            let end = body_pos.checked_add(len)?;
            if end > record.len() {
                return None;
            }
            if idx == col_idx {
                if st >= 12 {
                    let slice = &record[body_pos..end];
                    let nul = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
                    return Some(slice[..nul].to_vec());
                }
                return None;
            }
            body_pos = end;
            idx += 1;
        }
        None
    }

    /// `sqlite3AnalysisLoad()` (analyze.c:1850): "SELECT tbl,idx,stat FROM %Q.sqlite_stat1" run
    /// when "(pStat1 = sqlite3FindTable(db, "sqlite_stat1", zDb)) && IsOrdinaryTable(pStat1)",
    /// read from the table's b-tree in the read transaction of the schema read. `schema` is the
    /// rows [`Self::read_schema_rows`] gave (the table's `CREATE` statement names the columns).
    pub(crate) fn read_stat1_rows(
        bt: &mut Btree, schema: &[sqliters_codegen::build_tab::SchemaRow],
    ) -> (StatRows, Option<(u32, Vec<Vec<u8>>)>) {
        use sqliters_types::Value;
        let Some(row) = schema.iter().find(|r| r.ty == "table" && r.name.eq_ignore_ascii_case("sqlite_stat1")) else {
            return (Vec::new(), None);
        };
        let Some(sql) = row.sql.as_deref() else { return (Vec::new(), None) };
        if row.rootpage <= 1 {
            return (Vec::new(), None);
        }
        // column positions from the CREATE statement: "CREATE TABLE sqlite_stat1(tbl,idx,stat)"
        let (Some(open), Some(close)) = (sql.find('('), sql.rfind(')')) else { return (Vec::new(), None) };
        if close <= open || sql[close..].to_ascii_lowercase().contains("without") {
            return (Vec::new(), None);
        }
        let mut cols: Vec<String> = Vec::new();
        let (mut depth, mut start) = (0i32, open + 1);
        let body = &sql[..close];
        for (i, c) in body.char_indices().skip_while(|(i, _)| *i <= open) {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                ',' if depth == 0 => {
                    cols.push(sql[start..i].trim().to_ascii_lowercase());
                    start = i + 1;
                }
                _ => {}
            }
        }
        cols.push(sql[start..close].trim().to_ascii_lowercase());
        let pos = |n: &str| cols.iter().position(|c| {
            let name = c.split_whitespace().next().unwrap_or("").trim_matches(|ch| ch == '"' || ch == '`' || ch == '[' || ch == ']');
            name == n
        });
        let (Some(it), Some(ii), Some(is)) = (pos("tbl"), pos("idx"), pos("stat")) else { return (Vec::new(), None) };
        let enc = bt.encoding();
        let Ok(raw) = crate::schema::scan_table_incremental(bt, row.rootpage) else { return (Vec::new(), None) };
        let payloads: Vec<Vec<u8>> = raw.iter().map(|(_, p)| p.clone()).collect();
        let text = |v: Option<&Value>| match v {
            None | Some(Value::Null) => None,
            Some(Value::Blob(b)) | Some(Value::RawText(b)) => Some(String::from_utf8_lossy(b).into_owned()),
            Some(Value::Text(t)) => Some(t.clone()),
            Some(other) => Some(other.to_text_lossy()),
        };
        let mut out = Vec::with_capacity(raw.len());
        for (_, payload) in raw {
            let Ok(vals) = sqliters_types::record::decode_record_with_encoding(&payload, enc) else { continue };
            // analysisLoader(): "if( argv==0 || argv[0]==0 || argv[2]==0 ) return 0;"
            let (Some(tbl), Some(stat)) = (text(vals.get(it)), text(vals.get(is))) else { continue };
            out.push((tbl, text(vals.get(ii)), stat));
        }
        (out, Some((row.rootpage, payloads)))
    }

    /// `loadStat4()` (`analyze.c:1898`) for the initial schema load (`sqlite3InitOne`): read
    /// `SELECT idx,neq,nlt,ndlt,sample FROM sqlite_stat4` directly from the b-tree, ignoring
    /// missing/corrupt schema errors (as `sqlite3InitOne` ignores `sqlite3AnalysisLoad` errors).
    #[cfg(feature = "stat4")]
    pub(crate) fn read_stat4_rows(
        bt: &mut Btree,
        schema: &[sqliters_codegen::build_tab::SchemaRow],
    ) -> Vec<sqliters_codegen::sqliteint::Stat4Row> {
        use sqliters_types::Value;
        let Some(row) = schema.iter().find(|r| r.ty == "table" && r.name.eq_ignore_ascii_case("sqlite_stat4")) else {
            return Vec::new();
        };
        let Some(sql) = row.sql.as_deref() else {
            return Vec::new();
        };
        if row.rootpage <= 1 {
            return Vec::new();
        }
        let (Some(open), Some(close)) = (sql.find('('), sql.rfind(')')) else {
            return Vec::new();
        };
        if close <= open || sql[close..].to_ascii_lowercase().contains("without") {
            return Vec::new();
        }
        let mut cols: Vec<String> = Vec::new();
        let (mut depth, mut start) = (0i32, open + 1);
        let body = &sql[..close];
        for (i, c) in body.char_indices().skip_while(|(i, _)| *i <= open) {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                ',' if depth == 0 => {
                    cols.push(sql[start..i].trim().to_ascii_lowercase());
                    start = i + 1;
                }
                _ => {}
            }
        }
        cols.push(sql[start..close].trim().to_ascii_lowercase());
        let pos = |n: &str| {
            cols.iter().position(|c| {
                let name = c
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_matches(|ch| ch == '"' || ch == '`' || ch == '[' || ch == ']');
                name == n
            })
        };
        let (Some(ii), Some(ieq), Some(ilt), Some(idlt), Some(isamp)) =
            (pos("idx"), pos("neq"), pos("nlt"), pos("ndlt"), pos("sample"))
        else {
            return Vec::new();
        };
        let enc = bt.encoding();
        let Ok(raw) = crate::schema::scan_table_incremental(bt, row.rootpage) else {
            return Vec::new();
        };
        let text = |v: Option<&Value>| match v {
            None | Some(Value::Null) => None,
            Some(Value::Blob(b)) | Some(Value::RawText(b)) => Some(String::from_utf8_lossy(b).into_owned()),
            Some(Value::Text(t)) => Some(t.clone()),
            Some(other) => Some(other.to_text_lossy()),
        };
        let blob = |v: Option<&Value>| match v {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Blob(b)) | Some(Value::RawText(b)) => b.clone(),
            Some(Value::Text(t)) => t.as_bytes().to_vec(),
            Some(other) => other.to_text_lossy().into_bytes(),
        };
        let mut out = Vec::with_capacity(raw.len());
        for (_, payload) in raw {
            let Ok(vals) = sqliters_types::record::decode_record_with_encoding(&payload, enc) else {
                continue;
            };
            let Some(idx_name) = text(vals.get(ii)) else {
                continue;
            };
            out.push((
                idx_name,
                text(vals.get(ieq)).unwrap_or_default(),
                text(vals.get(ilt)).unwrap_or_default(),
                text(vals.get(idlt)).unwrap_or_default(),
                blob(vals.get(isamp)),
            ));
        }
        out
    }

    /// Keeps the rows [`Self::read_schema_rows`] read for the load of C's schema the next
    /// prepare does ([`Self::c_schema_rows`]).
    pub(crate) fn c_store_schema_rows(&mut self, rows: LoadRows) {
        let stamp = self.c_rows_stamp();
        *self.c_schema_rows.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((stamp, rows));
    }

    /// What the rows of [`Self::c_schema_rows`] were read at: the schema's generation and the
    /// schema cookie (a change of either means the rows are not those of C's schema now).
    fn c_rows_stamp(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let cookie = self
            .btree
            .as_ref()
            .map(|bt| {
                if bt.holds_mutex() {
                    bt.pager().header().schema_cookie
                } else {
                    self.schema.schema_cookie
                }
            });
        (self.c_clear_seq, self.schema_instance_id.0, cookie).hash(&mut h);
        h.finish()
    }

    /// Whether rows read for a load of C's schema are kept and still current (nothing changed
    /// since: [`Self::c_take_schema_rows`] would give them).
    pub(crate) fn c_has_schema_rows(&self) -> bool {
        let stamp = self.c_rows_stamp();
        self.c_schema_rows.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().is_some_and(|(s, _)| *s == stamp)
    }

    /// Drops the rows kept for the loads of a prepare (see [`Self::c_peek_schema_rows`]).
    pub(crate) fn c_drop_kept_schema_rows(&self) {
        if self.c_schema_rows_used.swap(false, std::sync::atomic::Ordering::Relaxed) {
            self.c_schema_rows.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        }
    }

    /// [`Self::c_peek_schema_rows`] for the load of a prepare that was lent the connection.
    pub(crate) fn c_peek_schema_rows_for_load(&self) -> Option<LoadRows> {
        let rows = self.c_peek_schema_rows()?;
        self.c_schema_rows_used.store(true, std::sync::atomic::Ordering::Relaxed);
        Some(rows)
    }

    /// [`Self::c_take_schema_rows`] leaving the rows kept: the probe that only sees the
    /// connection loads C's schema from them and discards it; the load that stays reads the
    /// same rows (one read of the schema table per load, prepare.c:392).
    pub(crate) fn c_peek_schema_rows(&self) -> Option<LoadRows> {
        let guard = self.c_schema_rows.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.as_ref().filter(|(stamp, _)| *stamp == self.c_rows_stamp()).map(|(_, rows)| rows.clone())
    }

    /// The rows [`Self::c_prefetch_schema_rows`] read, if nothing changed since.
    pub(crate) fn c_take_schema_rows(&self) -> Option<LoadRows> {
        let (stamp, rows) = self.c_schema_rows.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()?;
        (stamp == self.c_rows_stamp()).then_some(rows)
    }

    /// Whether the generator's kept schema objects of this database at `at` are still C's
    /// schema of it (not cleared since, and loaded): `false` means the next prepare loads the
    /// schema of this database anew.
    pub(crate) fn c_position_valid(&self, at: sqliters_codegen::sqliteint::SchemaPos) -> bool {
        self.schema_instance_id.0 == at.database && self.c_clear_seq == at.generation && self.c_loaded
    }


    /// Reloads `self.schema` from `self.btree` using `self.name` for `SchemaFixer` permanent-view
    /// schema validation.
    pub fn reload_schema(&mut self) -> Result<()> {
        let bt = self
            .btree
            .as_mut()
            .ok_or_else(|| SqliteError::misuse("database slot closed"))?;
        // (the catalog of the old loader follows the schema C has; C's reset of it, where there is
        // one, is noted where C makes it)
        self.schema = Schema::load_for_schema(bt, Some(&self.name))?;
        Ok(())
    }

    /// `reload_schema` for `OP_ParseSchema` with a WHERE clause: see `Schema::load_for_parse_schema`.
    pub fn reload_schema_for_parse(&mut self) -> Result<()> {
        let bt = self
            .btree
            .as_mut()
            .ok_or_else(|| SqliteError::misuse("database slot closed"))?;
        self.schema = Schema::load_for_parse_schema(bt, Some(&self.name))?;
        Ok(())
    }

    /// Attaches a leaf backup tracker to this slot and its underlying pager (if open).
    pub fn attach_backup_tracker(
        &mut self,
        tracker: Arc<std::sync::Mutex<sqliters_btree::BackupTracker>>,
    ) {
        if !self
            .backup_trackers
            .iter()
            .any(|existing| Arc::ptr_eq(existing, &tracker))
        {
            self.backup_trackers.push(Arc::clone(&tracker));
        }
        if let Some(ref mut bt) = self.btree {
            bt.pager_mut().attach_backup_tracker(tracker);
        }
    }

    /// Detaches a leaf backup tracker from this slot and its underlying pager (if open).
    pub fn detach_backup_tracker(
        &mut self,
        tracker: &Arc<std::sync::Mutex<sqliters_btree::BackupTracker>>,
    ) {
        self.backup_trackers
            .retain(|existing| !Arc::ptr_eq(existing, tracker));
        if let Some(ref mut bt) = self.btree {
            bt.pager_mut().detach_backup_tracker(tracker);
        }
    }
}

/// Per-handle live metadata for an open [`crate::blob::Blob`] registered in [`DatabaseSet`].
#[derive(Debug, Clone)]
pub struct OpenBlobState {
    pub handle_id: u64,
    pub schema_instance_id: SchemaInstanceId,
    pub db_name: String,
    pub table_name: String,
    pub column_name: String,
    /// `pBlob->pTab` as the pre-update functions read it (`None` without the pre-update hook)
    pub preupdate_table: Option<std::sync::Arc<sqliters_types::PreUpdateTable>>,
    pub col_idx: usize,
    pub root_pgno: sqliters_types::Pgno,
    pub rowid: i64,
    pub byte_len: usize,
    pub read_write: bool,
    /// Whether this handle started the B-tree read/write transaction on `db_slot` when opened.
    pub started_slot_tx: bool,
    /// Set to `true` when the target row is modified/deleted or when the table/schema is invalidated.
    pub expired: bool,
    /// The b-tree cursor of a read-only handle was saved by a ROLLBACK that did not change
    /// the schema (`sqlite3BtreeTripAllCursors(.., writeOnly)` only saves cursors that
    /// cannot write): the next read restores it, which gives `SQLITE_MOVED`, and the row is
    /// looked up again (`blobReadWriteRetry`).
    pub moved: bool,
    /// Set to `true` when the table or schema itself was dropped/altered/rolled-back/detached,
    /// preventing even [`crate::blob::Blob::reopen`] from succeeding.
    pub table_invalidated: bool,
    /// vdbeblob.c blobReadWrite: "v->rc = rc" - the error of a write, which
    /// sqlite3_blob_close's sqlite3VdbeFinalize() then halts the statement with.
    pub write_error: Option<sqliters_types::SqliteError>,
    /// `Incrblob.pCsr`: the handle's b-tree cursor, parked in the cursor list of the b-tree of
    /// `db_name` so that writes and rollbacks of other statements reach it.
    pub cursor: Option<sqliters_btree::btcursor::BcParked>,
    /// `Incrblob.iOffset`: where the value starts in the payload of the row.
    pub col_offset: usize,
    /// `c_expire_seq` when the blob was opened (`v->expired == 1` check in `vdbeblob.c:514`,
    /// trunk 1e167bc).
    pub compiled_c_expire_seq: u64,
    /// `c_expire_using_stamp` of the blob's database when opened (`vdbeblob.c:514`).
    pub compiled_c_expire_using: u64,
}

impl std::fmt::Debug for DbSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbSlot")
            .field("name", &self.name)
            .field("is_open", &self.btree.is_some())
            .field("schema_instance_id", &self.schema_instance_id)
            .field("enable_8_3_names", &self.enable_8_3_names)
            .finish()
    }
}

pub const SQLITE_MAX_EXPR_DEPTH: usize = 1000;
pub const SQLITE_MAX_COLUMN: usize = 2000;
pub const SQLITE_HARD_MAX_COLUMN: usize = 32_767;

/// Connection database array (`db->aDb[0..db->nDb]`) managing `"main"`, lazy `"temp"`, and
/// attached databases (`2..nDb`).
pub struct DatabaseSet {
    /// The generator's schema objects (C's `Schema` of each database, see
    /// `sqliters_codegen::sqliteint::SchemaCache`): kept between generator runs.
    pub(crate) c_schema_cache: std::sync::Mutex<Option<Box<sqliters_codegen::sqliteint::SchemaCache>>>,
    /// The schema objects a prepare in progress lent to the prepares inside it
    /// (`sqliters_codegen::sqliteint::Parse::with_schema_lent`).
    pub(crate) c_schema_lent: std::sync::Mutex<Option<Box<sqliters_codegen::sqliteint::SchemaCache>>>,
    slots: Vec<DbSlot>,
    #[cfg(feature = "unlock-notify")]
    owner_conn_id: u64,
    max_attached: usize,
    enable_view: bool,
    enable_trigger: bool,
    dqs_dml: bool,
    /// `SQLITE_DqsDDL` (`SQLITE_DBCONFIG_DQS_DDL`).
    dqs_ddl: bool,
    /// `SQLITE_NoCkptOnClose` applies to every pager owned by the connection.
    pub(crate) no_ckpt_on_close: bool,
    /// SQLITE_DBCONFIG_LEGACY_FILE_FORMAT (`SQLITE_LegacyFileFmt`).
    legacy_file_format: bool,
    /// SQLITE_OPEN_NOFOLLOW in the connection's open flags (db->openFlags), used by ATTACH.
    pub(crate) open_nofollow: bool,
    /// SQLITE_OPEN_READONLY in `db->openFlags` (set in openDatabase before sqlite3ParseUri, so a
    /// `mode=ro` of the main database's URI does not reach it): what ATTACH starts from.
    pub(crate) open_readonly: bool,
    /// `db->openFlags & (SQLITE_OPEN_SHAREDCACHE|SQLITE_OPEN_PRIVATECACHE)` (main.c:3622):
    /// what ATTACH starts its flags from (attach.c:203).
    pub(crate) open_cache_flags: u32,
    /// `SQLITE_ResetDatabase` (`SQLITE_DBCONFIG_RESET_DATABASE`).
    pub(crate) reset_database: bool,
    /// `SQLITE_TESTCTRL_IMPOSTER` on: `(db->init.iDb, db->init.imposterTable,
    /// db->init.newTnum)` - a CREATE TABLE then only builds the table object over b-tree
    /// `newTnum` (`db->init.busy`).
    pub(crate) imposter: Option<(DatabaseId, i32, u32)>,
    /// What `sqlite3RunVacuum` changes of `db->flags`, `db->mDbFlags`, `db->init.iDb` and
    /// `db->openFlags` while its SQL runs (vacuum.c:206-215, 249, 277-279).
    pub(crate) vacuum: Option<VacuumState>,
    expr_depth_limit: usize,
    max_column_ceiling: usize,
    column_limit: usize,
    function_arg_limit: usize,
    trigger_steps_limit: usize,
    trigger_depth_limit: usize,
    /// `db->flags & SQLITE_CorruptRdOnly`: a statement failed with SQLITE_CORRUPT inside the
    /// open transaction; writes are refused until the transaction ends.
    corrupt_rdonly: bool,
    /// `db->flags & SQLITE_CacheSpill` (`PRAGMA cache_spill`; on by default).
    pub(crate) cache_spill: bool,
    next_schema_instance_id: u64,
    temp_store: TempStoreMode,
    /// The connection-owned TEMP Schema survives its Btree being closed.
    temp_schema_cache_size: i32,
    disk_vfs: Arc<dyn Vfs>,
    default_page_size: u32,
    /// Page size of a database file created by ATTACH: the library default the connection
    /// was opened with. `PRAGMA page_size` of another database does not change it (C:
    /// `attachFunc` opens the b-tree without calling `sqlite3BtreeSetPageSize`).
    attach_page_size: u32,
    auto_vacuum_pages: Option<AutoVacuumPagesCallback>,
    lock_geometry: LockGeometry,
    interrupt_flag: Arc<AtomicBool>,
    temp_trigger_bindings: Vec<TempTriggerBinding>,
    xferopt_delta: std::sync::atomic::AtomicU64,
    open_blobs: std::collections::HashMap<u64, OpenBlobState>,
    vtab_registry: crate::vtab::VTabRegistry,
    /// Nesting depth of running DDL statements (schema-cookie scopes).
    ddl_cookie_depth: u32,
    /// `PRAGMA analysis_limit` (`sqlite3.nAnalysisLimit`): approximate number of index rows
    /// `ANALYZE` examines per index; `0` = no limit.
    analysis_limit: i32,
    /// SQLITE_LIMIT_WORKER_THREADS; reference default 0 and hard limit 8.
    pub(crate) worker_threads_limit: i32,
    /// `db->nSpill`: bytes the sorters of closed cursors wrote to temporary files.
    pub(crate) sorter_spill: Arc<std::sync::atomic::AtomicU64>,
    /// The `db->aLimit[]` entries kept here (indexed by the SQLITE_LIMIT_* id): SQL_LENGTH,
    /// COMPOUND_SELECT, VDBE_OP, LIKE_PATTERN_LENGTH, VARIABLE_NUMBER, PARSER_DEPTH and
    /// SCHEMA. The others have their own fields.
    pub(crate) c_limits: [i32; SQLITE_N_LIMIT],
    /// `db->nVdbeExec`, `db->nPrepare`, `db->mxRecursion`, and `db->aLimit[SQLITE_LIMIT_RECURSION]`
    /// (trunk 0fe0bc3).
    pub(crate) recursion: Arc<RecursionState>,
    /// `PRAGMA cell_size_check` (`SQLITE_CellSizeCk` in `sqlite3.flags`), applied to every
    /// database of the connection, including ones opened later.
    cell_size_check: bool,
    /// The boolean `db->flags` pragmas that only C's code generator reads (see
    /// [`DatabaseSet::c_flag`]): bits whose value differs from C's default.
    c_flags_toggled: u64,
    /// `db->nNoVtabExec`: number of nested `Vdbe::exec` calls running a
    /// `SQLITE_PREPARE_NO_VTAB` statement (sqliteInt.h:1771, vdbeapi.c:941; trunk f600b79).
    pub(crate) n_no_vtab_exec: usize,
    /// `PRAGMA case_sensitive_like` (`sqlite3RegisterLikeFunctions`)
    c_case_sensitive_like: bool,
    c_prepare_unloaded: bool,
    c_cookie_ahead: Option<usize>,
    /// The ALTER TABLE statement being run has rewritten the catalogue and read it again
    /// (C's `OP_ParseSchema` with P4==0, before the after-rename checks).
    pub c_alter_reparsed: bool,
    /// The database the running ALTER TABLE changes (see [`Self::c_alter_note_reparsed`]).
    pub c_alter_db: Option<usize>,
    /// An ALTER TABLE could not read its schema again (OP_ParseSchema failed, and with it
    /// sqlite3ResetAllSchemasOfConnection): the statement's rollback leaves every schema
    /// unloaded, to be read again by the next statement.
    pub c_schema_load_failed: bool,
    /// `sqlite3_extended_result_codes()`: `db->errMask` is 0xffffffff instead of 0xff.
    pub c_extended_result_codes: bool,
    c_analyzed: Vec<usize>,
    c_encoding_fixed: bool,
    /// `db->pParse != 0` (prepare.c:733-734, 627-628): a statement is being prepared; the
    /// nesting depth, since a callback of the prepare can prepare another statement.
    c_parse_depth: u32,
    /// Number of times C would have run `sqlite3ExpirePreparedStatements(db, 0)` (`OP_Expire`
    /// with P1=0: ANALYZE, DETACH, a flag pragma): a statement of the port of C's virtual
    /// machine that is running then fails with SQLITE_ABORT_ROLLBACK at its next
    /// `OP_OpenRead`.
    c_expire_seq: u64,
    /// Number of times `sqlite3ExpireRunningStatements` ran on rollback while `nVdbeExec > 1`
    /// (main.c:1555, vdbeaux.c:5441; trunk ddce6cc): expires only running writers.
    c_writer_expire_seq: u64,
    /// `db->pVtabSync != 0` nesting depth (`sqlite3VtabInSync`, trunk ddce6cc): true while
    /// virtual table `xSync`, `xCommit`, or `xRollback` callbacks are running.
    vtab_in_sync_depth: usize,
    /// The b-trees (database, root page) an index search is positioned in while a collating
    /// function runs SQL: a nested statement may read them but not write them (U6).
    pub(crate) index_searches: Vec<(usize, u32)>,
    /// `sqlite3ExpireStmtsUsingSchema(db, iDb, ...)` calls, per database (vdbeaux.c:5407)
    c_expire_using: [u64; 32],
    /// `DB_ResetWanted` of each database (build.c sqlite3ResetOneSchema)
    c_reset_wanted: u32,
    c_ddl_rollback_expire_seq: Option<u64>,
    /// sqlite3.nextPagesize, shared by every schema; invalid requests replace older ones.
    pub(crate) next_page_size: i32,
    /// sqlite3.nextAutovac: the last request, even if the Btree refused to change.
    pub(crate) next_auto_vacuum: Option<AutoVacuumMode>,
    /// sqlite3.szMmap: inherited by subsequently attached/opened databases.
    pub(crate) mmap_limit: i64,
    sorter_mmap_limit: Option<Arc<AtomicI32>>,
    #[cfg(feature = "test-diagnostics")]
    pub(crate) fail_next_window_sort_reserve: bool,
}

impl std::fmt::Debug for DatabaseSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DatabaseSet")
            .field("slots", &self.slots)
            .field("max_attached", &self.max_attached)
            .field("temp_store", &self.temp_store)
            .finish()
    }
}

impl DatabaseSet {
    /// `sqlite3BtreeEnterAll(db)` (btmutex.c:200-222): locks the `BtShared` of every sharable
    /// handle of the connection (in ascending slot order via `btreeLockCarefully`).
    pub(crate) fn enter_btrees(&mut self) {
        let mut handles: Vec<&mut Btree> = self
            .slots_mut()
            .iter_mut()
            .filter_map(|slot| slot.btree.as_mut())
            .filter(|bt| bt.sharable())
            .collect();
        if !handles.is_empty() {
            Btree::enter_all(&mut handles);
            for slot in self.slots_mut() {
                if slot.btree.as_ref().is_some_and(|bt| bt.sharable() && bt.holds_mutex()) {
                    slot.sync_from_shared_schema();
                }
            }
        }
    }

    /// `sqlite3BtreeLeaveAll(db)` (btmutex.c:209-222).
    pub(crate) fn leave_btrees(&mut self) {
        let mut handles: Vec<&mut Btree> = self
            .slots_mut()
            .iter_mut()
            .filter_map(|slot| slot.btree.as_mut())
            .filter(|bt| bt.sharable())
            .collect();
        if !handles.is_empty() {
            Btree::leave_all(&mut handles);
        }
    }

    /// `sqlite3VdbeEnter(p)` (vdbeaux.c:2125-2142): locks only the sharable handles selected by
    /// `mask` (skipping `temp`, index 1), while remaining deadlock-safe via `btreeLockCarefully`.
    pub(crate) fn enter_btrees_mask(&mut self, mask: u32) {
        let effective = mask & !(1u32 << 1);
        if effective == 0 {
            return;
        }
        // Fast path: single selected database with no other sharable handle locked yet (the
        // common case for `sqlite3_step` on a single-table query) avoids heap allocation and sorting.
        if effective.is_power_of_two() {
            let target = effective.trailing_zeros() as usize;
            let any_other_locked = self.slots.iter().enumerate().any(|(i, s)| {
                i != target && s.btree.as_ref().is_some_and(|bt| bt.sharable() && bt.holds_mutex())
            });
            if !any_other_locked {
                if let Some(slot) = self.slots.get_mut(target)
                    && let Some(bt) = slot.btree.as_mut()
                    && bt.sharable()
                {
                    bt.enter();
                    slot.sync_from_shared_schema();
                }
                return;
            }
        }
        let mut handles: Vec<(&mut Btree, bool)> = self
            .slots_mut()
            .iter_mut()
            .enumerate()
            .filter_map(|(i, slot)| {
                let bt = slot.btree.as_mut()?;
                if !bt.sharable() {
                    return None;
                }
                let want = i < 32 && (effective & (1u32 << i)) != 0;
                Some((bt, want))
            })
            .collect();
        if handles.iter().any(|(_, want)| *want) {
            Btree::enter_selected(&mut handles);
            for (i, slot) in self.slots_mut().iter_mut().enumerate() {
                if i != 1
                    && i < 32
                    && (effective & (1u32 << i)) != 0
                    && slot.btree.as_ref().is_some_and(|bt| bt.sharable() && bt.holds_mutex())
                {
                    slot.sync_from_shared_schema();
                }
            }
        }
    }

    /// `sqlite3VdbeLeave(p)` (vdbeaux.c:2144-2160): leaves the sharable handles selected by `mask`.
    pub(crate) fn leave_btrees_mask(&mut self, mask: u32) {
        if mask == 0 {
            return;
        }
        for (i, slot) in self.slots_mut().iter_mut().enumerate() {
            if i != 1
                && i < 32
                && (mask & (1u32 << i)) != 0
                && let Some(bt) = slot.btree.as_mut()
                && bt.sharable()
            {
                bt.leave();
            }
        }
    }

    /// Enters a newly opened sharable handle (`ATTACH`, attach.c:260-273) carefully against all
    /// sharable handles already held by this connection (`btreeLockCarefully`, btmutex.c:90-136).
    pub(crate) fn enter_new_btree(&mut self, new_bt: &mut Btree) {
        if !new_bt.sharable() {
            return;
        }
        let mut existing: Vec<&mut Btree> = self
            .slots_mut()
            .iter_mut()
            .filter_map(|slot| slot.btree.as_mut())
            .filter(|bt| bt.sharable())
            .collect();
        new_bt.enter_carefully(&mut existing);
    }

    /// `sqlite3BtreeHoldsAllMutexes(db)` (btmutex.c:228-245).
    #[inline]
    pub(crate) fn all_btrees_held(&self) -> bool {
        self.slots.iter().all(|slot| {
            slot.btree.as_ref().is_none_or(|bt| bt.holds_mutex())
        })
    }

    /// Current wall-clock timestamp in Unix milliseconds without requiring `main_btree`'s
    /// shared-cache mutex when running under a partial `lockMask`.
    #[inline]
    pub(crate) fn current_unix_millis(&self) -> i64 {
        if self.main_btree().holds_mutex() {
            self.main_btree().pager().vfs().current_unix_millis()
        } else {
            self.disk_vfs.current_unix_millis()
        }
    }

    /// Creates a new [`DatabaseSet`] with open `"main"` in slot `0` and lazy `"temp"` reserved in slot `1`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mut main_btree: Btree,
        main_schema: Schema,
        disk_vfs: Arc<dyn Vfs>,
        default_page_size: u32,
        lock_geometry: LockGeometry,
        temp_store: TempStoreMode,
        main_enable_8_3_names: bool,
        interrupt_flag: Arc<AtomicBool>,
    ) -> Self {
        // main.c:3578 (`SQLITE_ENABLE_OVERSIZE_CELL_CHECK`): enable SQLITE_CellSizeCk by default.
        if cfg!(feature = "oversize-cell-check") {
            main_btree.set_cell_size_check(true);
        }
        let slots = vec![
            DbSlot {
                name: "main".to_owned(),
                btree: Some(main_btree),
                schema: main_schema,
                schema_instance_id: SchemaInstanceId(1),
                reset_on_fault: false,
                c_generation: 0,
                c_loaded: false,
                c_clear_seq: 0,
                c_stat_dirty: false,
                c_stat_seen: Default::default(),
                c_stat_stale: Default::default(),
                c_incremental: Default::default(),
                c_stat_reverse: false,
                c_tbl_hash: None,
                c_rowest_clamped: false,
                c_rowest_tables: Default::default(),
                c_maybe_reanalyze: Default::default(),
                c_schema_rows: Default::default(),
                c_schema_rows_used: Default::default(),
                c_stat_load: Default::default(),
                #[cfg(feature = "stat4")]
                c_stat4_load: Default::default(),
                enable_8_3_names: main_enable_8_3_names,
                opened_with_uri: false,
                active_backups: 0,
                backup_trackers: Vec::new(),
                shared_schema_version: 0,
            },
            DbSlot {
                name: "temp".to_owned(),
                btree: None,
                schema: Schema::default(),
                schema_instance_id: SchemaInstanceId(2),
                reset_on_fault: false,
                c_generation: 0,
                c_loaded: false,
                c_clear_seq: 0,
                c_stat_dirty: false,
                c_stat_seen: Default::default(),
                c_stat_stale: Default::default(),
                c_incremental: Default::default(),
                c_stat_reverse: false,
                c_tbl_hash: None,
                c_rowest_clamped: false,
                c_rowest_tables: Default::default(),
                c_maybe_reanalyze: Default::default(),
                c_schema_rows: Default::default(),
                c_schema_rows_used: Default::default(),
                c_stat_load: Default::default(),
                #[cfg(feature = "stat4")]
                c_stat4_load: Default::default(),
                enable_8_3_names: false,
                opened_with_uri: false,
                active_backups: 0,
                backup_trackers: Vec::new(),
                shared_schema_version: 0,
            },
        ];
        let mut set = Self {
            slots,
            max_attached: SQLITE_MAX_ATTACHED,
            enable_view: true,
            enable_trigger: true,
            dqs_dml: true,
            dqs_ddl: true,
            no_ckpt_on_close: false,
            legacy_file_format: false,
            open_nofollow: false,
            open_readonly: false,
            open_cache_flags: 0,
            reset_database: false,
            imposter: None,
            vacuum: None,
            c_schema_cache: std::sync::Mutex::new(None),
            c_schema_lent: std::sync::Mutex::new(None),
            #[cfg(feature = "unlock-notify")]
            owner_conn_id: 0,
            expr_depth_limit: SQLITE_MAX_EXPR_DEPTH,
            max_column_ceiling: SQLITE_MAX_COLUMN,
            column_limit: SQLITE_MAX_COLUMN,
            function_arg_limit: SQLITE_MAX_FUNCTION_ARG,
            trigger_steps_limit: SQLITE_MAX_TRIGGER_STEPS,
            corrupt_rdonly: false,
            cache_spill: true,
            trigger_depth_limit: SQLITE_MAX_TRIGGER_DEPTH,
            next_schema_instance_id: 3,
            temp_store,
            temp_schema_cache_size: 0,
            disk_vfs,
            default_page_size,
            attach_page_size: default_page_size,
            auto_vacuum_pages: None,
            lock_geometry,
            interrupt_flag,
            temp_trigger_bindings: Vec::new(),
            analysis_limit: 0,
            worker_threads_limit: 0,
            sorter_spill: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            c_limits: SQLITE_LIMIT_DEFAULTS,
            recursion: Arc::new(RecursionState::new()),
            cell_size_check: cfg!(feature = "oversize-cell-check"),
            c_flags_toggled: {
                let mut f = 0u64;
                if cfg!(feature = "qpsg") {
                    // main.c:3584: SQLITE_ENABLE_QPSG enables SQLITE_EnableQPSG on new connections
                    f |= sqliters_codegen::consts::SQLITE_EnableQPSG;
                }
                if cfg!(feature = "stmt-scanstatus") {
                    // main.c:3593: SQLITE_ENABLE_STMT_SCANSTATUS enables SQLITE_StmtScanStatus
                    f |= sqliters_codegen::consts::SQLITE_StmtScanStatus;
                }
                f
            },
            n_no_vtab_exec: 0,
            c_case_sensitive_like: false,
            c_prepare_unloaded: false,
            c_cookie_ahead: None,
            c_alter_reparsed: false,
            c_alter_db: None,
            c_schema_load_failed: false,
            c_extended_result_codes: false,
            c_analyzed: Vec::new(),
            c_encoding_fixed: false,
            c_parse_depth: 0,
            c_expire_seq: 0,
            c_writer_expire_seq: 0,
            vtab_in_sync_depth: 0,
            index_searches: Vec::new(),
            c_expire_using: [0; 32],
            c_reset_wanted: 0,
            c_ddl_rollback_expire_seq: None,
            next_page_size: 0,
            next_auto_vacuum: None,
            mmap_limit: 0,
            sorter_mmap_limit: None,
            #[cfg(feature = "test-diagnostics")]
            fail_next_window_sort_reserve: false,
            xferopt_delta: std::sync::atomic::AtomicU64::new(0),
            open_blobs: std::collections::HashMap::new(),
            vtab_registry: crate::vtab::VTabRegistry::new(),
            ddl_cookie_depth: 0,
        };
        set.apply_subj_in_memory();
        set
    }

    /// `sqlite3PagerWalCallback(pPager)` of every database (vdbeapi.c:824): the frames the
    /// last commit wrote, with the database name; reading resets the count.
    pub(crate) fn take_wal_callback_counts(&mut self) -> Vec<(String, u32)> {
        let mut out = Vec::new();
        for slot in &mut self.slots {
            let Some(bt) = &mut slot.btree else { continue };
            if !bt.holds_mutex() {
                continue;
            }
            let frames = bt.pager_mut().take_wal_callback_frame_count();
            if frames > 0 {
                out.push((slot.name.clone(), frames));
            }
        }
        out
    }

    /// `sqlite3WalDefaultHook(pClientData=threshold, db, zDb, nFrame)` (main.c:2509): a
    /// passive checkpoint of `db_name` when the commit left `frames` >= the threshold.
    pub(crate) fn default_wal_hook(
        &mut self,
        db_name: &str,
        frames: u32,
        threshold: i32,
        is_busy: impl Fn(usize, SchemaInstanceId) -> bool,
    ) {
        let Some((idx, slot)) = self.slots.iter_mut().enumerate().find(|(_, slot)| slot.name == db_name) else {
            return;
        };
        let Some(bt) = &mut slot.btree else { return };
        if threshold > 0
            && frames >= threshold as u32
            && bt.transaction_state() == TransactionState::Open
            && !is_busy(idx, slot.schema_instance_id)
        {
            let _ = bt.wal_checkpoint(WalCheckpointMode::Passive, None);
        }
    }

    pub(crate) fn set_wal_autocheckpoint(&mut self, threshold: &mut i32, frames: i32) {
        *threshold = frames.max(0);
    }

    pub(crate) fn set_auto_vacuum_pages(&mut self, callback: Option<AutoVacuumPagesCallback>) {
        for slot in &mut self.slots {
            if let Some(btree) = &mut slot.btree {
                btree.set_auto_vacuum_pages(&slot.name, callback.as_ref());
            }
        }
        self.auto_vacuum_pages = callback;
    }

    /// Propagates the owning connection ID (`db`) to all b-trees for `SQLITE_ENABLE_UNLOCK_NOTIFY`.
    #[cfg(feature = "unlock-notify")]
    pub(crate) fn set_owner_conn_id(&mut self, conn_id: u64) {
        self.owner_conn_id = conn_id;
        for slot in &mut self.slots {
            if let Some(btree) = &mut slot.btree {
                btree.set_owner_conn_id(conn_id);
            }
        }
    }

    pub(crate) fn pragma_file_control(
        &self, db: DatabaseId, name: &str, value: Option<&str>,
    ) -> Result<Option<String>> {
        let Some(bt) = self.slot(db).and_then(|slot| slot.btree.as_ref()) else {
            return Ok(None);
        };
        match bt.pager().pragma_file_control(name, value) {
            Err(error) if error.code == ErrorCode::NotFound => Ok(None),
            result => result,
        }
    }

    /// Returns immutable reference to the connection's virtual table registry.
    #[inline]
    pub fn vtab_registry(&self) -> &crate::vtab::VTabRegistry {
        &self.vtab_registry
    }

    /// Returns mutable reference to the connection's virtual table registry.
    #[inline]
    pub fn vtab_registry_mut(&mut self) -> &mut crate::vtab::VTabRegistry {
        &mut self.vtab_registry
    }

    /// Returns immutable map of active [`OpenBlobState`] entries keyed by handle ID.
    #[inline]
    pub fn open_blobs(&self) -> &std::collections::HashMap<u64, OpenBlobState> {
        &self.open_blobs
    }

    /// Returns mutable map of active [`OpenBlobState`] entries keyed by handle ID.
    #[inline]
    pub fn open_blobs_mut(&mut self) -> &mut std::collections::HashMap<u64, OpenBlobState> {
        &mut self.open_blobs
    }

    /// Marks open BLOB handles pointing at `(schema_instance_id, table_name, rowid)` as expired
    /// (`SQLITE_ABORT` on read/write, though `reopen` to another rowid remains allowed).
    pub fn expire_blobs_for_row(
        &mut self,
        schema_instance_id: SchemaInstanceId,
        table_name: &str,
        rowid: i64,
    ) {
        for state in self.open_blobs.values_mut() {
            if state.schema_instance_id == schema_instance_id
                && state.rowid == rowid
                && state.table_name.eq_ignore_ascii_case(table_name)
            {
                state.expired = true;
            }
        }
    }

    /// Marks all open BLOB handles pointing at `(schema_instance_id, table_name)` as row-expired
    /// (e.g. `DELETE FROM tbl` fast-path table clear), while still allowing `reopen` if a new row is inserted.
    pub fn expire_blobs_for_table_clear(
        &mut self,
        schema_instance_id: SchemaInstanceId,
        table_name: &str,
    ) {
        for state in self.open_blobs.values_mut() {
            if state.schema_instance_id == schema_instance_id
                && state.table_name.eq_ignore_ascii_case(table_name)
            {
                state.expired = true;
            }
        }
    }

    /// Invalidates all open BLOB handles pointing at `(schema_instance_id, table_name)` due to
    /// `DROP TABLE` or `ALTER TABLE` (both read/write and `reopen` return `SQLITE_ABORT`).
    pub fn invalidate_blobs_for_table(
        &mut self,
        schema_instance_id: SchemaInstanceId,
        table_name: &str,
    ) {
        for state in self.open_blobs.values_mut() {
            if state.schema_instance_id == schema_instance_id
                && state.table_name.eq_ignore_ascii_case(table_name)
            {
                state.expired = true;
                state.table_invalidated = true;
            }
        }
    }

    /// Invalidates all open BLOB handles pointing at `schema_instance_id` (e.g. `DETACH`, `VACUUM`).
    pub fn invalidate_blobs_for_instance(&mut self, schema_instance_id: SchemaInstanceId) {
        for state in self.open_blobs.values_mut() {
            if state.schema_instance_id == schema_instance_id {
                state.expired = true;
                state.table_invalidated = true;
            }
        }
    }

    /// `sqlite3BtreeTripAllCursors(pBtree, SQLITE_ABORT_ROLLBACK, writeOnly=1)` for the blob
    /// handles after a ROLLBACK that did not change the schema: a cursor that can write is
    /// tripped (its handle expires), the cursor of a read-only handle keeps its row, saved
    /// until it is next used.
    pub fn save_readonly_blobs_after_rollback(&mut self) {
        for state in self.open_blobs.values_mut() {
            if state.read_write {
                state.expired = true;
                state.table_invalidated = true;
            } else if !state.expired {
                state.moved = true;
            }
        }
    }

    /// Invalidates all open BLOB handles on the connection (e.g. `ROLLBACK` or schema-changing `ROLLBACK TO`).
    pub fn invalidate_all_blobs(&mut self) {
        for state in self.open_blobs.values_mut() {
            state.expired = true;
            state.table_invalidated = true;
        }
    }

    /// Marks all open writable BLOB handles as row-expired (e.g. non-schema-changing `ROLLBACK TO`).
    pub fn expire_writable_blobs(&mut self) {
        for state in self.open_blobs.values_mut() {
            if state.read_write {
                state.expired = true;
            }
        }
    }

    /// Updates `root_pgno` on open BLOB handles when auto-vacuum moves a table's root page.
    pub fn update_blob_root_page(
        &mut self,
        schema_instance_id: SchemaInstanceId,
        old_root: sqliters_types::Pgno,
        new_root: sqliters_types::Pgno,
    ) {
        for state in self.open_blobs.values_mut() {
            if state.schema_instance_id == schema_instance_id && state.root_pgno == old_root {
                state.root_pgno = new_root;
                // the cursor was opened on the old root page: the row is looked up again
                state.moved = true;
            }
        }
    }

    /// Total number of slots (`db->nDb`, always `>= 2`).
    #[inline]
    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    /// Number of currently attached databases (`slots[2..]`).
    #[inline]
    pub fn attached_count(&self) -> usize {
        self.slots.len().saturating_sub(2)
    }

    /// Maximum allowed attached databases on this connection (`SQLITE_LIMIT_ATTACHED`).
    #[inline]
    pub const fn max_attached(&self) -> usize {
        self.max_attached
    }

    /// Sets `SQLITE_LIMIT_ATTACHED` (clamped to `0..=SQLITE_MAX_ATTACHED`), returning the new limit.
    #[inline]
    pub fn set_max_attached(&mut self, limit: usize) -> usize {
        self.max_attached = limit.min(SQLITE_MAX_ATTACHED);
        self.max_attached
    }

    /// Whether permanent view expansion is enabled (`SQLITE_DBCONFIG_ENABLE_VIEW`).
    #[inline]
    pub const fn enable_view(&self) -> bool {
        self.enable_view
    }

    /// Updates `SQLITE_DBCONFIG_ENABLE_VIEW`, returning the new setting.
    #[inline]
    pub fn set_enable_view(&mut self, enabled: bool) -> bool {
        self.enable_view = enabled;
        self.enable_view
    }

    /// Whether permanent trigger firing is enabled (`SQLITE_DBCONFIG_ENABLE_TRIGGER`).
    #[inline]
    pub const fn enable_trigger(&self) -> bool {
        self.enable_trigger
    }

    /// Updates `SQLITE_DBCONFIG_ENABLE_TRIGGER`, returning the new setting.
    #[inline]
    pub fn set_enable_trigger(&mut self, enabled: bool) -> bool {
        self.enable_trigger = enabled;
        self.enable_trigger
    }

    /// Whether double-quoted string literals in DML are enabled (`SQLITE_DBCONFIG_DQS_DML`).
    #[inline]
    pub const fn dqs_dml(&self) -> bool {
        self.dqs_dml
    }

    /// Whether double-quoted string literals in DDL are enabled (`SQLITE_DBCONFIG_DQS_DDL`).
    #[inline]
    pub const fn dqs_ddl(&self) -> bool {
        self.dqs_ddl
    }

    /// Updates `SQLITE_DBCONFIG_DQS_DDL`, returning the new setting.
    #[inline]
    pub fn set_dqs_ddl(&mut self, enabled: bool) -> bool {
        self.dqs_ddl = enabled;
        self.dqs_ddl
    }

    /// Updates `SQLITE_DBCONFIG_DQS_DML`, returning the new setting.
    #[inline]
    pub fn set_dqs_dml(&mut self, enabled: bool) -> bool {
        self.dqs_dml = enabled;
        self.dqs_dml
    }

    /// `SQLITE_CorruptRdOnly` (vdbe.c `abort_due_to_error`, `OP_Transaction`).
    #[inline]
    pub(crate) const fn corrupt_rdonly(&self) -> bool {
        self.corrupt_rdonly
    }

    #[inline]
    pub(crate) fn set_corrupt_rdonly(&mut self, on: bool) {
        self.corrupt_rdonly = on;
    }

    /// Current `SQLITE_LIMIT_TRIGGER_STEPS` limit on this connection.
    #[inline]
    pub const fn trigger_steps_limit(&self) -> usize {
        self.trigger_steps_limit
    }

    /// Sets `SQLITE_LIMIT_TRIGGER_STEPS` (clamped to `0..=SQLITE_MAX_TRIGGER_STEPS`), returning the new limit.
    #[inline]
    pub fn set_trigger_steps_limit(&mut self, limit: usize) -> usize {
        self.trigger_steps_limit = limit.min(SQLITE_MAX_TRIGGER_STEPS);
        self.trigger_steps_limit
    }

    /// Current `SQLITE_LIMIT_TRIGGER_DEPTH` limit on this connection.
    #[inline]
    pub const fn trigger_depth_limit(&self) -> usize {
        self.trigger_depth_limit
    }

    /// Sets `SQLITE_LIMIT_TRIGGER_DEPTH` (clamped to `0..=SQLITE_MAX_TRIGGER_DEPTH`), returning the new limit.
    #[inline]
    pub fn set_trigger_depth_limit(&mut self, limit: usize) -> usize {
        self.trigger_depth_limit = limit.min(SQLITE_MAX_TRIGGER_DEPTH);
        self.trigger_depth_limit
    }

    /// Records one `INSERT` transfer-optimization activation (`sqlite3_xferopt_count`).
    #[inline]
    pub fn record_xferopt(&self) {
        self.xferopt_delta
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Drains accumulated transfer-optimization activations since the last read.
    #[inline]
    pub fn take_xferopt_delta(&self) -> u64 {
        self.xferopt_delta
            .swap(0, std::sync::atomic::Ordering::Relaxed)
    }

    /// Current `SQLITE_LIMIT_EXPR_DEPTH` limit on this connection.
    #[inline]
    pub const fn expr_depth_limit(&self) -> usize {
        self.expr_depth_limit
    }

    /// Sets `SQLITE_LIMIT_EXPR_DEPTH` (clamped to `0..=SQLITE_MAX_EXPR_DEPTH`), returning the new limit.
    #[inline]
    pub fn set_expr_depth_limit(&mut self, limit: usize) -> usize {
        self.expr_depth_limit = limit.min(SQLITE_MAX_EXPR_DEPTH);
        self.expr_depth_limit
    }

    /// Current `SQLITE_LIMIT_COLUMN` limit on this connection.
    #[inline]
    pub const fn column_limit(&self) -> usize {
        self.column_limit
    }

    pub const fn function_arg_limit(&self) -> usize {
        self.function_arg_limit
    }

    pub fn set_function_arg_limit(&mut self, limit: isize) -> usize {
        let previous = self.function_arg_limit;
        if limit >= 0 {
            self.function_arg_limit = (limit as usize).min(SQLITE_MAX_FUNCTION_ARG);
        }
        previous
    }

    /// Current hard `SQLITE_MAX_COLUMN` ceiling on this connection.
    #[inline]
    pub const fn max_column_ceiling(&self) -> usize {
        self.max_column_ceiling
    }

    /// Sets `SQLITE_LIMIT_COLUMN` (clamped to `0..=self.max_column_ceiling`), returning the new limit.
    #[inline]
    pub fn set_column_limit(&mut self, limit: usize) -> usize {
        self.column_limit = limit.min(self.max_column_ceiling);
        self.column_limit
    }

    /// Updates both the connection's `SQLITE_MAX_COLUMN` ceiling (clamped to `1..=32767`)
    /// and its active `SQLITE_LIMIT_COLUMN` to that ceiling, returning the effective ceiling.
    #[inline]
    pub fn set_max_column_ceiling(&mut self, ceiling: usize) -> usize {
        let effective = ceiling.clamp(1, SQLITE_HARD_MAX_COLUMN);
        self.max_column_ceiling = effective;
        self.column_limit = effective;
        effective
    }

    /// Current `PRAGMA analysis_limit` (`0` = unlimited).
    #[inline]
    pub const fn analysis_limit(&self) -> i32 {
        self.analysis_limit
    }

    /// Sets `PRAGMA analysis_limit` (callers pass a non-negative value).
    #[inline]
    pub fn set_analysis_limit(&mut self, limit: i32) {
        self.analysis_limit = limit.max(0);
    }

    /// `DBFLAG_EncodingFixed` (`sqliteInt.h`): `true` once any open database of the connection
    /// has, or ever had, a schema object — C sets the flag for every schema row
    /// `sqlite3InitCallback` parses — after which `PRAGMA encoding = X` is ignored. A database
    /// that ever held a table records that in its header (schema format, offset 44), which
    /// also covers objects created and dropped again.
    pub fn encoding_fixed(&mut self) -> Result<bool> {
        for slot in &mut self.slots {
            let Some(ref mut bt) = slot.btree else {
                continue;
            };
            if !slot.schema.tables.is_empty()
                || !slot.schema.views.is_empty()
                || !slot.schema.virtual_tables.is_empty()
                || bt.pager_mut().ensure_header_loaded()?.file_format_is_set()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The bits of C's `db->flags` (given as C's flag value) that were switched away from
    /// their default by a flag pragma (`automatic_index`, `reverse_unordered_selects`,
    /// `short_column_names`, `full_column_names`). Only C's code generator (the port) reads
    /// them.
    #[inline]
    pub const fn c_flags_toggled(&self) -> u64 {
        self.c_flags_toggled
    }

    /// `db->flags & SQLITE_DeferFKs` (the reference default is off).
    pub const fn c_defer_foreign_keys(&self) -> bool {
        self.c_flags_toggled & sqliters_codegen::consts::SQLITE_DeferFKs != 0
    }

    /// `db->flags & SQLITE_QueryOnly` (PRAGMA query_only; the default is off).
    pub(crate) const fn c_query_only(&self) -> bool {
        self.c_flags_toggled & sqliters_codegen::consts::SQLITE_QueryOnly != 0
    }

    /// `sqlite3ExpirePreparedStatements(db, 0)`.
    pub fn c_expire_all(&mut self) {
        self.c_expire_seq += 1;
    }

    /// `sqlite3ExpireStmtsUsingSchema(db, iDb, pExcept)` (vdbeaux.c:5407): the statements whose
    /// `btreeMask` has `iDb` are expired; the caller keeps the statement `pExcept` unexpired.
    pub fn c_expire_stmts_using_schema(&mut self, i_db: usize) {
        if let Some(n) = self.c_expire_using.get_mut(i_db) {
            *n += 1;
        }
    }

    /// `DbSetProperty(db, iDb, DB_ResetWanted)`.
    pub fn c_note_reset_wanted(&mut self, i_db: usize) {
        self.c_reset_wanted |= 1u32.checked_shl(i_db as u32).unwrap_or(0);
    }

    /// sqlite3ResetOneSchema's loop: every database with `DB_ResetWanted` that no running
    /// statement uses (`in_use`, sqlite3VdbeSchemaInUse) expires the statements using it; the
    /// others stay wanted (bPendingSchemaReset).
    pub fn c_expire_reset_wanted(&mut self, in_use: u32) {
        let now = self.c_reset_wanted & !in_use;
        self.c_reset_wanted &= in_use;
        for i in 0..32 {
            if now & (1u32 << i) != 0 {
                self.c_expire_stmts_using_schema(i);
            }
        }
    }

    /// The part of [`Self::c_expire_stamp`] that only `sqlite3ExpireStmtsUsingSchema` moves: the
    /// number of times a database in `btree_mask` was expired.
    pub fn c_expire_using_stamp(&self, btree_mask: u32) -> u64 {
        self.c_expire_using.iter().enumerate()
            .filter(|(i, _)| btree_mask & (1u32 << i) != 0)
            .map(|(_, n)| *n)
            .sum()
    }

    /// What changes for a statement with `btreeMask` when it is expired: `c_expire_seq` and the
    /// `c_expire_stmts_using_schema` counts of its databases.
    pub fn c_expire_stamp(&self, btree_mask: u32) -> u64 {
        let mut stamp = self.c_expire_seq;
        for (i, n) in self.c_expire_using.iter().enumerate() {
            if btree_mask & (1u32 << i) != 0 {
                stamp += n;
            }
        }
        stamp
    }

    /// See [`Self::c_expire_all`].
    pub const fn c_expire_seq(&self) -> u64 {
        self.c_expire_seq
    }

    /// `sqlite3ExpireRunningStatements(db)` (main.c:1555, vdbeaux.c:5441; trunk ddce6cc).
    pub fn c_expire_running_writers(&mut self) {
        self.c_writer_expire_seq += 1;
    }

    pub const fn c_writer_expire_seq(&self) -> u64 {
        self.c_writer_expire_seq
    }

    /// `sqlite3VtabInSync(db)` (vdbe.c:4041, vdbeaux.c:3542; trunk ddce6cc).
    #[inline]
    pub const fn vtab_in_sync(&self) -> bool {
        self.vtab_in_sync_depth > 0
    }

    #[inline]
    pub fn vtab_in_sync_enter(&mut self) {
        self.vtab_in_sync_depth += 1;
    }

    #[inline]
    pub fn vtab_in_sync_leave(&mut self) {
        self.vtab_in_sync_depth = self.vtab_in_sync_depth.saturating_sub(1);
    }

    pub(crate) fn c_note_explicit_ddl_rollback(&mut self) {
        self.c_ddl_rollback_expire_seq = Some(self.c_expire_seq);
    }

    /// The current C statement expiration was caused by a normal explicit DDL rollback.
    pub(crate) fn c_ddl_rollback_expiry(&self) -> Option<u64> {
        self.c_ddl_rollback_expire_seq.filter(|seq| *seq == self.c_expire_seq)
    }

    /// pragma.c mutates db->flags while preparing; OP_Expire runs on step.
    pub(crate) fn set_c_pragma_flags_at_prepare(&mut self, flags: u64, mask: u64) {
        self.c_flags_toggled = (self.c_flags_toggled & !mask) | (flags & mask);
    }

    /// Records that flag `bit` of C's `db->flags` now differs (`true`) or not from its default.
    pub fn set_c_flag_toggled(&mut self, bit: u64, toggled: bool) {
        // (C's flag pragmas end with OP_Expire)
        self.c_expire_seq += 1;
        if toggled {
            self.c_flags_toggled |= bit;
        } else {
            self.c_flags_toggled &= !bit;
        }
    }

    /// `sqlite3AnalysisLoad()` ran for every database (ANALYZE, or the first read of the
    /// schema): record which tables and indexes have statistics now; the ones that had some
    /// before and have none now keep stale values in C.
    pub fn c_note_stats(&mut self, after_analyze: bool) {
        let analyzed = std::mem::take(&mut self.c_analyzed);
        let rev = self.c_flags_toggled & 0x1000 != 0;
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if after_analyze && !analyzed.contains(&i) {
                // OP_LoadAnalysis ran on the analyzed databases only
                continue;
            }
            if after_analyze {
                slot.c_incremental.clear();
                slot.c_rowest_clamped = false;
                slot.c_rowest_tables.clear();
                // OP_LoadAnalysis -> sqlite3AnalysisLoad()
                slot.c_stat_reverse = rev;
            }
            let cur = c_stat_names(slot);
            for gone in slot.c_stat_seen.difference(&cur) {
                slot.c_stat_stale.insert(c_stat_owner(gone).to_owned());
            }
            slot.c_stat_seen = cur;
            if after_analyze {
                slot.c_stat_dirty = false;
            }
        }
    }

    /// C's `DBFLAG_EncodingFixed`: set by the first `sqlite3InitCallback()` call of the
    /// connection (the first `sqlite_schema` row it reads, at a schema load or after a CREATE
    /// statement) and never cleared. While it is clear, `cmd ::= select` calls
    /// `sqlite3ReadSchema()` before `sqlite3Select()`. Called when a prepare starts: a loaded
    /// schema with at least one object means a row was read.
    pub fn c_note_encoding_fixed(&mut self) {
        if !self.c_encoding_fixed
            && self.slots.iter().any(|s| {
                // (C read this schema: c_loaded; the core's copy tells whether it has rows)
                s.c_loaded
                    && s.schema.loaded
                    && (!s.schema.tables.is_empty()
                        || !s.schema.indexes.is_empty()
                        || !s.schema.views.is_empty()
                        || !s.schema.virtual_tables.is_empty()
                        || !s.schema.triggers.is_empty())
            })
        {
            self.c_encoding_fixed = true;
        }
    }

    /// Sets C's `DBFLAG_EncodingFixed` (a schema load read rows, then failed).
    pub fn c_set_encoding_fixed(&mut self) {
        self.c_encoding_fixed = true;
    }

    /// C's `DBFLAG_EncodingFixed` (see [`Self::c_note_encoding_fixed`]).
    pub const fn c_encoding_fixed(&self) -> bool {
        self.c_encoding_fixed
    }

    /// ANALYZE codes `OP_LoadAnalysis` for database `i_db` (`loadAnalysis()`).
    pub fn c_note_analyzed(&mut self, i_db: usize) {
        if !self.c_analyzed.contains(&i_db) {
            self.c_analyzed.push(i_db);
        }
    }

    /// The names of the tables, views and virtual tables of every database in `sqlite_schema`
    /// rowid order (see [`Self::c_note_tbl_hash_change`]).
    pub fn c_tbl_names(&self) -> Vec<Vec<String>> {
        self.slots
            .iter()
            .map(|slot| {
                let sc = &slot.schema;
                let mut v: Vec<(i64, String)> = Vec::new();
                v.extend(sc.tables.iter().map(|t| (t.schema_rowid, t.name.clone())));
                v.extend(sc.views.iter().map(|t| (t.schema_rowid, t.name.clone())));
                v.extend(
                    sc.virtual_tables
                        .iter()
                        .map(|t| (t.schema_rowid, t.name.clone())),
                );
                v.sort_unstable_by_key(|x| x.0);
                v.into_iter().map(|x| x.1).collect()
            })
            .collect()
    }

    /// A schema statement of this connection ran: the tables, views and virtual tables it
    /// created (OP_ParseSchema inserts them into C's `tblHash`) and dropped (OP_DropTable
    /// removes them) are recorded in [`DbSlot::c_tbl_hash`]. `before` is
    /// [`Self::c_tbl_names`] before the statement.
    pub fn c_note_tbl_hash_change(&mut self, before: &[Vec<String>]) {
        let after = self.c_tbl_names();
        for (i, slot) in self.slots.iter_mut().enumerate() {
            let (Some(b), Some(a)) = (before.get(i), after.get(i)) else {
                continue;
            };
            let fold = |v: &[String]| v.iter().map(|n| n.to_ascii_lowercase()).collect::<std::collections::HashSet<_>>();
            let (b_set, a_set) = (fold(b), fold(a));
            let gone: Vec<&String> = b.iter().filter(|n| !a_set.contains(&n.to_ascii_lowercase())).collect();
            let mut new: Vec<&String> = a.iter().filter(|n| !b_set.contains(&n.to_ascii_lowercase())).collect();
            if gone.is_empty() && new.is_empty() {
                continue;
            }
            // (C codes OP_ParseSchema of a nested CREATE TABLE - sqlite_sequence of an
            // AUTOINCREMENT table - before the one of the table itself)
            let mut seq_pos = 0usize;
            for idx in 0..new.len() {
                if new[idx].eq_ignore_ascii_case("sqlite_sequence") {
                    if idx != seq_pos {
                        let item = new.remove(idx);
                        new.insert(seq_pos, item);
                    }
                    seq_pos += 1;
                }
            }
            let log = slot
                .c_tbl_hash
                .get_or_insert_with(|| (b.clone(), Vec::new()));
            // (a statement nested in this one - a virtual table constructor creating its
            // shadow tables - recorded its own changes already)
            let last = |log: &(Vec<String>, Vec<(bool, String)>), n: &str| {
                log.1
                    .iter()
                    .rev()
                    .find(|e| e.1.eq_ignore_ascii_case(n))
                    .map(|e| e.0)
            };
            for n in gone {
                if last(log, n) != Some(false) {
                    log.1.push((false, n.clone()));
                }
                // OP_DropTable releases the statistics with the table object.
                let table = n.to_ascii_lowercase();
                slot.c_stat_stale.remove(&table);
                slot.c_stat_seen.retain(|entry| c_stat_owner(entry) != table);
            }
            for n in new {
                if last(log, n) != Some(true) {
                    log.1.push((true, n.clone()));
                }
            }
        }
    }

    /// A CREATE TABLE statement of this connection created `table` in database `i_db`.
    pub fn c_note_created(&mut self, i_db: usize, table: &str) {
        if let Some(slot) = self.slots.get_mut(i_db) {
            slot.c_incremental.insert(table.to_ascii_lowercase());
        }
    }

    /// A statement writes `sqlite_stat1`.
    pub fn c_mark_stat_dirty(&mut self, i_db: Option<usize>) {
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if i_db.is_none_or(|d| d == i) {
                slot.c_stat_dirty = true;
            }
        }
    }

    /// A statement that changed the schema cookie of database `i_db` was rolled back alone
    /// inside a transaction (C: CREATE VIRTUAL TABLE failing in OP_VCreate): C's in-memory
    /// cookie is then ahead of the file, and the next statement that checks the cookie gets
    /// SQLITE_SCHEMA, which resets that schema and the temp schema (`sqlite3ResetOneSchema`)
    /// before the statement is prepared again.
    pub fn c_note_cookie_ahead(&mut self, i_db: usize) {
        // (the statement's OP_ParseSchema cleared the database's schema, `iGeneration++`: a
        // program prepared before it fails OP_Transaction's generation check)
        if let Some(slot) = self.slots.get_mut(i_db) {
            slot.c_generation += 1;
        }
        self.c_cookie_ahead = Some(i_db);
    }

    /// vdbe.c OP_Transaction, a failed cookie check: "if( db->aDb[pOp->p1].pSchema->schema_cookie
    /// !=iMeta ){ sqlite3ResetOneSchema(db, pOp->p1); }". The in-memory cookie of the database
    /// C has ahead of the file is one more than the file's.
    pub fn c_op_transaction_schema_mismatch(&mut self, i_db: usize, i_meta: u32) {
        if self.c_cookie_ahead == Some(i_db)
            && self.slots.get(i_db).is_some_and(|s| s.schema.schema_cookie.wrapping_add(1) != i_meta)
        {
            self.c_apply_cookie_ahead();
        }
    }

    /// The schema of `i_db` was read again (sqlite3Init): its in-memory cookie is the file's.
    pub fn c_drop_cookie_ahead(&mut self, i_db: usize) {
        if self.c_cookie_ahead == Some(i_db) {
            self.c_cookie_ahead = None;
        }
    }

    /// The database whose in-memory schema cookie C has one ahead of the file, if any.
    pub const fn c_cookie_ahead(&self) -> Option<usize> {
        self.c_cookie_ahead
    }

    /// The next statement that reads the schema is being prepared: apply a pending
    /// [`Self::c_note_cookie_ahead`].
    pub fn c_apply_cookie_ahead(&mut self) {
        if let Some(i_db) = self.c_cookie_ahead.take() {
            self.c_vtab_schema_clear(i_db);
            for i in [i_db, 1] {
                if let Some(slot) = self.slots.get_mut(i)
                    && slot.c_loaded
                {
                    slot.c_generation += 1;
                    slot.c_stat_dirty = false;
                    slot.c_stat_seen.clear();
                    slot.c_stat_stale.clear();
                    slot.c_incremental.clear();
                    slot.c_tbl_hash = None;
                    slot.c_rowest_clamped = false;
                    slot.c_rowest_tables.clear();
                }
                if i_db == 1 {
                    break;
                }
            }
        }
    }

    /// `sqlite3ResetAllSchemasOfConnection()`: every loaded schema is cleared
    /// (`sqlite3SchemaClear`: `iGeneration++` if `DB_SchemaLoaded`). C does this when a
    /// transaction that changed the schema is rolled back and at the end of VACUUM.
    /// Whether the next prepare loads C's schema of database `i_db` anew (the kept schema
    /// objects are not those of its loaded schema, or cannot be brought up to date,
    /// `Parse::adopt_schema_cache`).
    pub(crate) fn c_rows_wanted(&self, i_db: usize) -> bool {
        let Some(slot) = self.slots.get(i_db) else { return false };
        if slot.btree.is_none() {
            return false;
        }
        let cache = self.c_schema_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // (a prepare in progress lends its schema objects to the statements its callbacks
        // prepare: they are C's loaded schema, not one to read again - prepare.c:392 runs only
        // for a schema that is not loaded)
        let lent = self.c_schema_lent.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        match cache.as_ref().or(lent.as_ref()).and_then(|c| c.position(i_db)) {
            None => true,
            Some(at) => !slot.c_position_valid(at),
        }
    }

    /// The prepare is over: the rows its loads read are not kept (the next prepare reads the
    /// schema table again where C's load does).
    pub(crate) fn c_drop_all_kept_schema_rows(&self) {
        for slot in &self.slots {
            slot.c_drop_kept_schema_rows();
        }
    }

    pub fn c_reset_all_schemas(&mut self) {
        // sqlite3RollbackAll also calls sqlite3ExpirePreparedStatements(db, 0).
        self.c_expire_all();
        self.c_clear_all_schemas();
    }

    /// build.c:652–696: clearing schemas alone does not expire active VDBEs.
    /// - trunk 75f3783 (build.c:693): if a virtual table constructor holds the schema lock,
    ///   record `DB_ResetWanted` (`bPendingSchemaReset`) so the reset is retried later.
    /// - trunk 416d42e (build.c:696): defer `xDisconnect` (`unlock_pending = true`) while a
    ///   statement may be active; `unlock_and_reap_vtabs` runs it at the next prepare/close.
    pub fn c_clear_all_schemas(&mut self) {
        self.c_cookie_ahead = None;
        if self.vtab_registry.is_constructing() {
            for i in 0..self.slots.len() {
                self.c_note_reset_wanted(i);
            }
        } else {
            for slot in &mut self.slots {
                slot.c_clear_schema();
            }
        }
        self.vtab_registry.retire_schemas_with_defer(None, true);
    }

    /// `sqlite3SchemaClear` of database `i_db` and of temp (`sqlite3ResetOneSchema`, and
    /// `OP_ParseSchema` with P4==0 on both): the virtual tables of those schemas are
    /// connected anew by their next use (see `VTabRegistry::retire_schemas`).
    pub fn c_vtab_schema_clear(&mut self, i_db: usize) {
        let names: Vec<String> = [i_db, 1]
            .iter()
            .filter_map(|&i| self.slots.get(i).map(|slot| slot.name.clone()))
            .collect();
        self.vtab_registry.retire_schemas(Some(&names));
        // "DbSetProperty(db, iDb, DB_ResetWanted); DbSetProperty(db, 1, DB_ResetWanted)": the
        // generator's kept objects of both are loaded again
        for i in [i_db, 1] {
            if let Some(slot) = self.slots.get_mut(i) {
                // (sqlite3ResetOneSchema(): the next sqlite3Init() reads the schema anew, so
                // what C's tblHash and the loaded objects accumulated since is gone)
                slot.c_clear_schema();
            }
        }
    }

    /// [`Self::c_reparse_schema`]; `clear_vtabs` is false when the ALTER TABLE that ends has
    /// cleared the virtual tables at its `OP_ParseSchema` already.
    /// `OP_ParseSchema` with P4 NULL reloaded database `i_db` (ALTER TABLE): C cleared its
    /// schema (`sqlite3SchemaClear()`, which also disconnects its virtual tables) and loaded it
    /// again (`sqlite3InitOne()` -> `sqlite3AnalysisLoad()`).
    pub fn c_reparse_one_schema(&mut self, i_db: usize) {
        if let Some(name) = self.slots.get(i_db).map(|slot| slot.name.clone()) {
            self.vtab_registry.retire_schemas(Some(&[name]));
        }
        let rev = self.c_flags_toggled & 0x1000 != 0;
        if let Some(slot) = self.slots.get_mut(i_db)
            && slot.c_loaded
        {
            slot.c_stat_reverse = rev;
            slot.c_generation += 1;
            slot.c_stat_dirty = false;
            slot.c_stat_seen = c_stat_names(slot);
            slot.c_stat_stale.clear();
            slot.c_incremental.clear();
            slot.c_tbl_hash = None;
            slot.c_rowest_clamped = false;
            slot.c_rowest_tables.clear();
            slot.publish_shared_schema_from_btree();
        }
    }

    pub fn c_reparse_schema_with(&mut self, i_db: usize, clear_vtabs: bool) {
        if clear_vtabs {
            self.c_vtab_schema_clear(i_db);
        }
        let rev = self.c_flags_toggled & 0x1000 != 0;
        for i in [i_db, 1] {
            if let Some(slot) = self.slots.get_mut(i)
                && slot.c_loaded
            {
                // (sqlite3InitOne() -> sqlite3AnalysisLoad())
                slot.c_stat_reverse = rev;
                slot.c_generation += 1;
                slot.c_stat_dirty = false;
                // (the reload read the statistics: C's objects have the ones there are now)
                slot.c_stat_seen = c_stat_names(slot);
                slot.c_stat_stale.clear();
                slot.c_incremental.clear();
                slot.c_tbl_hash = None;
                slot.c_rowest_clamped = false;
                slot.c_rowest_tables.clear();
                slot.publish_shared_schema_from_btree();
            }
            if i_db == 1 {
                break;
            }
        }
    }

    /// `sqlite3Init()` ran: all schemas are loaded.
    pub fn c_mark_schemas_loaded(&mut self) {
        let temp = &mut self.slots[DatabaseId::TEMP.index()];
        if !temp.c_loaded && self.temp_schema_cache_size == 0
            && let Some(btree) = temp.btree.as_mut()
        {
            btree.reset_schema_cache_initialization();
            btree.init_schema_cache_size();
            self.temp_schema_cache_size = btree.schema_cache_size();
        }
        // prepare.c:277-281: sqlite3InitOne(db, 1) marks the empty TEMP schema
        // DB_SchemaLoaded when pBt==0 (or a fresh empty TEMP Btree was just opened
        // before sqlite3ReadSchema, e.g. PRAGMA temp.* or sqlite3OpenTempDatabase).
        if !temp.schema.loaded
            && temp.btree.as_ref().is_none_or(|bt| bt.pager().page_count() == 0)
        {
            temp.schema.loaded = true;
        }
        let rev = self.c_flags_toggled & 0x1000 != 0;
        // sqlite3InitOne(iDb==0): a main database in file format 4 or later clears
        // SQLITE_LegacyFileFmt (ticket #2804)
        if !self.slots[0].c_loaded
            && self.slots[0].btree.as_ref().is_some_and(|bt| bt.pager().header().schema_format >= 4)
        {
            self.set_legacy_file_format(false);
        }
        for slot in &mut self.slots {
            let was_loaded = slot.c_loaded;
            if !was_loaded {
                // sqlite3InitOne() -> sqlite3AnalysisLoad()
                slot.c_stat_reverse = rev;
            }
            slot.c_loaded = true;
            if !was_loaded
                && slot.schema.loaded
                && let Some(shared_slot) = slot.btree.as_ref().and_then(|bt| bt.shared_slot())
            {
                let already_shared_loaded = shared_slot
                    .with_shared_schema(SharedSchemaState::default, |st| st.c_loaded);
                if !already_shared_loaded {
                    let cached = slot.c_peek_schema_rows();
                    if cached.is_some() {
                        slot.publish_to_shared_schema(cached);
                    } else if slot.btree.as_ref().is_some_and(|bt| bt.holds_mutex()) {
                        slot.publish_shared_schema_from_btree();
                    }
                }
            }
        }
    }

    /// Publishes any loaded sharable slot whose `SharedSlot::shared_schema` is not yet marked
    /// loaded (`prepare.c:390-405`: `DB_SchemaLoaded` on `BtShared.pSchema`).
    pub(crate) fn publish_loaded_shared_schemas(&mut self) {
        for slot in &mut self.slots {
            if slot.c_loaded
                && slot.schema.loaded
                && let Some(shared_slot) = slot.btree.as_ref().and_then(|bt| bt.shared_slot())
            {
                let already_shared_loaded = shared_slot
                    .with_shared_schema(SharedSchemaState::default, |st| st.c_loaded);
                if !already_shared_loaded {
                    let cached = slot.c_peek_schema_rows();
                    if cached.is_some() {
                        slot.publish_to_shared_schema(cached);
                    } else if slot.btree.as_ref().is_some_and(|bt| bt.holds_mutex()) {
                        slot.publish_shared_schema_from_btree();
                    }
                }
            }
        }
    }

    /// True if `sqlite3Init()` has work to do (some schema is not loaded).
    pub fn c_any_schema_unloaded(&self) -> bool {
        self.slots.iter().any(|s| !s.c_loaded)
    }

    /// Whether some schema was not loaded when the statement being prepared started
    /// (`sqlite3ReadSchema()` then runs `sqlite3Init()`, which resets the error offset).
    pub const fn c_prepare_unloaded(&self) -> bool {
        self.c_prepare_unloaded
    }

    pub fn set_c_prepare_unloaded(&mut self, v: bool) {
        self.c_prepare_unloaded = v;
    }

    /// `PRAGMA case_sensitive_like` as last set.
    #[inline]
    pub const fn c_case_sensitive_like(&self) -> bool {
        self.c_case_sensitive_like
    }

    pub fn set_c_case_sensitive_like(&mut self, on: bool) {
        self.c_case_sensitive_like = on;
    }

    /// Current `PRAGMA cell_size_check` flag.
    #[inline]
    pub const fn cell_size_check(&self) -> bool {
        self.cell_size_check
    }

    /// Sets `PRAGMA cell_size_check` for every open database of the connection; databases
    /// opened afterwards (`ATTACH`, lazy `temp`) pick the flag up when they are opened.
    pub fn set_cell_size_check(&mut self, enabled: bool) {
        self.cell_size_check = enabled;
        for slot in &mut self.slots {
            if let Some(ref mut bt) = slot.btree {
                bt.set_cell_size_check(enabled);
            }
        }
    }

    /// `db->nMaxSorterMmap` default (`main.c:3514`, `SQLITE_ENABLE_SORTER_MMAP`).
    const DEFAULT_SORTER_MMAP_LIMIT: i32 = if cfg!(feature = "sorter-mmap") {
        0x7fff_ffff
    } else {
        0
    };

    pub(crate) fn sorter_mmap_limit(&self) -> i32 {
        self.sorter_mmap_limit
            .as_ref()
            .map_or(Self::DEFAULT_SORTER_MMAP_LIMIT, |limit| {
                limit.load(Ordering::Relaxed)
            })
    }

    pub(crate) fn share_sorter_mmap_limit(&mut self) -> Arc<AtomicI32> {
        Arc::clone(
            self.sorter_mmap_limit
                .get_or_insert_with(|| Arc::new(AtomicI32::new(Self::DEFAULT_SORTER_MMAP_LIMIT))),
        )
    }

    pub(crate) fn set_sorter_mmap_limit(&mut self, limit: i32) {
        self.share_sorter_mmap_limit().store(limit, Ordering::Relaxed);
    }

    #[cfg_attr(not(feature = "test-diagnostics"), allow(dead_code))]
    pub(crate) fn take_window_sort_reserve_fault(&mut self) -> bool {
        #[cfg(feature = "test-diagnostics")]
        { std::mem::take(&mut self.fail_next_window_sort_reserve) }
        #[cfg(not(feature = "test-diagnostics"))]
        { false }
    }

    /// Current `PRAGMA temp_store` mode.
    #[inline]
    pub const fn temp_store(&self) -> TempStoreMode {
        self.temp_store
    }

    /// Disk [`Vfs`] used for temporary and attached disk databases on this connection.
    #[inline]
    pub fn disk_vfs(&self) -> &Arc<dyn Vfs> {
        &self.disk_vfs
    }

    /// Connection default page size candidate for newly opened temporary/attached databases.
    #[inline]
    pub const fn default_page_size(&self) -> u32 {
        self.default_page_size
    }

    /// Page size of a database file that ATTACH creates.
    #[inline]
    pub const fn attach_page_size(&self) -> u32 {
        self.attach_page_size
    }

    /// Whether defensive mode (`SQLITE_DBCONFIG_DEFENSIVE`) is enabled on this connection.
    #[inline]
    pub const fn defensive(&self) -> bool {
        self.vtab_registry.defensive_mode
    }

    /// Updates `SQLITE_DBCONFIG_DEFENSIVE`, returning the new setting.
    #[inline]
    pub fn set_defensive(&mut self, enabled: bool) -> bool {
        self.vtab_registry.defensive_mode = enabled;
        self.vtab_registry.defensive_mode
    }

    /// The `SQLITE_WriteSchema` bit as set by `PRAGMA writable_schema` /
    /// `SQLITE_DBCONFIG_WRITABLE_SCHEMA`. It is the *requested* state: the schema is writable
    /// only while defensive mode is off (`sqlite3WritableSchema()` in build.c).
    #[inline]
    pub const fn writable_schema_flag(&self) -> bool {
        self.vtab_registry.writable_schema_flag
    }

    /// Sets the `SQLITE_WriteSchema` bit.
    #[inline]
    pub fn set_writable_schema_flag(&mut self, on: bool) {
        self.vtab_registry.writable_schema_flag = on;
    }

    /// `sqlite3WritableSchema()`: the schema may be written directly when the
    /// `writable_schema` bit is set and defensive mode is off.
    #[inline]
    pub const fn writable_schema_effective(&self) -> bool {
        self.vtab_registry.writable_schema_flag && !self.vtab_registry.defensive_mode
    }

    /// Whether `PRAGMA trusted_schema` (`SQLITE_DBCONFIG_TRUSTED_SCHEMA`) is enabled on this connection.
    #[inline]
    pub const fn trusted_schema(&self) -> bool {
        self.vtab_registry.trusted_schema
    }

    /// Updates `PRAGMA trusted_schema` (`SQLITE_DBCONFIG_TRUSTED_SCHEMA`), returning the new setting.
    #[inline]
    pub fn set_trusted_schema(&mut self, enabled: bool) -> bool {
        self.vtab_registry.trusted_schema = enabled;
        self.vtab_registry.trusted_schema
    }

    /// Returns `true` if any open database slot currently holds a `Read` or `Write` B-tree transaction.
    pub fn any_in_transaction(&self) -> bool {
        self.slots.iter().any(|slot| {
            slot.btree
                .as_ref()
                .is_some_and(|bt| bt.transaction_state() != TransactionState::Open)
        })
    }

    /// Returns `true` if any open database slot currently holds a `Write` B-tree transaction.
    pub fn any_in_write_transaction(&self) -> bool {
        self.slots.iter().any(|slot| {
            slot.btree
                .as_ref()
                .is_some_and(|bt| bt.transaction_state() == TransactionState::Write)
        })
    }

    /// Connection lock-byte geometry.
    #[inline]
    pub const fn lock_geometry(&self) -> LockGeometry {
        self.lock_geometry
    }

    /// Shared connection interrupt flag.
    #[inline]
    pub fn interrupt_flag(&self) -> &Arc<AtomicBool> {
        &self.interrupt_flag
    }

    /// Updates the shared interrupt flag across all open [`Btree`] slots and future temporary/attached opens.
    pub fn set_interrupt_flag(&mut self, flag: Arc<AtomicBool>) {
        for slot in &mut self.slots {
            if let Some(ref mut bt) = slot.btree {
                bt.set_interrupt_flag(Some(Arc::clone(&flag)));
            }
        }
        self.interrupt_flag = flag;
    }

    /// Whether a DDL statement's schema-cookie scope is active.
    #[inline]
    pub(crate) const fn in_cookie_scope(&self) -> bool {
        self.ddl_cookie_depth != 0
    }

    /// The most subsavepoints any open database's pager holds (the SQL savepoints plus the
    /// statement journals of the statements running).
    pub(crate) fn c_parse_active(&self) -> bool {
        self.c_parse_depth > 0
    }

    pub(crate) fn c_parse_enter(&mut self) {
        self.c_parse_depth += 1;
    }

    pub(crate) fn c_parse_leave(&mut self) {
        self.c_parse_depth = self.c_parse_depth.saturating_sub(1);
    }

    pub(crate) fn max_subsavepoint_depth(&self) -> usize {
        self.slots()
            .iter()
            .filter_map(|slot| slot.btree.as_ref().filter(|bt| bt.holds_mutex()))
            .map(|bt| bt.pager().subsavepoint_depth())
            .max()
            .unwrap_or(0)
    }

    /// Immutable slice of all slots (`0..nDb`).
    #[inline]
    pub fn slots(&self) -> &[DbSlot] {
        &self.slots
    }

    /// Mutable slice of all slots (`0..nDb`).
    #[inline]
    pub fn slots_mut(&mut self) -> &mut [DbSlot] {
        &mut self.slots
    }

    /// Returns immutable reference to slot `id`, if within `0..nDb`.
    #[inline]
    pub fn slot(&self, id: DatabaseId) -> Option<&DbSlot> {
        self.slots.get(id.index())
    }

    /// Returns mutable reference to slot `id`, if within `0..nDb`.
    #[inline]
    pub fn slot_mut(&mut self, id: DatabaseId) -> Option<&mut DbSlot> {
        self.slots.get_mut(id.index())
    }

    /// Returns `"main"` slot (`0`).
    #[inline]
    pub fn main_slot(&self) -> &DbSlot {
        &self.slots[0]
    }

    /// Returns `"main"` [`Btree`].
    #[inline]
    pub fn main_btree(&self) -> &Btree {
        self.slots[0]
            .btree
            .as_ref()
            .expect("main slot Btree is always open")
    }

    /// Returns mutable `"main"` [`Btree`].
    #[inline]
    pub fn main_btree_mut(&mut self) -> &mut Btree {
        self.slots[0]
            .btree
            .as_mut()
            .expect("main slot Btree is always open")
    }

    /// Returns `"main"` [`Schema`].
    #[inline]
    pub fn main_schema(&self) -> &Schema {
        &self.slots[0].schema
    }

    /// Returns `"temp"` [`SchemaInstanceId`] (slot `1`).
    #[inline]
    pub fn temp_schema_instance_id(&self) -> SchemaInstanceId {
        self.slots[1].schema_instance_id
    }

    pub(crate) fn temp_schema_cache_size(&self) -> i32 {
        self.temp_schema_cache_size
    }

    pub(crate) fn set_pragma_cache_size(&mut self, db_id: DatabaseId, size: i32) {
        if db_id == DatabaseId::TEMP {
            self.temp_schema_cache_size = size;
        }
        if let Some(btree) = self.slot_mut(db_id).and_then(|slot| slot.btree.as_mut()) {
            btree.set_cache_size(size);
        }
    }

    /// Returns `true` if slot `1` (`"temp"`) has already opened its [`Btree`].
    #[inline]
    pub fn is_temp_open(&self) -> bool {
        self.slots[1].btree.is_some()
    }

    /// SQLITE_LegacyFileFmt: the main database's pager carries it (reading a format-4 main
    /// schema clears it there, as sqlite3InitOne clears db->flags).
    pub(crate) fn legacy_file_format(&self) -> bool {
        self.slots.first()
            .and_then(|s| s.btree.as_ref())
            .filter(|bt| bt.holds_mutex())
            .map_or(self.legacy_file_format, |bt| bt.pager().legacy_file_format())
    }

    /// Sets SQLITE_LegacyFileFmt on every open database of the connection.
    pub(crate) fn set_legacy_file_format(&mut self, on: bool) {
        self.legacy_file_format = on;
        for slot in &mut self.slots {
            if let Some(bt) = slot.btree.as_mut() {
                bt.pager_mut().set_legacy_file_format(on);
            }
        }
    }

    /// Lazily opens the `"temp"` [`Btree`] in slot `1` if not already open (`sqlite3OpenTempDatabase`
    /// in `build.c`), respecting `self.temp_store`, `encoding`, and `writable_schema`.
    pub fn ensure_temp_open(
        &mut self,
        encoding: TextEncoding,
        writable_schema: bool,
    ) -> Result<&mut DbSlot> {
        if self.slots[1].btree.is_none() {
            let opts = PagerOpenOptions {
                // C first opens with the build default, then applies nextPagesize.
                default_page_size: self.attach_page_size,
                lock_geometry: Some(self.lock_geometry),
                db_kind: Some(DatabaseKind::PrivateTemporary),
                temp_in_memory: self.temp_store.is_memory(),
                ..PagerOpenOptions::default()
            };
            let mut bt = Btree::open_private_temporary(Arc::clone(&self.disk_vfs), opts)?;
            #[cfg(feature = "unlock-notify")]
            bt.set_owner_conn_id(self.owner_conn_id);
            bt.set_auto_vacuum_pages("temp", self.auto_vacuum_pages.as_ref());
            // btree.c:2715 initializes Pager.szMmap even when its TEMP fd is
            // unopened. pagerOpentemp does not later apply it to the new fd.
            bt.pager_mut().set_mmap_limit(self.mmap_limit);
            let legacy = self.legacy_file_format();
            bt.pager_mut().set_legacy_file_format(legacy);
            bt.pager_mut().set_pragma_page_size(self.next_page_size)?;
            bt.set_interrupt_flag(Some(Arc::clone(&self.interrupt_flag)));
            bt.set_writable_schema(writable_schema);
            bt.set_cell_size_check(self.cell_size_check);
            let _ = bt.pager_mut().set_locking_mode(LockingMode::Exclusive);
            bt.pager_mut().set_encoding(encoding)?;
            for tracker in &self.slots[1].backup_trackers {
                bt.pager_mut().attach_backup_tracker(Arc::clone(tracker));
            }
            let mut bt = bt;
            bt.pager_mut().set_reset_database(self.reset_database);
            self.slots[1].btree = Some(bt);
            // prepare.c:277-281, build.c:5482-5509: if sqlite3InitOne(db, 1) already
            // set DB_SchemaLoaded while pBt==0, opening the fresh empty TEMP Btree
            // keeps the empty TEMP schema loaded.
            if self.slots[1].c_loaded {
                self.slots[1].schema.loaded = true;
            }
            self.apply_subj_in_memory();
        }
        Ok(&mut self.slots[1])
    }

    /// Updates `PRAGMA temp_store` (`changeTempStorage` / `invalidateTempStorage` in `pragma.c:159-192`).
    /// Returns `Ok(true)` if an open `"temp"` database was closed and invalidated.
    pub fn set_temp_store(&mut self, mode: TempStoreMode, in_autocommit: bool) -> Result<bool> {
        if self.temp_store == mode {
            return Ok(false);
        }
        let closed = self.invalidate_temp_storage(in_autocommit)?;
        self.temp_store = mode;
        self.apply_subj_in_memory();
        Ok(closed)
    }

    /// `sqlite3TempInMemory(db)` (main.c:2729-2742, `SQLITE_TEMP_STORE==1`: `db->temp_store==2`),
    /// which `sqlite3BtreeBeginTrans` hands to `sqlite3PagerBegin` as `subjInMemory`
    /// (btree.c:3748): sub-journals of a connection with `temp_store=memory` never go to a file.
    pub(crate) fn apply_subj_in_memory(&mut self) {
        let on = self.temp_store.is_memory();
        for slot in &mut self.slots {
            if let Some(bt) = slot.btree.as_mut() {
                bt.pager_mut().set_subj_in_memory(on);
            }
        }
    }

    fn invalidate_temp_storage(&mut self, in_autocommit: bool) -> Result<bool> {
        if let Some(ref mut bt) = self.slots[1].btree {
            if !in_autocommit || bt.transaction_state() != TransactionState::Open {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "temporary storage cannot be changed from within a transaction",
                ));
            }
            // pragma.c:169-173 (trunk d9a1b4d): sqlite3BtreeIsInBackup(db->aDb[1].pBt)
            if bt.pager().is_in_backup() {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "temporary storage cannot be changed while a backup is running",
                ));
            }
            bt.close_with_wal_checkpoint(!self.no_ckpt_on_close)?;
            let temp = &mut self.slots[DatabaseId::TEMP.index()];
            temp.btree = None;
            // sqlite3SchemaClear drops the catalog but leaves its cookie.
            let cookie = temp.schema.schema_cookie;
            temp.replace_schema(Schema::default());
            temp.schema.schema_cookie = cookie;
            self.temp_trigger_bindings.clear();
            let temp_inst = self.slots[1].schema_instance_id;
            self.invalidate_blobs_for_instance(temp_inst);
            // (invalidateTempStorage: sqlite3BtreeClose frees the temp schema, and the
            // sqlite3ResetAllSchemasOfConnection that follows unlocks its VTables)
            self.vtab_registry.retire_schemas(Some(&["temp".to_owned()]));
            return Ok(true);
        }
        Ok(false)
    }

    /// SQL invalidateTempStorage also clears the loaded schemas of open Btrees.
    pub(crate) fn set_sql_temp_store(&mut self, mode: TempStoreMode, in_autocommit: bool) -> Result<bool> {
        let closed = self.set_temp_store(mode, in_autocommit)?;
        if closed {
            self.clear_schemas_after_temp_invalidation();
        }
        Ok(closed)
    }

    fn clear_schemas_after_temp_invalidation(&mut self) {
        self.c_clear_all_schemas();
        for slot in &mut self.slots {
            if slot.btree.is_some() {
                slot.replace_schema(Schema::default());
            }
        }
    }

    pub(crate) fn set_temp_store_directory(&mut self, directory: String, in_autocommit: bool) -> Result<bool> {
        if !directory.is_empty() && !self.disk_vfs.temporary_directory_writable(Path::new(&directory)) {
            return Err(SqliteError::new(ErrorCode::Error, "not a writable directory"));
        }
        let invalidation = if self.temp_store.is_memory() {
            Ok(false)
        } else {
            self.invalidate_temp_storage(in_autocommit)
        };
        sqliters_vfs::set_temporary_directory((!directory.is_empty()).then_some(directory));
        if invalidation.as_ref().is_ok_and(|closed| *closed) {
            self.clear_schemas_after_temp_invalidation();
        }
        invalidation
    }

    /// `SQLITE_DBCONFIG_MAINDBNAME` (`main.c:980`): renames the primary (`aDb[0]`) schema.
    pub fn set_main_db_name(&mut self, name: String) {
        self.slots[0].name = name;
    }

    /// Finds a database slot by case-insensitive schema name across `0..nDb`, **including** slot `1`
    /// (`"temp"`) even when `"temp"`'s [`Btree`] has not been opened yet (`sqlite3FindDbName`,
    /// `build.c:1038`: `"main"` is always an acceptable alias for slot `0`).
    pub fn find_db_id(&self, schema_name: &str) -> Option<DatabaseId> {
        for (i, slot) in self.slots.iter().enumerate().rev() {
            if slot.name.eq_ignore_ascii_case(schema_name) {
                return Some(DatabaseId(i));
            }
            if i == 0 && schema_name.eq_ignore_ascii_case("main") {
                return Some(DatabaseId::MAIN);
            }
        }
        None
    }

    /// Finds an **open** database slot for `DETACH`, skipping any slot whose `btree` is `None`
    /// (`if (pDb->pBt == 0) continue;` in `attach.c:333`).
    pub fn find_open_db_id_for_detach(&self, schema_name: &str) -> Option<DatabaseId> {
        self.slots
            .iter()
            .position(|slot| slot.btree.is_some() && slot.name.eq_ignore_ascii_case(schema_name))
            .map(DatabaseId)
    }

    /// Resolves an optional schema qualifier for DDL / `PRAGMA` / `VACUUM` (`sqlite3TwoPartName`),
    /// returning `"unknown database <schema>"` if not found.
    pub fn resolve_schema_or_err(&self, schema_name: Option<&str>) -> Result<DatabaseId> {
        match schema_name {
            None => Ok(DatabaseId::MAIN),
            Some(s) => self
                .find_db_id(s)
                .ok_or_else(|| SqliteError::new(ErrorCode::Error, format!("unknown database {s}"))),
        }
    }

    /// Unqualified object search order: `1: temp` (when open) -> `0: main` -> `2..nDb: attached`.
    pub fn unqualified_search_order(&self) -> Vec<DatabaseId> {
        let mut order = Vec::with_capacity(self.slots.len());
        if self.slots[1].btree.is_some() {
            order.push(DatabaseId::TEMP);
        }
        order.push(DatabaseId::MAIN);
        for idx in 2..self.slots.len() {
            order.push(DatabaseId(idx));
        }
        order
    }

    #[inline]
    fn unqualified_search_ids(&self) -> impl Iterator<Item = DatabaseId> + '_ {
        let temp = self.slots[1].btree.is_some().then_some(DatabaseId::TEMP);
        temp.into_iter()
            .chain(std::iter::once(DatabaseId::MAIN))
            .chain((2..self.slots.len()).map(DatabaseId))
    }

    /// Returns `true` if `table_name` is a built-in catalog table name in `db_id`.
    #[inline]
    pub fn is_catalog_table_in_db(db_id: DatabaseId, table_name: &str) -> bool {
        if table_name.eq_ignore_ascii_case("sqlite_master")
            || table_name.eq_ignore_ascii_case("sqlite_schema")
        {
            true
        } else {
            db_id == DatabaseId::TEMP
                && (table_name.eq_ignore_ascii_case("sqlite_temp_master")
                    || table_name.eq_ignore_ascii_case("sqlite_temp_schema"))
        }
    }

    /// Resolves a catalog table reference (`sqlite_master`, `sqlite_schema`, `sqlite_temp_master`,
    /// `sqlite_temp_schema`), returning `Ok(Some(db_id))` when `(schema, name)` names a valid
    /// catalog table, `Ok(None)` when `name` is not a catalog table, or `Err("no such table: ...")`
    /// when `schema` is unknown or `sqlite_temp_master` is qualified with a non-`temp` schema.
    pub fn resolve_catalog_table(&self, qname: &QualifiedName) -> Result<Option<DatabaseId>> {
        let name = qname.name.as_str();
        let is_std_cat = name.eq_ignore_ascii_case("sqlite_master")
            || name.eq_ignore_ascii_case("sqlite_schema");
        let is_temp_cat = name.eq_ignore_ascii_case("sqlite_temp_master")
            || name.eq_ignore_ascii_case("sqlite_temp_schema");
        if !is_std_cat && !is_temp_cat {
            return Ok(None);
        }
        match qname.schema.as_deref() {
            None => {
                if is_temp_cat {
                    Ok(Some(DatabaseId::TEMP))
                } else {
                    Ok(Some(DatabaseId::MAIN))
                }
            }
            Some(s) => {
                let Some(db_id) = self.find_db_id(s) else {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        format!("no such table: {s}.{name}"),
                    ));
                };
                if is_temp_cat && db_id != DatabaseId::TEMP {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        format!("no such table: {s}.{name}"),
                    ));
                }
                Ok(Some(db_id))
            }
        }
    }

    /// Locates a relation (catalog table, user table, or view) across [`DatabaseSet`] following
    /// `sqlite3LocateTable` (`temp -> main -> attached` when unqualified; exact slot when qualified),
    /// treating tables and views as a single per-database namespace so `temp` views shadow `main`
    /// tables and `temp` tables shadow `main` views.
    pub fn find_relation_in_set(
        &self,
        qname: &QualifiedName,
    ) -> Result<Option<(DatabaseId, ResolvedRelation)>> {
        if let Some(cat_db_id) = self.resolve_catalog_table(qname)? {
            let mut tbl = TableSchema::sqlite_schema_table();
            tbl.name = qname.name.clone();
            if cat_db_id == DatabaseId::TEMP && !self.is_temp_open() {
                tbl.root_pgno = 0;
            }
            return Ok(Some((cat_db_id, ResolvedRelation::Table(Box::new(tbl)))));
        }
        if let Some(ref s) = qname.schema {
            let Some(db_id) = self.find_db_id(s) else {
                return Ok(None);
            };
            let Some(slot) = self.slot(db_id) else {
                return Ok(None);
            };
            if slot.btree.is_none() {
                return Ok(None);
            }
            if let Some(tbl) = slot.schema.find_user_table(&qname.name) {
                return Ok(Some((
                    db_id,
                    ResolvedRelation::Table(Box::new(tbl.clone())),
                )));
            }
            if let Some(view) = slot.schema.find_view(&qname.name) {
                return Ok(Some((
                    db_id,
                    ResolvedRelation::View(Box::new(view.clone())),
                )));
            }
            Ok(None)
        } else {
            for db_id in self.unqualified_search_order() {
                if let Some(slot) = self.slot(db_id) {
                    if let Some(tbl) = slot.schema.find_user_table(&qname.name) {
                        return Ok(Some((
                            db_id,
                            ResolvedRelation::Table(Box::new(tbl.clone())),
                        )));
                    }
                    if let Some(view) = slot.schema.find_view(&qname.name) {
                        return Ok(Some((
                            db_id,
                            ResolvedRelation::View(Box::new(view.clone())),
                        )));
                    }
                }
            }
            Ok(None)
        }
    }

    /// Locates a relation by reference without cloning [`TableSchema`] or [`ViewSchema`].
    pub fn find_relation_ref_in_set(
        &self,
        qname: &QualifiedName,
    ) -> Result<Option<(DatabaseId, RelationRef<'_>)>> {
        if let Some(cat_db_id) = self.resolve_catalog_table(qname)? {
            return Ok(Some((cat_db_id, RelationRef::CatalogTable)));
        }
        if let Some(ref s) = qname.schema {
            let Some(db_id) = self.find_db_id(s) else {
                return Ok(None);
            };
            let Some(slot) = self.slot(db_id) else {
                return Ok(None);
            };
            if slot.btree.is_none() {
                return Ok(None);
            }
            if let Some(tbl) = slot.schema.find_user_table(&qname.name) {
                return Ok(Some((db_id, RelationRef::Table(tbl))));
            }
            if let Some(view) = slot.schema.find_view(&qname.name) {
                return Ok(Some((db_id, RelationRef::View(view))));
            }
            Ok(None)
        } else {
            // Unqualified search order: `temp` (if open) -> `main` -> `attached[2..]` without Vec alloc!
            if self.slots[1].btree.is_some() {
                let slot = &self.slots[1];
                if let Some(tbl) = slot.schema.find_user_table(&qname.name) {
                    return Ok(Some((DatabaseId::TEMP, RelationRef::Table(tbl))));
                }
                if let Some(view) = slot.schema.find_view(&qname.name) {
                    return Ok(Some((DatabaseId::TEMP, RelationRef::View(view))));
                }
            }
            {
                let slot = &self.slots[0];
                if let Some(tbl) = slot.schema.find_user_table(&qname.name) {
                    return Ok(Some((DatabaseId::MAIN, RelationRef::Table(tbl))));
                }
                if let Some(view) = slot.schema.find_view(&qname.name) {
                    return Ok(Some((DatabaseId::MAIN, RelationRef::View(view))));
                }
            }
            for idx in 2..self.slots.len() {
                let slot = &self.slots[idx];
                if let Some(tbl) = slot.schema.find_user_table(&qname.name) {
                    return Ok(Some((DatabaseId(idx), RelationRef::Table(tbl))));
                }
                if let Some(view) = slot.schema.find_view(&qname.name) {
                    return Ok(Some((DatabaseId(idx), RelationRef::View(view))));
                }
            }
            Ok(None)
        }
    }

    /// Locates a view across [`DatabaseSet`] (`temp -> main -> attached` when unqualified).
    pub fn find_view_in_set(&self, qname: &QualifiedName) -> Option<(DatabaseId, &ViewSchema)> {
        if let Some(ref s) = qname.schema {
            let db_id = self.find_db_id(s)?;
            let slot = self.slot(db_id)?;
            slot.btree.as_ref()?;
            slot.schema.find_view(&qname.name).map(|v| (db_id, v))
        } else {
            for db_id in self.unqualified_search_ids() {
                if let Some(slot) = self.slot(db_id) {
                    if slot.schema.find_user_table(&qname.name).is_some()
                        || slot.schema.find_virtual_table(&qname.name).is_some()
                    {
                        return None;
                    }
                    if let Some(view) = slot.schema.find_view(&qname.name) {
                        return Some((db_id, view));
                    }
                }
            }
            None
        }
    }

    /// Locates a user table (excluding catalog tables) across [`DatabaseSet`].
    pub fn find_user_table_in_set(
        &self,
        qname: &QualifiedName,
    ) -> Option<(DatabaseId, &TableSchema)> {
        if let Some(ref s) = qname.schema {
            let db_id = self.find_db_id(s)?;
            let slot = self.slot(db_id)?;
            slot.btree.as_ref()?;
            slot.schema.find_user_table(&qname.name).map(|t| (db_id, t))
        } else {
            for db_id in self.unqualified_search_ids() {
                if let Some(slot) = self.slot(db_id) {
                    if let Some(tbl) = slot.schema.find_user_table(&qname.name) {
                        return Some((db_id, tbl));
                    }
                    if slot.schema.find_view(&qname.name).is_some()
                        || slot.schema.find_virtual_table(&qname.name).is_some()
                    {
                        return None;
                    }
                }
            }
            None
        }
    }

    /// Locates a persistent virtual table definition across [`DatabaseSet`].
    pub fn find_virtual_table_in_set(
        &self,
        qname: &QualifiedName,
    ) -> Option<(DatabaseId, &crate::schema::VirtualTableDef)> {
        if let Some(ref s) = qname.schema {
            let db_id = self.find_db_id(s)?;
            let slot = self.slot(db_id)?;
            slot.btree.as_ref()?;
            slot.schema
                .find_virtual_table(&qname.name)
                .map(|vt| (db_id, vt))
        } else {
            for db_id in self.unqualified_search_ids() {
                if let Some(slot) = self.slot(db_id) {
                    if let Some(vt) = slot.schema.find_virtual_table(&qname.name) {
                        return Some((db_id, vt));
                    }
                    if slot.schema.find_user_table(&qname.name).is_some()
                        || slot.schema.find_view(&qname.name).is_some()
                    {
                        return None;
                    }
                }
            }
            None
        }
    }

    /// Looks up an already-connected virtual table entry by reference with zero heap allocations.
    pub fn find_connected_vtab_entry_in_set(
        &self,
        qname: &QualifiedName,
        allow_eponymous: bool,
    ) -> Option<(DatabaseId, &str, &crate::vtab::ConnectedVTabEntry)> {
        if self
            .vtab_registry
            .get_connected("main", &qname.name)
            .is_none()
            && qname.schema.is_none()
            && self.slots.len() <= 2
            && self.slots[1].btree.is_none()
        {
            return None;
        }
        if let Some(ref s) = qname.schema {
            let db_id = self.find_db_id(s)?;
            let slot = self.slot(db_id)?;
            if db_id != DatabaseId::TEMP && slot.btree.is_none() {
                return None;
            }
            if let Some(vt) = slot.schema.find_virtual_table(&qname.name)
                && let Some(entry) = self.vtab_registry.get_connected(&slot.name, &vt.name)
            {
                return Some((db_id, slot.name.as_str(), entry));
            }
            if allow_eponymous
                && slot.schema.find_user_table(&qname.name).is_none()
                && slot.schema.find_view(&qname.name).is_none()
                && let Some(entry) = self.vtab_registry.get_connected(&slot.name, &qname.name)
            {
                // (an eponymous table is the module's own, in main whatever schema the name
                // is qualified with: sqlite3VtabEponymousTableInit(), vtab.c, "pTab->pSchema =
                // db->aDb[0].pSchema"; its OP_Transaction is on database 0)
                if entry.is_eponymous {
                    return Some((DatabaseId::MAIN, self.slots[0].name.as_str(), entry));
                }
                return Some((db_id, slot.name.as_str(), entry));
            }
            return None;
        }

        if let Some((db_id, vt)) = self.find_virtual_table_in_set(qname)
            && let Some(slot) = self.slot(db_id)
            && let Some(entry) = self.vtab_registry.get_connected(&slot.name, &vt.name)
        {
            return Some((db_id, slot.name.as_str(), entry));
        }

        if allow_eponymous
            && self.find_user_table_in_set(qname).is_none()
            && self.find_view_in_set(qname).is_none()
            && let Some(entry) = self.vtab_registry.get_connected("main", &qname.name)
        {
            return Some((DatabaseId::MAIN, "main", entry));
        }
        None
    }

    /// Finds a database slot by its stable [`SchemaInstanceId`].
    pub fn find_db_id_by_instance(&self, instance_id: SchemaInstanceId) -> Option<DatabaseId> {
        self.slots
            .iter()
            .position(|slot| slot.schema_instance_id == instance_id)
            .map(DatabaseId)
    }

    /// Returns mutable reference to the slot with `instance_id`.
    pub fn slot_by_instance_mut(&mut self, instance_id: SchemaInstanceId) -> Option<&mut DbSlot> {
        self.slots
            .iter_mut()
            .find(|slot| slot.schema_instance_id == instance_id)
    }

    /// Appends a newly attached database slot (`slots[2..]`), assigning a fresh monotonic
    /// [`SchemaInstanceId`].
    pub fn attach_slot(
        &mut self,
        name: String,
        mut btree: Btree,
        schema: Schema,
        enable_8_3_names: bool,
    ) -> Result<DatabaseId> {
        if self.attached_count() >= self.max_attached {
            let _ = btree.close_with_wal_checkpoint(!self.no_ckpt_on_close);
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("too many attached databases - max {}", self.max_attached),
            ));
        }
        if self.find_db_id(&name).is_some() {
            let _ = btree.close_with_wal_checkpoint(!self.no_ckpt_on_close);
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("database {name} is already in use"),
            ));
        }
        btree.set_interrupt_flag(Some(Arc::clone(&self.interrupt_flag)));
        #[cfg(feature = "unlock-notify")]
        btree.set_owner_conn_id(self.owner_conn_id);
        btree.set_auto_vacuum_pages(&name, self.auto_vacuum_pages.as_ref());
        // attach.c: "sqlite3BtreeSetPagerFlags(pNew->pBt, PAGER_SYNCHRONOUS_FULL | (db->flags &
        // PAGER_FLAGS_MASK))" — the new database takes the connection's `cache_spill` setting.
        btree.set_cache_spill(self.cache_spill);
        btree.pager_mut().set_mmap_limit(self.mmap_limit);
        btree.pager_mut().set_reset_database(self.reset_database);
        btree.pager_mut().set_legacy_file_format(self.legacy_file_format());
        let instance_id = SchemaInstanceId(self.next_schema_instance_id);
        self.next_schema_instance_id += 1;
        let db_id = DatabaseId(self.slots.len());
        self.slots.push(DbSlot {
            reset_on_fault: false,
            name,
            btree: Some(btree),
            schema,
            schema_instance_id: instance_id,
            c_generation: 0,
            c_loaded: false,
            c_clear_seq: 0,
            c_stat_dirty: false,
            c_stat_seen: Default::default(),
            c_stat_stale: Default::default(),
            c_incremental: Default::default(),
            c_stat_reverse: false,
            c_tbl_hash: None,
            c_rowest_clamped: false,
            c_rowest_tables: Default::default(),
            c_maybe_reanalyze: Default::default(),
                c_schema_rows: Default::default(),
                c_schema_rows_used: Default::default(),
                c_stat_load: Default::default(),
                #[cfg(feature = "stat4")]
                c_stat4_load: Default::default(),
            enable_8_3_names,
            opened_with_uri: false,
            active_backups: 0,
            backup_trackers: Vec::new(),
            shared_schema_version: 0,
        });
        if let Some(slot) = self.slots.last_mut()
            && slot.btree.as_ref().is_some_and(|bt| bt.sharable() && bt.holds_mutex())
        {
            slot.sync_from_shared_schema();
        }
        self.apply_subj_in_memory();
        Ok(db_id)
    }

    /// Detaches attached slot `id` (`id.index() >= 2`), invoking [`Self::detach_temp_triggers`],
    /// closing its [`Btree`], and collapsing subsequent slots left by 1 (`sqlite3CollapseDatabaseArray`).
    ///
    /// Returns `(detached_schema_instance_id, redirected_temp_trigger_count)`.
    pub fn detach_slot(&mut self, id: DatabaseId) -> Result<(SchemaInstanceId, usize)> {
        let idx = id.index();
        if idx < 2 || idx >= self.slots.len() {
            return Err(SqliteError::misuse(format!(
                "detach_slot called on non-attached slot {idx}"
            )));
        }
        let mut removed = self.slots.remove(idx);
        self.vtab_registry.retire_detached(&removed.name);
        let redirected = self.detach_temp_triggers(removed.schema_instance_id);
        if let Some(ref mut bt) = removed.btree {
            bt.close_with_wal_checkpoint(!self.no_ckpt_on_close)?;
        }
        Ok((removed.schema_instance_id, redirected))
    }

    /// Registers a `TEMP` trigger binding referencing `target_schema_instance_id` (`Trigger::pTabSchema`).
    pub fn register_temp_trigger_binding(&mut self, binding: TempTriggerBinding) {
        self.temp_trigger_bindings.push(binding);
    }

    /// Returns active `TEMP` trigger bindings registered on this connection.
    #[inline]
    pub fn temp_trigger_bindings(&self) -> &[TempTriggerBinding] {
        &self.temp_trigger_bindings
    }

    /// Redirects any `TEMP` trigger bindings referencing `detached_schema_instance_id` to `"temp"`'s
    /// [`SchemaInstanceId`] (`attach.c:63-74`), returning the number of redirected bindings.
    pub fn detach_temp_triggers(&mut self, detached_schema_instance_id: SchemaInstanceId) -> usize {
        let temp_id = self.slots[1].schema_instance_id;
        let mut redirected = 0;
        let mut changed = false;
        for tr in &mut self.slots[1].schema.triggers {
            if tr.target_schema_instance_id == Some(detached_schema_instance_id) {
                tr.target_schema_instance_id = Some(temp_id);
                tr.detached_to_temp = true;
                changed = true;
            }
        }
        if changed {
            // (the trigger objects of the TEMP schema now belong to it: the generator's kept
            // objects of that schema are loaded again, as the objects of a schema C has reset)
            self.slots[1].note_c_schema_reset();
        }
        for binding in &mut self.temp_trigger_bindings {
            if binding.target_schema_instance_id == detached_schema_instance_id {
                binding.target_schema_instance_id = temp_id;
                redirected += 1;
            }
        }
        redirected
    }

    /// Returns all active triggers attached to `(target_db_id, relation_name)` in exact execution
    /// order (`sqlite3TriggerList` + `pTab->pTrigger` in `sqlite/src/trigger.c:50-82, 416-421, 827-840`):
    /// - For a non-`TEMP` target relation: `TEMP` triggers targeting `(target_db_id, relation_name)` in
    ///   creation order (`trigHash` LIFO reversed by `sqlite3TriggerList` prepend), followed (when
    ///   `self.enable_trigger` is `true`) by permanent triggers in `target_db_id` in LIFO reverse-creation order.
    /// - For a `TEMP` target relation: `TEMP` triggers in LIFO reverse-creation order (`pTab->pTrigger`),
    ///   unaffected by `self.enable_trigger` (`SQLITE_DBCONFIG_ENABLE_TRIGGER` only disables non-`TEMP` triggers).
    pub fn triggers_for_relation(
        &self,
        target_db_id: DatabaseId,
        relation_name: &str,
    ) -> Vec<(DatabaseId, TriggerSchema)> {
        let Some(target_slot) = self.slot(target_db_id) else {
            return Vec::new();
        };
        let target_inst = target_slot.schema_instance_id;
        let mut out = Vec::new();

        if target_db_id == DatabaseId::TEMP {
            if self.is_temp_open() {
                for tr in self.slots[1].schema.triggers.iter().rev() {
                    if tr.is_active()
                        && !tr.detached_to_temp
                        && tr.target_schema_instance_id == Some(target_inst)
                        && tr.tbl_name.eq_ignore_ascii_case(relation_name)
                    {
                        out.push((DatabaseId::TEMP, tr.clone()));
                    }
                }
            }
            return out;
        }

        if self.is_temp_open() {
            for tr in &self.slots[1].schema.triggers {
                if tr.is_active()
                    && !tr.detached_to_temp
                    && tr.target_schema_instance_id == Some(target_inst)
                    && tr.tbl_name.eq_ignore_ascii_case(relation_name)
                {
                    out.push((DatabaseId::TEMP, tr.clone()));
                }
            }
        }

        if self.enable_trigger {
            for tr in target_slot.schema.triggers.iter().rev() {
                if tr.is_active() && tr.tbl_name.eq_ignore_ascii_case(relation_name) {
                    out.push((target_db_id, tr.clone()));
                }
            }
        }

        out
    }

    /// Re-synchronizes [`Self::temp_trigger_bindings`] from `slots[1].schema.triggers`.
    pub fn sync_temp_trigger_bindings_from_schema(&mut self) {
        self.temp_trigger_bindings.clear();
        if !self.is_temp_open() {
            return;
        }
        for tr in &self.slots[1].schema.triggers {
            if tr.is_active()
                && let Some(inst) = tr.target_schema_instance_id
            {
                self.temp_trigger_bindings.push(TempTriggerBinding {
                    trigger_name: tr.name.clone(),
                    target_schema_instance_id: inst,
                    target_table_name: tr.tbl_name.clone(),
                });
            }
        }
    }

    /// Resolves a `TEMP` trigger target relation as seen during `sqlite3InitOne(db, 1)` at
    /// `trigger_rowid`: all permanent schemas (`main`, `attached`) are already loaded, while in
    /// `TEMP` only tables/views with `schema_rowid < trigger_rowid` existed when the trigger was parsed.
    fn find_relation_for_temp_trigger_init(
        &self,
        qname: &QualifiedName,
        trigger_rowid: i64,
    ) -> Result<Option<(DatabaseId, ResolvedRelation)>> {
        if Schema::is_schema_table_name(&qname.name) {
            return self.find_relation_in_set(qname);
        }
        let visible_in_slot = |db_id: DatabaseId, slot: &DbSlot| -> Option<ResolvedRelation> {
            if let Some(tbl) = slot.schema.find_user_table(&qname.name)
                && (db_id != DatabaseId::TEMP || tbl.schema_rowid < trigger_rowid)
            {
                return Some(ResolvedRelation::Table(Box::new(tbl.clone())));
            }
            if let Some(view) = slot.schema.find_view(&qname.name)
                && (db_id != DatabaseId::TEMP || view.schema_rowid < trigger_rowid)
            {
                return Some(ResolvedRelation::View(Box::new(view.clone())));
            }
            None
        };
        if let Some(ref s) = qname.schema {
            let Some(db_id) = self.find_db_id(s) else {
                return Ok(None);
            };
            let Some(slot) = self.slot(db_id) else {
                return Ok(None);
            };
            if slot.btree.is_none() {
                return Ok(None);
            }
            Ok(visible_in_slot(db_id, slot).map(|rel| (db_id, rel)))
        } else {
            for db_id in self.unqualified_search_order() {
                if let Some(slot) = self.slot(db_id)
                    && let Some(rel) = visible_in_slot(db_id, slot)
                {
                    return Ok(Some((db_id, rel)));
                }
            }
            Ok(None)
        }
    }

    /// Reconciles `TEMP` triggers in `slots[1].schema.triggers` against the live [`DatabaseSet`].
    ///
    /// Any `TEMP` trigger whose target table/view is missing across `temp`, `main`, and attached
    /// databases (or became incompatible, e.g. table replaced by view) is marked `is_orphan = true`
    /// (`db->init.orphanTrigger = 1` in `sqlite/src/trigger.c:304-317`) without failing schema load!
    pub fn reconcile_temp_triggers(&mut self) -> Result<()> {
        if !self.is_temp_open() {
            self.temp_trigger_bindings.clear();
            return Ok(());
        }
        let writable_schema = self.slots[1]
            .btree
            .as_ref()
            .is_some_and(|b| b.writable_schema());
        let candidates: Vec<(usize, i64, QualifiedName, TriggerTiming)> = self.slots[1]
            .schema
            .triggers
            .iter()
            .enumerate()
            .map(|(idx, tr)| {
                (
                    idx,
                    tr.schema_rowid,
                    QualifiedName {
                        schema: tr.on_table_schema.clone(),
                        name: tr.tbl_name.clone(),
                    },
                    tr.timing,
                )
            })
            .collect();

        let mut resolved_states: Vec<(usize, bool, Option<SchemaInstanceId>)> =
            Vec::with_capacity(candidates.len());
        for (idx, trig_rowid, qn, timing) in candidates {
            match self.find_relation_for_temp_trigger_init(&qn, trig_rowid) {
                Ok(Some((found_db_id, rel))) => {
                    let rel_name = match &rel {
                        ResolvedRelation::Table(t) => t.name.as_str(),
                        ResolvedRelation::View(v) => v.name.as_str(),
                    };
                    if is_reserved_trigger_or_system_name(rel_name)
                        || is_reserved_trigger_or_system_name(&qn.name)
                    {
                        if !writable_schema {
                            let trig_name = &self.slots[1].schema.triggers[idx].name;
                            return Err(SqliteError::corrupt(format!(
                                "malformed database schema ({trig_name}) - cannot create trigger on system table"
                            )));
                        }
                        resolved_states.push((idx, true, None));
                        continue;
                    }
                    let kind_mismatch = matches!(
                        (&rel, timing),
                        (
                            ResolvedRelation::View(_),
                            TriggerTiming::Before | TriggerTiming::After
                        ) | (ResolvedRelation::Table(_), TriggerTiming::InsteadOf)
                    );
                    if kind_mismatch {
                        resolved_states.push((idx, true, None));
                    } else {
                        let inst = self.slots[found_db_id.index()].schema_instance_id;
                        resolved_states.push((idx, false, Some(inst)));
                    }
                }
                _ => {
                    // Orphan `TEMP` trigger (`db->init.orphanTrigger = 1`): retain safely without `Corrupt`!
                    resolved_states.push((idx, true, None));
                }
            }
        }

        for (idx, is_orphan, target_inst) in resolved_states {
            let tr = &mut self.slots[1].schema.triggers[idx];
            // detachTempTriggers() set pTabSchema to the TEMP schema; reading another schema
            // again does not resolve the trigger anew
            if tr.detached_to_temp {
                continue;
            }
            tr.is_orphan = is_orphan;
            tr.target_schema_instance_id = target_inst;
        }
        self.sync_temp_trigger_bindings_from_schema();
        Ok(())
    }

    /// Reloads `slots[1]` (`TEMP`) after an in-connection DDL statement while preserving existing
    /// in-memory `TEMP` trigger bindings (including `detached_to_temp` state from `DETACH DATABASE`).
    pub fn reload_temp_schema_preserving_bindings(&mut self) -> Result<()> {
        if !self.is_temp_open() {
            self.temp_trigger_bindings.clear();
            return Ok(());
        }
        let prior_states: Vec<(i64, bool, Option<SchemaInstanceId>, bool)> = self.slots[1]
            .schema
            .triggers
            .iter()
            .map(|tr| {
                (
                    tr.schema_rowid,
                    tr.is_orphan,
                    tr.target_schema_instance_id,
                    tr.detached_to_temp,
                )
            })
            .collect();
        self.slots[1].reload_schema()?;
        self.reconcile_temp_triggers()?;
        for tr in &mut self.slots[1].schema.triggers {
            if let Some(&(_, was_orphan, prior_inst, was_detached)) = prior_states
                .iter()
                .find(|(rowid, _, _, _)| *rowid == tr.schema_rowid)
            {
                tr.is_orphan = was_orphan;
                tr.target_schema_instance_id = prior_inst;
                tr.detached_to_temp = was_detached;
            }
        }
        self.sync_temp_trigger_bindings_from_schema();
        Ok(())
    }

    /// Re-binds custom collations across all loaded schemas in all slots (`main`, `temp`, attached).
    pub fn rebind_all_collations(
        &mut self,
        collations: &crate::execution_context::CollationRegistry,
    ) {
        for slot in &mut self.slots {
            slot.schema.rebind_collations(collations);
        }
    }

    /// Implements `sqlite3_db_filename(db, zDbName)`: returns the canonical OS path for a named disk
    /// database, or `None` for `"temp"`, `:memory:`, `PrivateTemporary` (`""`), or unknown schemas.
    pub fn db_filename(&self, schema_name: &str) -> Option<&Path> {
        let id = self.find_db_id(schema_name)?;
        if id == DatabaseId::TEMP {
            return None;
        }
        self.slots[id.index()].btree.as_ref()?.db_path()
    }

    /// Closes open [`Btree`] handles in slot order (`main`, `temp`, attached databases).
    pub fn close_all(&mut self) -> Result<()> {
        self.vtab_registry.disconnect_all();
        let mut last_err: Option<SqliteError> = None;
        for slot in &mut self.slots {
            if let Some(ref mut bt) = slot.btree
                && let Err(e) = bt.close_with_wal_checkpoint(!self.no_ckpt_on_close)
            {
                // Preserve the error from the highest slot, as in reverse order.
                last_err = Some(e);
            }
        }
        if let Some(e) = last_err {
            Err(e)
        } else {
            Ok(())
        }
    }
}

impl BtreeAccess for DatabaseSet {
    fn btree_ref(&self, db: DatabaseId) -> Result<&Btree> {
        let slot = self.slots.get(db.index()).ok_or_else(|| {
            SqliteError::misuse(format!("DatabaseId({}) out of range", db.index()))
        })?;
        slot.btree.as_ref().ok_or_else(|| {
            SqliteError::misuse(format!(
                "DatabaseId({}) ({}) Btree is not open",
                db.index(),
                slot.name
            ))
        })
    }

    fn btree_mut(&mut self, db: DatabaseId) -> Result<&mut Btree> {
        let slot = self.slots.get_mut(db.index()).ok_or_else(|| {
            SqliteError::misuse(format!("DatabaseId({}) out of range", db.index()))
        })?;
        slot.btree.as_mut().ok_or_else(|| {
            SqliteError::misuse(format!(
                "DatabaseId({}) ({}) Btree is not open",
                db.index(),
                slot.name
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqliters_types::SQLITE_DEFAULT_PAGE_SIZE;
    use sqliters_vfs::OsVfs;

    #[test]
    fn slot_collapse_and_detach_temp_triggers_preserve_schema_identity() {
        let main_bt = Btree::open_in_memory().unwrap();
        let vfs: Arc<dyn Vfs> = Arc::new(OsVfs::new());
        let flag = Arc::new(AtomicBool::new(false));
        let mut set = DatabaseSet::new(
            main_bt,
            Schema::default(),
            vfs,
            SQLITE_DEFAULT_PAGE_SIZE,
            LockGeometry::default(),
            TempStoreMode::Memory,
            false,
            flag,
        );

        assert_eq!(set.find_db_id("main"), Some(DatabaseId::MAIN));
        assert_eq!(set.find_db_id("TEMP"), Some(DatabaseId::TEMP));
        assert_eq!(set.find_open_db_id_for_detach("temp"), None);

        let id_a = set
            .attach_slot(
                "aux_a".to_owned(),
                Btree::open_in_memory().unwrap(),
                Schema::default(),
                false,
            )
            .unwrap();
        let id_b = set
            .attach_slot(
                "aux_b".to_owned(),
                Btree::open_in_memory().unwrap(),
                Schema::default(),
                false,
            )
            .unwrap();
        assert_eq!(id_a, DatabaseId(2));
        assert_eq!(id_b, DatabaseId(3));

        let inst_a = set.slot(id_a).unwrap().schema_instance_id;
        let inst_b = set.slot(id_b).unwrap().schema_instance_id;
        assert_ne!(inst_a, inst_b);

        set.register_temp_trigger_binding(TempTriggerBinding {
            trigger_name: "tr_on_a".to_owned(),
            target_schema_instance_id: inst_a,
            target_table_name: "t1".to_owned(),
        });

        // Detach slot 2 (`aux_a`): `aux_b` collapses from slot 3 -> slot 2, keeping `inst_b`!
        let (removed_inst, redirected) = set.detach_slot(id_a).unwrap();
        assert_eq!(removed_inst, inst_a);
        assert_eq!(redirected, 1);
        assert_eq!(set.find_db_id("aux_b"), Some(DatabaseId(2)));
        assert_eq!(set.slot(DatabaseId(2)).unwrap().schema_instance_id, inst_b);
        assert_eq!(
            set.temp_trigger_bindings()[0].target_schema_instance_id,
            set.temp_schema_instance_id()
        );

        // Attaching a new database into slot 3 gets a brand-new `SchemaInstanceId`!
        let id_c = set
            .attach_slot(
                "aux_c".to_owned(),
                Btree::open_in_memory().unwrap(),
                Schema::default(),
                false,
            )
            .unwrap();
        assert_eq!(id_c, DatabaseId(3));
        assert_ne!(set.slot(id_c).unwrap().schema_instance_id, inst_a);
        assert_ne!(set.slot(id_c).unwrap().schema_instance_id, inst_b);
    }
}

fn c_stat_owner(entry: &str) -> &str {
    entry.split_once('\u{1}').map_or(entry, |(table, _)| table)
}

/// The tables and indexes (lower case; an index as "<table>\u{1}<index>", the PRIMARY KEY of a
/// WITHOUT ROWID table as "<table>\u{1}") of a database that have `sqlite_stat1` statistics
/// in the core's copy of the schema.
fn c_stat_names(slot: &DbSlot) -> std::collections::HashSet<String> {
    let mut cur = std::collections::HashSet::new();
    for t in &slot.schema.tables {
        if t.stat1.has_stat1 {
            cur.insert(t.name.to_ascii_lowercase());
        }
        if t.without_rowid_pk_stat1
            .as_ref()
            .is_some_and(|s| s.has_stat1)
        {
            cur.insert(format!("{}\u{1}", t.name.to_ascii_lowercase()));
        }
    }
    for ix in &slot.schema.indexes {
        if ix.stat1.as_ref().is_some_and(|s| s.has_stat1) {
            cur.insert(format!(
                "{}\u{1}{}",
                ix.table_name.to_ascii_lowercase(),
                ix.name.to_ascii_lowercase()
            ));
        }
    }
    cur
}

/// `SQLITE_N_LIMIT`
pub(crate) const SQLITE_N_LIMIT: usize = 17;
/// The default `db->aLimit[]` of the reference build (`aHardLimit[]` of main.c, with
/// SQLITE_DEFAULT_WORKER_THREADS 0).
pub(crate) const SQLITE_LIMIT_DEFAULTS: [i32; SQLITE_N_LIMIT] = [
    1_000_000_000, 1_000_000_000, 2000, 1000, 500, 250_000_000, 1000, 10, 50_000, 32_766, 1000, 0,
    2500, 10_000_000, 65_000, 50_000, 1000,
];
/// `aHardLimit[]` of main.c (trunk `5f0981a`: `SQLITE_MAX_CTES = 1_000_000`, default `50_000`).
pub(crate) const SQLITE_LIMIT_HARD: [i32; SQLITE_N_LIMIT] = [
    1_000_000_000, 1_000_000_000, 2000, 1000, 500, 250_000_000, 1000, 10, 50_000, 32_766, 1000, 8,
    2500, 10_000_000, 65_000, 1_000_000, 1000,
];

/// `db->nVdbeExec`, `db->nPrepare`, `db->mxRecursion`, and `db->aLimit[SQLITE_LIMIT_RECURSION]`
/// (sqliteInt.h, prepare.c:907-937, vdbe.c:9436-9451, main.c:3121-3130, status.c:408-419; trunk 0fe0bc3).
///
/// Stored behind `Arc` on both [`DatabaseSet`] and `ConnectionShared` so `sqlite3_limit` and
/// `sqlite3_db_status` for recursion can be called reentrantly from inside SQL UDFs without
/// re-entering the connection lock.
#[derive(Debug)]
pub(crate) struct RecursionState {
    n_vdbe_exec: AtomicI32,
    n_prepare: AtomicI32,
    mx_recursion: AtomicI32,
    limit: AtomicI32,
}

impl RecursionState {
    pub(crate) fn new() -> Self {
        Self {
            n_vdbe_exec: AtomicI32::new(0),
            n_prepare: AtomicI32::new(0),
            mx_recursion: AtomicI32::new(0),
            limit: AtomicI32::new(sqliters_codegen::consts::SQLITE_MAX_RECURSION),
        }
    }

    #[inline]
    pub(crate) fn depth(&self) -> i32 {
        self.n_vdbe_exec.load(Ordering::Relaxed) + self.n_prepare.load(Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn n_vdbe_exec(&self) -> i32 {
        self.n_vdbe_exec.load(Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn limit(&self) -> i32 {
        self.limit.load(Ordering::Relaxed)
    }

    /// `sqlite3LockAndPrepare()` recursion check (prepare.c:907-922).
    pub(crate) fn enter_prepare(&self) -> Result<()> {
        let n_prep = self.n_prepare.fetch_add(1, Ordering::Relaxed) + 1;
        let depth = self.n_vdbe_exec.load(Ordering::Relaxed) + n_prep;
        if depth > self.mx_recursion.load(Ordering::Relaxed) {
            if depth > self.limit.load(Ordering::Relaxed) {
                self.n_prepare.fetch_sub(1, Ordering::Relaxed);
                return Err(SqliteError::new(ErrorCode::Error, "recursion limit exceeded"));
            }
            self.mx_recursion.store(depth, Ordering::Relaxed);
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn leave_prepare(&self) {
        self.n_prepare.fetch_sub(1, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn enter_vdbe_exec(&self) {
        self.n_vdbe_exec.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn leave_vdbe_exec(&self) {
        self.n_vdbe_exec.fetch_sub(1, Ordering::Relaxed);
    }

    /// `OP_Init` recursion check (vdbe.c:9436-9451).
    pub(crate) fn check_exec_init(&self) -> Result<()> {
        let depth = self.depth();
        if depth > self.mx_recursion.load(Ordering::Relaxed) {
            if depth > self.limit.load(Ordering::Relaxed) {
                return Err(SqliteError::new(ErrorCode::Error, "recursion limit exceeded"));
            }
            self.mx_recursion.store(depth, Ordering::Relaxed);
        }
        Ok(())
    }

    /// `sqlite3_limit(db, SQLITE_LIMIT_RECURSION, new_limit)` (main.c:3114-3131).
    pub(crate) fn get_or_set_limit(&self, new_limit: i32) -> i32 {
        let old = self.limit.load(Ordering::Relaxed);
        if new_limit >= 0 {
            let mut v = new_limit.min(sqliters_codegen::consts::SQLITE_MAX_RECURSION);
            let cur = self.depth();
            if v < cur {
                v = cur;
            }
            if self.mx_recursion.load(Ordering::Relaxed) > v {
                self.mx_recursion.store(v, Ordering::Relaxed);
            }
            self.limit.store(v, Ordering::Relaxed);
        }
        old
    }

    /// `sqlite3_db_status64(db, SQLITE_DBSTATUS_RECURSION, ...)` (status.c:408-419).
    pub(crate) fn db_status(&self, reset: bool) -> (i64, i64) {
        let cur = self.depth();
        let hi = self.mx_recursion.load(Ordering::Relaxed);
        if reset {
            self.mx_recursion.store(cur, Ordering::Relaxed);
        }
        (i64::from(cur), i64::from(hi))
    }
}

/// The connection state `sqlite3RunVacuum` (vacuum.c) overrides while it runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct VacuumState {
    /// `db->flags |= ...` (SQLITE_WriteSchema | IgnoreChecks | Comments | AttachCreate | AttachWrite)
    pub(crate) flags_set: u64,
    /// `db->flags &= ~...` (ForeignKeys | ReverseOrder | Defensive | CountRows)
    pub(crate) flags_clear: u64,
    /// `db->mDbFlags |= ...` (DBFLAG_PreferBuiltin | DBFLAG_Vacuum | DBFLAG_VacuumInto)
    pub(crate) m_db_flags: u32,
    /// `db->init.iDb`
    pub(crate) init_i_db: usize,
    /// VACUUM INTO: `db->openFlags` gets CREATE|READWRITE and loses READONLY
    pub(crate) open_rw: bool,
}
