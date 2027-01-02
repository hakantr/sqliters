//! Virtual table host context, module/instance registry, lifecycle hooks, `dbstat`,
//! and eponymous `pragma_*` virtual table modules (`sqlite/src/vtab.c`, `pragma.c`, `dbstat.c`).
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use sqliters_ext::{
    Fts5AuxRegistry, Fts5Module, Fts5VocabModule, JsonEachModule,
    JsonTreeModule, JsonbEachModule, JsonbTreeModule, RTreeModule,
};
use sqliters_syntax::{
    QualifiedName, TokenKind, dequote, is_empty_or_comment, split_first_statement, tokenize,
};
use sqliters_types::{
    DatabaseId, ErrorCode, Result, SqliteError, VTabConfigOption, VTabConflictMode,
    VTabConstraintOp, VTabHostContext, VTabIndexInfo, VTabRiskFlags, VTabUpdateOperation, Value,
    VirtualCursor, VirtualTable, VirtualTableModule,
};

use crate::db_set::DatabaseSet;
use crate::exec_ctx::{ExecContext, StmtTxTracker};
pub use crate::execution_context::catch_callback_panic;
use crate::schema::{ColumnSchema, TableSchema};

/// Alias for [`VTabDeclaredSchema`].
pub type DeclaredVTabSchema = VTabDeclaredSchema;

/// Key `(db_name, table_name)` identifying a connected virtual table instance.
pub type VTabInstanceKey = (String, String);

/// Declared virtual table schema produced by `VTabHostContext::declare_vtab`.
#[derive(Debug, Clone)]
pub struct VTabDeclaredSchema {
    pub table_schema: TableSchema,
    pub hidden_cols: Vec<bool>,
    pub config_risk_flags: Option<VTabRiskFlags>,
    pub constraint_support: bool,
    /// The module implements xFindFunction (FTS5's auxiliary functions).
    pub find_function: bool,
    /// `VTabConfigOption::NochangeUnread`.
    pub nochange_unread: bool,
    /// `SQLITE_VTAB_USES_ALL_SCHEMAS` (`VTable.bAllSchemas`).
    pub uses_all_schemas: bool,
    /// The text the constructor passed to `sqlite3_declare_vtab()` (read by the port of C's
    /// code generator, which builds its own Table object from it).
    pub declare_sql: String,
}

impl VTabDeclaredSchema {
    /// Returns true if column `col_idx` was declared with the `HIDDEN` keyword.
    #[inline]
    pub fn is_hidden(&self, col_idx: usize) -> bool {
        self.hidden_cols.get(col_idx).copied().unwrap_or(false)
    }

    /// Returns a clone of `table_schema` containing only non-hidden columns (for wildcard `*` expansion),
    /// alongside a mapping from visible column index to physical virtual table column index.
    pub fn visible_columns(&self) -> Vec<(usize, ColumnSchema)> {
        self.table_schema
            .columns
            .iter()
            .enumerate()
            .filter(|(idx, _)| !self.is_hidden(*idx))
            .map(|(idx, col)| (idx, col.clone()))
            .collect()
    }
}

/// Strips the first `HIDDEN` keyword token from a column's `type_name`, returning `(cleaned_type_name, is_hidden)`.
pub fn strip_hidden_from_type_name(type_name: &str) -> (String, bool) {
    let mut is_hidden = false;
    let mut kept = Vec::new();
    for word in type_name.split_whitespace() {
        if !is_hidden && word.eq_ignore_ascii_case("hidden") {
            is_hidden = true;
        } else {
            kept.push(word);
        }
    }
    (kept.join(" "), is_hidden)
}

/// Parses a `CREATE TABLE ...` declaration passed to `declare_vtab` using Lemon `parse.y`
/// (`sqliters_codegen::vtab::parse_declare_vtab_standalone`).
pub fn parse_declare_vtab_sql(
    table_name: &str,
    create_table_sql: &str,
) -> Result<(TableSchema, Vec<bool>)> {
    use sqliters_codegen::consts::*;
    use sqliters_syntax::ConflictAction;
    use sqliters_types::{Collation, TypeAffinity};

    let info = sqliters_codegen::vtab::parse_declare_vtab_standalone(create_table_sql)
        .map_err(|(_rc, msg)| SqliteError::new(ErrorCode::Error, msg))?;

    let mut hidden_cols = Vec::with_capacity(info.columns.len());
    let mut columns = Vec::with_capacity(info.columns.len());
    for col in info.columns {
        hidden_cols.push(col.is_hidden);
        let affinity = match col.affinity {
            SQLITE_AFF_INTEGER => TypeAffinity::Integer,
            SQLITE_AFF_TEXT => TypeAffinity::Text,
            SQLITE_AFF_BLOB => TypeAffinity::Blob,
            SQLITE_AFF_REAL => TypeAffinity::Real,
            _ => TypeAffinity::Numeric,
        };
        let (collation, custom_collation, collation_spelling) = match col.collation {
            Some(ref cname) if cname.eq_ignore_ascii_case("BINARY") => {
                (Collation::Binary, None, Some(cname.clone()))
            }
            Some(ref cname) if cname.eq_ignore_ascii_case("NOCASE") => {
                (Collation::NoCase, None, Some(cname.clone()))
            }
            Some(ref cname) if cname.eq_ignore_ascii_case("RTRIM") => {
                (Collation::RTrim, None, Some(cname.clone()))
            }
            Some(cname) => (Collation::Binary, Some(cname.clone()), Some(cname)),
            None => (Collation::Binary, None, None),
        };
        #[allow(non_upper_case_globals)]
        let not_null = match i32::from(col.not_null) {
            0 => None,
            OE_Rollback => Some(ConflictAction::Rollback),
            OE_Fail => Some(ConflictAction::Fail),
            OE_Ignore => Some(ConflictAction::Ignore),
            OE_Replace => Some(ConflictAction::Replace),
            _ => Some(ConflictAction::Abort),
        };
        columns.push(ColumnSchema {
            name: col.name,
            type_name: col.type_name,
            affinity,
            collation,
            custom_collation,
            collation_spelling,
            not_null,
            default_src: col.default_src,
            generated: None,
            is_primary_key: col.is_primary_key,
            is_unique: col.is_unique,
            pk_order: col.pk_order,
        });
    }
    let without_rowid_pk_cols = if info.without_rowid {
        let mut pk_pairs: Vec<(usize, usize)> = columns
            .iter()
            .enumerate()
            .filter(|(_, c)| c.pk_order > 0)
            .map(|(ci, c)| (c.pk_order, ci))
            .collect();
        pk_pairs.sort_unstable_by_key(|&(ord, _)| ord);
        pk_pairs
            .into_iter()
            .map(|(_, ci)| crate::schema::IndexedColSchema {
                col_idx: Some(ci),
                is_expr: false,
                name: columns[ci].name.clone(),
                sort_order: columns[ci].key_sort_order(false, false),
            })
            .collect()
    } else {
        Vec::new()
    };
    let tbl = TableSchema {
        schema_rowid: 0,
        name: table_name.to_owned(),
        root_pgno: 0,
        columns,
        rowid_alias_col: info.rowid_alias_col,
        rowid_pk_conflict: ConflictAction::Abort,
        autoincrement: info.autoincrement,
        without_rowid: info.without_rowid,
        without_rowid_pk_cols,
        without_rowid_extra_cols: Vec::new(),
        without_rowid_pk_conflict: ConflictAction::Abort,
        without_rowid_pk_autoindex_name: String::new(),
        strict: info.strict,
        foreign_keys: Vec::new(),
        raw_sql: create_table_sql.to_owned(),
        stat1: Default::default(),
        without_rowid_pk_stat1: None,
        imposter: 0,
    };
    Ok((tbl, hidden_cols))
}

/// Checkout state of a connected virtual table instance slot.
pub enum VTabInstanceState {
    Available(Box<dyn VirtualTable>),
    Busy,
}

impl std::fmt::Debug for VTabInstanceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Available(_) => f.write_str("Available(..)"),
            Self::Busy => f.write_str("Busy"),
        }
    }
}

/// Entry for a connected virtual table in [`VTabRegistry`].
#[derive(Debug)]
pub struct ConnectedVTabEntry {
    pub db_name: String,
    pub table_name: String,
    pub module_name: String,
    pub module_risk_flags: VTabRiskFlags,
    pub is_eponymous: bool,
    pub is_eponymous_only: bool,
    /// The module has no `xUpdate` (`VirtualTableModule::is_read_only`).
    pub is_read_only: bool,
    pub shadow_suffixes: Vec<String>,
    pub declared: Arc<VTabDeclaredSchema>,
    pub state: VTabInstanceState,
    pub in_tx: bool,
    /// Position in the order in which tables joined the current transaction (assigned when
    /// `in_tx` is set; meaningful only while it is). Transaction callbacks fan out in this
    /// order, as C SQLite walks `db->aVTrans`.
    pub tx_seq: u64,
    /// Identifies the instance within the registry (assigned by `insert_connected`), also
    /// after a schema clear has retired it in favour of a new instance of the same table.
    pub instance_id: u64,
    /// While the instance is checked out: the address of its box (see `restore_vtab`).
    pub busy_addr: usize,
    /// While a prepare has the instance checked out for a call that runs SQL (xBestIndex): what
    /// the generator asks of it when a nested statement names the table again
    /// (`has_scalar_overloads()`, `has_rename()`).
    pub busy_caps: Option<(bool, bool)>,
    /// Optional error message when `xBestIndex` is re-entered on this instance while checked out
    /// by an outer `best_index_lent` (e.g., FTS5 `ef6e3ba` recursive content table).
    pub busy_best_index_err: Option<&'static str>,
    /// Optional error returned when `xSavepoint`/`xRelease`/`xRollbackTo`/`xUpdate` re-enters
    /// this instance while checked out (e.g., `vec1` `vec1CheckRecursion`, trunk `8b7c885`/`9c1e089`).
    pub busy_reentrant_err: Option<SqliteError>,
    /// Optional stateless `xBestIndex` callback for when this instance is checked out.
    pub busy_best_index_fn: Option<
        fn(&mut VTabIndexInfo, &mut dyn sqliters_types::VTabIndexInfoCalls) -> Result<()>,
    >,
    /// What a `P4_VTAB` operand names the instance by (C: the VTable address, `vtab:%p`):
    /// the address of the module's table object, fixed for the instance's life and kept when
    /// a schema clear retires it, so a running statement still reaches it.
    pub p4_id: u64,
    /// The prepared statements whose programs use the instance (C: the `P4_VTAB` operands
    /// that lock the VTable), see `VTabRegistry::note_stmt_ref`.
    pub stmt_refs: u32,
    /// A retired instance whose schema reference is not dropped yet: DETACH has moved it to
    /// `db->pDisconnect`, and the next `sqlite3VtabUnlockList` unlocks it (see
    /// `VTabRegistry::retire_detached`).
    pub unlock_pending: bool,
}

impl ConnectedVTabEntry {
    #[inline]
    pub fn effective_risk_flags(&self) -> VTabRiskFlags {
        self.declared
            .config_risk_flags
            .unwrap_or(self.module_risk_flags)
    }
}

/// ASCII-case-insensitive name comparison that first tries the names as they are (the usual
/// case: the caller hands back the spelling the registry gave it).
#[inline(always)]
fn name_eq_ignore_case(a: &str, b: &str) -> bool {
    a == b || a.eq_ignore_ascii_case(b)
}

/// The heap address of a checked-out instance: it identifies the instance while its box is
/// out of the registry.
#[inline]
fn vt_box_addr(vt: &Box<dyn VirtualTable>) -> usize {
    std::ptr::from_ref::<dyn VirtualTable>(&**vt).cast::<()>() as usize
}

/// Up to this many distinct connected table names, [`VTabRegistry`] lookups scan the keys
/// instead of hashing the requested name.
const SMALL_REGISTRY_SCAN_LIMIT: usize = 4;

struct RegisteredModule {
    name: String,
    implementation: Arc<dyn VirtualTableModule>,
    automatic_pragma: bool,
}

/// A module's kept statement (`sqlite3_stmt` held by rtree, fts5, …) together with its
/// reusable VDBE machine and precomputed metadata so repeated executions avoid re-hashing,
/// `String` allocation, `Arc::clone`, and opcode scanning.
pub(crate) struct KeptModuleStmt {
    pub(crate) key: u64,
    pub(crate) program: Arc<sqliters_vdbe::vdbeaux::Program>,
    pub(crate) vm: Option<sqliters_vdbe::vdbe::Vdbe>,
    pub(crate) touches_temp: bool,
    pub(crate) write_dbs: Vec<DatabaseId>,
}

/// Per-connection registry of virtual table modules and connected virtual table instances.
pub struct VTabRegistry {
    modules: BTreeMap<String, RegisteredModule>,
    module_order: sqliters_codegen::trigger::CHash<()>,
    connected: HashMap<String, Vec<ConnectedVTabEntry>>,
    /// The kept statements of the modules' own SQL (C: statements a module prepares once and
    /// keeps, e.g. fts5's and rtree's), keyed by SQL string with their connection-state key
    /// ([`crate::cgen::nested_prepare_key`]) and reusable `Vdbe`.
    module_stmts: HashMap<String, KeptModuleStmt>,
    /// The machines of the blob handles modules closed, halted by the next call that has the
    /// connection ([`crate::module_blob`]).
    blob_garbage: crate::module_blob::BlobGarbage,
    fts5_aux: Arc<Fts5AuxRegistry>,
    /// the tokenizers of FTS3 (`Fts3HashWrapper`), shared by fts3, fts4, fts4aux, fts3tokenize
    fts3_tokenizers: Arc<sqliters_ext::Fts3TokenizerRegistry>,
    /// Recycled name buffer for [`Self::take_active_tx_vtabs`] (carries no state).
    tx_names_scratch: Vec<(u64, u64, String, String)>,
    /// Next [`ConnectedVTabEntry::tx_seq`] to hand out.
    next_tx_seq: u64,
    /// Instances whose schema was cleared (`sqlite3SchemaClear` -> `vtabDisconnectAll`) while
    /// they were checked out or part of the open transaction: no lookup by name finds them,
    /// they still take the callbacks of that transaction, and they are disconnected once
    /// released (`sqlite3VtabUnlock`).
    retired: Vec<ConnectedVTabEntry>,
    /// Last [`ConnectedVTabEntry::instance_id`] handed out.
    next_instance_id: u64,
    /// `db->pVtabCtx`: the virtual tables whose constructor (`xCreate`/`xConnect`) is running,
    /// as `(database, table)`.
    constructing: Vec<(String, String)>,
    /// The statement whose execution is running, by handle, or the program a prepare is
    /// building (see `note_stmt_ref`, `begin_program`).
    current_stmt: Option<u64>,
    /// Last program token handed out by `begin_program`.
    next_program_token: u64,
    /// The instances each prepared statement uses, by statement handle.
    stmt_instances: HashMap<u64, Vec<u64>>,
    pub trusted_schema: bool,
    pub defensive_mode: bool,
    /// The `SQLITE_WriteSchema` flag bit (see `DatabaseSet::writable_schema_flag`).
    pub writable_schema_flag: bool,
    pub internal_sql_depth: usize,
    /// `DBFLAG_Closing` (`sqliteInt.h:1979`, trunk 703c820): true during the second pass of
    /// `sqlite3_close()` so `xDisconnect` SQL cannot reconnect virtual tables.
    closing: bool,
    /// Recycled record buffer of the direct shadow-table writes (carries no state).
    pub shadow_scratch: Vec<u8>,
}

impl std::fmt::Debug for VTabRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VTabRegistry")
            .field("module_count", &self.modules.len())
            .field("connected", &self.connected)
            .field("trusted_schema", &self.trusted_schema)
            .field("defensive_mode", &self.defensive_mode)
            .field("internal_sql_depth", &self.internal_sql_depth)
            .finish()
    }
}

impl VTabRegistry {
    /// Looks up a kept module statement matching `key`, taking its reusable `Vdbe` (or
    /// constructing a fresh one if currently checked out) together with precomputed metadata.
    pub(crate) fn take_kept_module_stmt(
        &mut self,
        sql: &str,
        key: u64,
    ) -> Option<(sqliters_vdbe::vdbe::Vdbe, bool, bool, Vec<DatabaseId>)> {
        let entry = self.module_stmts.get_mut(sql)?;
        if entry.key != key {
            return None;
        }
        let vm = match entry.vm.take() {
            Some(vm) => vm,
            None => sqliters_vdbe::vdbe::Vdbe::new(Arc::clone(&entry.program)),
        };
        let uses_stmt_journal = entry.program.uses_stmt_journal;
        let touches_temp = entry.touches_temp;
        let write_dbs = if uses_stmt_journal {
            entry.write_dbs.clone()
        } else {
            Vec::new()
        };
        Some((vm, touches_temp, uses_stmt_journal, write_dbs))
    }

    /// Forgets the kept statement of module SQL `sql`.
    pub(crate) fn forget_module_program(&mut self, sql: &str) {
        self.module_stmts.remove(sql);
    }

    /// Keeps the compiled program of module SQL `sql`, precomputing temp/write-db metadata.
    pub(crate) fn keep_module_program(
        &mut self,
        sql: &str,
        key: u64,
        program: Arc<sqliters_vdbe::vdbeaux::Program>,
    ) -> (bool, bool, Vec<DatabaseId>) {
        if self.module_stmts.len() >= 256 && !self.module_stmts.contains_key(sql) {
            self.module_stmts.clear();
        }
        let touches_temp = program.a_op.iter().any(|op| {
            op.opcode == sqliters_vdbe::opcodes::OP_Transaction && op.p1 == 1
        });
        let write_dbs = if program.uses_stmt_journal {
            let mut dbs: Vec<DatabaseId> = program
                .a_op
                .iter()
                .filter(|op| op.opcode == sqliters_vdbe::opcodes::OP_Transaction && op.p2 != 0)
                .map(|op| DatabaseId(op.p1 as usize))
                .collect();
            dbs.dedup();
            dbs
        } else {
            Vec::new()
        };
        let uses_stmt_journal = program.uses_stmt_journal;
        let ret_write_dbs = write_dbs.clone();
        if let Some(entry) = self.module_stmts.get_mut(sql) {
            entry.key = key;
            entry.program = program;
            entry.vm = None;
            entry.touches_temp = touches_temp;
            entry.write_dbs = write_dbs;
        } else {
            self.module_stmts.insert(
                sql.to_owned(),
                KeptModuleStmt {
                    key,
                    program,
                    vm: None,
                    touches_temp,
                    write_dbs,
                },
            );
        }
        (touches_temp, uses_stmt_journal, ret_write_dbs)
    }

    /// Fast lock-free check for whether any closed blob handles await halting.
    #[inline(always)]
    pub(crate) fn has_blob_garbage(&self) -> bool {
        self.blob_garbage.0.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The kept machine of module statement `sql` (returned without allocating a `String`).
    pub(crate) fn blob_garbage(&self) -> crate::module_blob::BlobGarbage {
        Arc::clone(&self.blob_garbage)
    }

    pub(crate) fn put_module_vm(&mut self, sql: &str, vm: sqliters_vdbe::vdbe::Vdbe) {
        if let Some(entry) = self.module_stmts.get_mut(sql) {
            entry.vm = Some(vm);
        }
    }
}

impl Default for VTabRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl VTabRegistry {
    /// Registers the virtual tables from SQLite's built-in extension initializers.
    pub fn new() -> Self {
        let fts5_aux = Arc::new(Fts5AuxRegistry::new());
        let fts3_tokenizers = Arc::new(sqliters_ext::Fts3TokenizerRegistry::new());
        let mut reg = Self {
            modules: BTreeMap::new(),
            module_order: Default::default(),
            connected: HashMap::new(),
            module_stmts: HashMap::new(),
            blob_garbage: crate::module_blob::new_blob_garbage(),
            fts5_aux: Arc::clone(&fts5_aux),
            fts3_tokenizers: Arc::clone(&fts3_tokenizers),
            tx_names_scratch: Vec::new(),
            next_tx_seq: 0,
            retired: Vec::new(),
            next_instance_id: 0,
            constructing: Vec::new(),
            current_stmt: None,
            next_program_token: 0,
            stmt_instances: HashMap::new(),
            trusted_schema: true,
            defensive_mode: false,
            writable_schema_flag: false,
            internal_sql_depth: 0,
            closing: false,
            shadow_scratch: Vec::new(),
        };
        if sqliters_types::fts3_enabled() {
            // sqlite3BuiltinExtensions: sqlite3Fts3Init comes before sqlite3Fts5Init
            let (fts3, fts4) = sqliters_ext::Fts3Module::pair_with(Arc::clone(&fts3_tokenizers));
            reg.register_module(Arc::new(fts3));
            reg.register_module(Arc::new(fts4));
            reg.register_module(Arc::new(sqliters_ext::Fts4AuxModule::new(Arc::clone(&fts3_tokenizers))));
            // sqlite3Fts3Init: fts4term (SQLITE_TEST) comes first, fts3tokenize before fts4aux
            reg.register_module(Arc::new(sqliters_ext::Fts3TokModule::new(Arc::clone(&fts3_tokenizers))));
            reg.register_module(Arc::new(sqliters_ext::Fts4TermModule::new(Arc::clone(&fts3_tokenizers))));
        }
        // sqlite3BuiltinExtensions (main.c:50): sqlite3Fts5Init (SQLITE_ENABLE_FTS5), then
        // sqlite3RtreeInit (SQLITE_ENABLE_RTREE)
        if sqliters_types::fts5_enabled() {
            reg.register_module(Arc::new(Fts5Module::new(Arc::clone(&fts5_aux))));
            reg.register_module(Arc::new(Fts5VocabModule::new(fts5_aux)));
        }
        if sqliters_types::rtree_enabled() {
            reg.register_module(Arc::new(RTreeModule::new_f32()));
            reg.register_module(Arc::new(RTreeModule::new_i32()));
            // sqlite3_geopoly_init() runs last in sqlite3RtreeInit (rtree.c:4436)
            #[cfg(feature = "geopoly-code")]
            if sqliters_types::geopoly_enabled() {
                reg.register_module(Arc::new(sqliters_ext::rtree::geopoly::GeopolyModule));
            }
        }
        // sqlite3BuiltinExtensions: sqlite3DbpageRegister (SQLITE_ENABLE_DBPAGE_VTAB), then
        // sqlite3DbstatRegister
        if crate::dbpage::dbpage_vtab_enabled() {
            reg.register_module(Arc::new(crate::dbpage::DbpageModule));
        }
        if sqliters_types::dbstat_vtab_enabled() {
            reg.register_module(Arc::new(DbStatModule));
        }
        // main.c:58: sqlite3StmtVtabInit (SQLITE_ENABLE_STMTVTAB)
        if sqliters_types::stmtvtab_enabled() {
            reg.register_module(Arc::new(crate::stmt_vtab::StmtVtabModule));
        }
        // ext/misc/memstat.c:412: sqlite3MemstatVtabInit (SQLITE_ENABLE_MEMSTATVTAB)
        #[cfg(feature = "memstatvtab")]
        {
            reg.register_module(Arc::new(crate::memstat_vtab::MemstatVtabModule::new(
                "sqlite_memstat",
            )));
            reg.register_module(Arc::new(crate::memstat_vtab::MemstatVtabModule::new(
                "memstat",
            )));
        }
        // vdbevtab.c:469: sqlite3VdbeBytecodeVtabInit (SQLITE_ENABLE_BYTECODE_VTAB)
        if sqliters_types::bytecode_vtab_enabled() {
            reg.register_module(Arc::new(crate::bytecode_vtab::BytecodeVtabModule::bytecode()));
            reg.register_module(Arc::new(crate::bytecode_vtab::BytecodeVtabModule::tables_used()));
        }
        reg
    }

    /// The tokenizer registry of the connection's FTS3 modules.
    #[inline]
    pub fn fts3_tokenizer_registry(&self) -> Arc<sqliters_ext::Fts3TokenizerRegistry> {
        Arc::clone(&self.fts3_tokenizers)
    }

    /// Returns the connection-scoped FTS5 auxiliary function registry (`bm25`, `highlight`, `snippet`).
    #[inline]
    pub fn fts5_aux_registry(&self) -> Arc<Fts5AuxRegistry> {
        Arc::clone(&self.fts5_aux)
    }

    /// `hash.c:266`, `vtab.c:68` (trunk `195a22d`): whether `db->aModule` can accept `name`
    /// under `SQLITE_TESTCTRL_MXHASH`.
    pub(crate) fn can_insert_module(&self, name: &str) -> bool {
        self.modules.contains_key(&name.to_ascii_lowercase())
            || self.modules.len() < sqliters_types::mx_hash() as usize
    }

    /// Registers a virtual table module on the connection.
    pub fn register_module(&mut self, module: Arc<dyn VirtualTableModule>) {
        let name = module.name().to_owned();
        self.register_module_named(name, module, false);
    }

    fn register_module_named(
        &mut self,
        name: String,
        module: Arc<dyn VirtualTableModule>,
        automatic_pragma: bool,
    ) {
        self.module_order.insert(&name, ());
        self.modules.insert(name.to_ascii_lowercase(), RegisteredModule {
            name,
            implementation: module,
            automatic_pragma,
        });
    }

    /// Unregisters a virtual table module by name (`sqlite3_create_module_v2` with `pModule == NULL`).
    pub fn unregister_module(&mut self, name: &str) -> bool {
        self.module_order.remove(name);
        self.modules.remove(&name.to_ascii_lowercase()).is_some()
    }

    /// The eponymous module that sqlite3LocateTable can register by name.
    pub(crate) fn lazy_module(name: &str) -> Option<(String, Arc<dyn VirtualTableModule>)> {
        if !sqliters_types::omit::has_virtual_table() {
            return None;
        }
        let module: Arc<dyn VirtualTableModule> = match name.to_ascii_lowercase().as_str() {
            "json_each" if sqliters_types::omit::has_json() => Arc::new(JsonEachModule),
            "json_tree" if sqliters_types::omit::has_json() => Arc::new(JsonTreeModule),
            "jsonb_each" if sqliters_types::omit::has_json() => Arc::new(JsonbEachModule),
            "jsonb_tree" if sqliters_types::omit::has_json() => Arc::new(JsonbTreeModule),
            // build.c:452: sqlite3CarrayRegister() when "carray" is looked up as a table
            #[cfg(feature = "carray-code")]
            "carray" if sqliters_types::carray_enabled() => Arc::new(sqliters_ext::CarrayModule),
            _ => {
                let pragma = PragmaVTabModule::try_for_module_name(name)?;
                return Some((name.to_owned(), Arc::new(pragma)));
            }
        };
        Some((module.name().to_owned(), module))
    }

    /// sqlite3LocateTable may register a built-in eponymous module on first resolution.
    pub fn get_or_register_module(&mut self, name: &str) -> Option<Arc<dyn VirtualTableModule>> {
        if let Some(module) = self.get_module(name) {
            return Some(module);
        }
        let (name, module) = Self::lazy_module(name)?;
        let automatic_pragma = name.get(..7).is_some_and(|prefix| prefix.eq_ignore_ascii_case("pragma_"));
        self.register_module_named(name, Arc::clone(&module), automatic_pragma);
        Some(module)
    }

    pub(crate) fn module_names_in_hash_order(&self) -> Vec<String> {
        self.module_order.keys().iter()
            .filter_map(|key| self.registered_module_name(key).map(str::to_owned))
            .collect()
    }

    /// The name module `name` was registered with (`Module.zName`), if it is registered.
    pub fn registered_module_name(&self, name: &str) -> Option<&str> {
        self.modules.get(&name.to_ascii_lowercase()).map(|module| module.name.as_str())
    }

    /// Looks up an already-registered module without lazy `pragma_*` registration.
    /// `DBFLAG_Closing` (`main.c:1313`, `vtab.c:581`, trunk 703c820).
    #[inline]
    pub fn set_closing(&mut self, closing: bool) {
        self.closing = closing;
    }

    #[inline]
    pub const fn is_closing(&self) -> bool {
        self.closing
    }

    /// `vtabCallConstructor` (vtab.c:581, 741; trunk 703c820): refuse connecting new virtual
    /// tables while the connection is closing, and guard against recursive construction.
    pub(crate) fn begin_construct(&mut self, db: &str, table: &str) -> Result<()> {
        if self.closing {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "database connection is closing",
            ));
        }
        if self.constructing.iter().any(|(d, t)| d.eq_ignore_ascii_case(db) && t.eq_ignore_ascii_case(table)) {
            return Err(SqliteError::new(
                ErrorCode::Locked,
                format!("vtable constructor called recursively: {table}"),
            ));
        }
        self.constructing.push((db.to_owned(), table.to_owned()));
        Ok(())
    }

    /// Leaves `db->pVtabCtx` (`db->pVtabCtx = sCtx.pPrior`).
    pub(crate) fn end_construct(&mut self) {
        self.constructing.pop();
    }

    #[inline]
    pub(crate) fn is_constructing(&self) -> bool {
        !self.constructing.is_empty()
    }

    pub fn get_module(&self, name: &str) -> Option<Arc<dyn VirtualTableModule>> {
        if !name.bytes().any(|b| b.is_ascii_uppercase()) {
            return self.modules.get(name).map(|module| Arc::clone(&module.implementation));
        }
        let key = name.to_ascii_lowercase();
        self.modules.get(&key).map(|module| Arc::clone(&module.implementation))
    }

    pub(crate) fn has_automatic_pragma_module(&self, name: &str) -> bool {
        self.modules.get(&name.to_ascii_lowercase())
            .is_some_and(|module| module.automatic_pragma)
    }

    #[inline]
    fn get_bucket(&self, table_name: &str) -> Option<&Vec<ConnectedVTabEntry>> {
        if self.connected.is_empty() {
            return None;
        }
        // Keys are ASCII-lowercased table names: with only a few connected tables, comparing
        // them directly is cheaper than case-folding and hashing the name on every lookup.
        if self.connected.len() <= SMALL_REGISTRY_SCAN_LIMIT {
            return self
                .connected
                .iter()
                .find(|(key, _)| name_eq_ignore_case(key, table_name))
                .map(|(_, bucket)| bucket);
        }
        if !table_name.bytes().any(|b| b.is_ascii_uppercase()) {
            self.connected.get(table_name)
        } else {
            let key = table_name.to_ascii_lowercase();
            self.connected.get(key.as_str())
        }
    }

    #[inline]
    fn get_bucket_mut(&mut self, table_name: &str) -> Option<&mut Vec<ConnectedVTabEntry>> {
        if self.connected.is_empty() {
            return None;
        }
        if self.connected.len() <= SMALL_REGISTRY_SCAN_LIMIT {
            return self
                .connected
                .iter_mut()
                .find(|(key, _)| name_eq_ignore_case(key, table_name))
                .map(|(_, bucket)| bucket);
        }
        if !table_name.bytes().any(|b| b.is_ascii_uppercase()) {
            self.connected.get_mut(table_name)
        } else {
            let key = table_name.to_ascii_lowercase();
            self.connected.get_mut(key.as_str())
        }
    }

    /// The entry the port of C's code generator named by its address (`P4_VTAB` operand id,
    /// see `cgen.rs` `vtab_connect`), else the first connected table of that name.
    pub fn get_connected_by_id(&self, table_name: &str, id: u64) -> Option<&ConnectedVTabEntry> {
        let bucket = self.get_bucket(table_name);
        bucket
            .and_then(|b| b.iter().find(|e| e.p4_id == id))
            .or_else(|| self.retired.iter().find(|e| e.p4_id == id))
            .or_else(|| bucket?.iter().find(|e| name_eq_ignore_case(&e.table_name, table_name)))
    }

    /// Resolves `(db_name, table_name)` for a connected virtual table given its `p4_id`
    /// (used by nested prepares that inherit an already-connected schema from `lend_schema_out`).
    pub fn find_name_by_p4_id(&self, id: u64) -> Option<(String, String)> {
        self.connected
            .values()
            .flatten()
            .find(|e| e.p4_id == id)
            .map(|e| (e.db_name.clone(), e.table_name.clone()))
    }

    /// [`Self::checkout_vtab_instance`] of the instance a `P4_VTAB` operand names (a retired
    /// one included), else of the current table of that name.
    pub fn checkout_vtab_by_p4(
        &mut self,
        db_name: &str,
        table_name: &str,
        id: u64,
    ) -> Result<Box<dyn VirtualTable>> {
        if let Some(instance) = self
            .retired
            .iter()
            .find(|e| e.p4_id == id)
            .map(|e| e.instance_id)
        {
            return self.checkout_vtab_by_id(instance, table_name);
        }
        self.checkout_vtab_instance(db_name, table_name)
    }

    /// Returns a reference to a connected virtual table entry if present.
    #[inline]
    pub fn get_connected(&self, db_name: &str, table_name: &str) -> Option<&ConnectedVTabEntry> {
        self.get_bucket(table_name)?
            .iter()
            .find(|e| name_eq_ignore_case(&e.db_name, db_name))
    }

    /// The connected eponymous table `table_name` of any database (the core connects an
    /// eponymous table under the schema a statement names, `temp.pragma_table_info(...)`; C
    /// keeps one eponymous table per module, in main).
    pub fn get_connected_eponymous(&self, table_name: &str) -> Option<&ConnectedVTabEntry> {
        self.get_bucket(table_name)?.iter().find(|e| e.is_eponymous)
    }

    /// Returns a mutable reference to a connected virtual table entry if present.
    #[inline]
    pub fn get_connected_mut(
        &mut self,
        db_name: &str,
        table_name: &str,
    ) -> Option<&mut ConnectedVTabEntry> {
        self.get_bucket_mut(table_name)?
            .iter_mut()
            .find(|e| name_eq_ignore_case(&e.db_name, db_name))
    }

    /// Inserts a newly created or connected virtual table entry.
    /// Returns the instance's [`ConnectedVTabEntry::instance_id`]: a new one, or the one an
    /// entry put back after a rename keeps.
    pub fn insert_connected(&mut self, mut entry: ConnectedVTabEntry) -> u64 {
        if entry.instance_id == 0 {
            self.next_instance_id += 1;
            entry.instance_id = self.next_instance_id;
            entry.p4_id = match &entry.state {
                VTabInstanceState::Available(vt) if std::mem::size_of_val(&**vt) > 0 => {
                    vt_box_addr(vt) as u64
                }
                // (a module's table object can have size zero: its address names nothing)
                _ => 0xF000_0000_0000_0000 | entry.instance_id,
            };
            entry.stmt_refs = 0;
        }
        let id = entry.instance_id;
        let key = entry.table_name.to_ascii_lowercase();
        let bucket = self.connected.entry(key).or_default();
        let replaced = match bucket
            .iter_mut()
            .find(|e| e.db_name.eq_ignore_ascii_case(&entry.db_name))
        {
            Some(slot) => Some(std::mem::replace(slot, entry)),
            None => {
                bucket.push(entry);
                None
            }
        };
        // A table has one VTable per connection (sqlite3VtabCallConnect connects only when
        // sqlite3GetVTable finds none): an instance still registered under the name belongs
        // to a Table object that is gone, whose VTable C has moved to `db->pDisconnect`. It
        // is disconnected like a retired one, once nothing holds it.
        if let Some(old) = replaced.filter(|old| old.instance_id != id) {
            self.retired.push(ConnectedVTabEntry { unlock_pending: false, ..old });
            self.reap_retired();
        }
        id
    }

    /// Removes and returns a connected virtual table entry.
    pub fn remove_connected(
        &mut self,
        db_name: &str,
        table_name: &str,
    ) -> Option<ConnectedVTabEntry> {
        let key = table_name.to_ascii_lowercase();
        let bucket = self.connected.get_mut(&key)?;
        let pos = bucket
            .iter()
            .position(|e| e.db_name.eq_ignore_ascii_case(db_name))?;
        let removed = bucket.swap_remove(pos);
        if bucket.is_empty() {
            self.connected.remove(&key);
        }
        Some(removed)
    }

    /// Renames a connected virtual table entry from `old_name` to `new_name` in `db_name`.
    pub fn rename_connected(&mut self, db_name: &str, old_name: &str, new_name: &str) {
        if let Some(mut entry) = self.remove_connected(db_name, old_name) {
            entry.table_name = new_name.to_owned();
            let decl = Arc::make_mut(&mut entry.declared);
            decl.table_schema.name = new_name.to_owned();
            // C reconnects the table after a rename and the module declares its schema
            // again: a hidden column named after the table (FTS5: `ft MATCH ...`) carries the
            // new name from then on.
            let mut renamed_hidden = false;
            for (i, col) in decl.table_schema.columns.iter_mut().enumerate() {
                if decl.hidden_cols.get(i).copied().unwrap_or(false)
                    && col.name.eq_ignore_ascii_case(old_name)
                {
                    col.name = new_name.to_owned();
                    renamed_hidden = true;
                }
            }
            // The text the port of C's code generator builds its Table object from: the
            // hidden column `"<old>" HIDDEN` the module declared is `"<new>" HIDDEN` now.
            if renamed_hidden {
                let quote = |n: &str| format!("\"{}\" HIDDEN", n.replace('"', "\"\""));
                let (from, to) = (quote(old_name).to_ascii_lowercase(), quote(new_name));
                if let Some(pos) = decl.declare_sql.to_ascii_lowercase().find(&from) {
                    decl.declare_sql.replace_range(pos..pos + from.len(), &to);
                }
            }
            self.insert_connected(entry);
        }
    }

    /// `sqlite3SchemaClear` of the databases named in `db_names` (every database when
    /// `None`): `sqlite3VtabClear` -> `vtabDisconnectAll` takes each table's VTable off the
    /// Table object and puts it on `db->pDisconnect`, so the next statement that uses the
    /// table connects it anew. `sqlite3VtabUnlockList` drops the schema's reference before
    /// anything else happens (at the end of `sqlite3ResetAllSchemasOfConnection`, or in the
    /// `sqlite3Prepare` with which the schema is read again); the instance is disconnected
    /// then, or once the statements and the transaction that hold it let it go (see
    /// `reap_retired`). An eponymous table belongs to its module (`Module.pEpoTab`), not to
    /// a schema, and stays.
    pub fn retire_schemas(&mut self, db_names: Option<&[String]>) {
        if self.connected.is_empty() {
            self.unlock_pending();
            return;
        }
        let in_scope = |db: &str| {
            db_names.is_none_or(|names| names.iter().any(|n| n.eq_ignore_ascii_case(db)))
        };
        let mut removed = Vec::new();
        self.connected.retain(|_, bucket| {
            let mut i = 0;
            while i < bucket.len() {
                if !bucket[i].is_eponymous && in_scope(&bucket[i].db_name) {
                    removed.push(bucket.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            !bucket.is_empty()
        });
        self.retired.extend(removed);
        // (the schema is read again, or ResetAll ends, with sqlite3VtabUnlockList: the
        // instances a DETACH left on `db->pDisconnect` are unlocked too)
        for entry in &mut self.retired {
            entry.unlock_pending = false;
        }
        self.reap_retired();
    }

    /// DETACH of database `db_name` (`detachFunc`: sqlite3BtreeClose frees the schema, whose
    /// sqlite3SchemaClear puts its VTables on `db->pDisconnect`): the instances retire with
    /// their schema reference held until the next [`Self::unlock_pending`] (the next
    /// statement prepared, or prepared again after the DETACH expired it; the close of the
    /// connection). An eponymous table belongs to its module and stays.
    pub fn retire_detached(&mut self, db_name: &str) {
        let mut removed = Vec::new();
        self.connected.retain(|_, bucket| {
            let mut i = 0;
            while i < bucket.len() {
                if !bucket[i].is_eponymous && bucket[i].db_name.eq_ignore_ascii_case(db_name) {
                    let mut entry = bucket.swap_remove(i);
                    entry.unlock_pending = true;
                    removed.push(entry);
                } else {
                    i += 1;
                }
            }
            !bucket.is_empty()
        });
        self.retired.extend(removed);
    }

    /// `sqlite3VtabUnlockList` (sqlite3Prepare): the schema references a DETACH left are
    /// dropped, and the instances nothing else holds are disconnected.
    pub fn unlock_pending(&mut self) {
        if self.retired.iter().any(|e| e.unlock_pending) {
            for entry in &mut self.retired {
                entry.unlock_pending = false;
            }
            self.reap_retired();
        }
    }

    /// Clears `unlock_pending` on retired entries and returns all retired entries that are now
    /// ready to be disconnected with host context (`sqlite3VtabUnlockList`, trunk d574594).
    pub fn take_unlocked_for_disconnect(&mut self) -> Vec<ConnectedVTabEntry> {
        for entry in &mut self.retired {
            entry.unlock_pending = false;
        }
        self.take_reapable_retired()
    }

    /// Extracts all retired entries that nothing holds (`stmt_refs == 0 && !unlock_pending &&
    /// !in_tx && Available`) so the caller can invoke `disconnect_ctx` with a live connection.
    pub fn take_reapable_retired(&mut self) -> Vec<ConnectedVTabEntry> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.retired.len() {
            let e = &self.retired[i];
            if e.stmt_refs == 0
                && !e.unlock_pending
                && !e.in_tx
                && matches!(e.state, VTabInstanceState::Available(_))
            {
                out.push(self.retired.swap_remove(i));
            } else {
                i += 1;
            }
        }
        out
    }

    /// `disconnectAllVtab` phase 1 (main.c:1248-1260, vtab.c:278-293; trunk d574594):
    /// moves all non-eponymous connected virtual tables to `retired` (like `db->pDisconnect`)
    /// without invoking `xDisconnect` yet, so the schema walk finishes before any `xDisconnect`
    /// callback can run SQL that mutates the schema.
    pub fn retire_all_non_eponymous_for_close(&mut self) {
        let mut removed = Vec::new();
        self.connected.retain(|_, bucket| {
            let mut i = 0;
            while i < bucket.len() {
                if !bucket[i].is_eponymous {
                    let mut entry = bucket.swap_remove(i);
                    entry.unlock_pending = false;
                    removed.push(entry);
                } else {
                    i += 1;
                }
            }
            !bucket.is_empty()
        });
        self.retired.extend(removed);
        for entry in &mut self.retired {
            entry.unlock_pending = false;
        }
    }

    /// `disconnectAllVtab` phase 2 (main.c:1261-1270; trunk d574594):
    /// takes all eponymous virtual tables after non-eponymous `xDisconnect` callbacks have run.
    pub fn take_all_eponymous_for_close(&mut self) -> Vec<ConnectedVTabEntry> {
        let mut removed = Vec::new();
        self.connected.retain(|_, bucket| {
            let mut i = 0;
            while i < bucket.len() {
                if bucket[i].is_eponymous {
                    removed.push(bucket.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            !bucket.is_empty()
        });
        removed
    }

    /// Retires non-eponymous tables in `db_names` (`None` = all schemas), deferring `xDisconnect`
    /// by keeping `unlock_pending = true` when `defer_disconnect` is true (build.c:696; trunk 416d42e).
    pub fn retire_schemas_with_defer(&mut self, db_names: Option<&[String]>, defer_disconnect: bool) {
        if !self.connected.is_empty() {
            let in_scope = |db: &str| {
                db_names.is_none_or(|names| names.iter().any(|n| n.eq_ignore_ascii_case(db)))
            };
            let mut removed = Vec::new();
            self.connected.retain(|_, bucket| {
                let mut i = 0;
                while i < bucket.len() {
                    if !bucket[i].is_eponymous && in_scope(&bucket[i].db_name) {
                        let mut entry = bucket.swap_remove(i);
                        entry.unlock_pending = defer_disconnect;
                        removed.push(entry);
                    } else {
                        i += 1;
                    }
                }
                !bucket.is_empty()
            });
            self.retired.extend(removed);
        }
        if !defer_disconnect {
            for entry in &mut self.retired {
                entry.unlock_pending = false;
            }
        }
    }

    /// The entry of instance `id`, current or retired.
    fn entry_by_id_mut(&mut self, id: u64) -> Option<&mut ConnectedVTabEntry> {
        if let Some(pos) = self.retired.iter().position(|e| e.instance_id == id) {
            return self.retired.get_mut(pos);
        }
        self.connected
            .values_mut()
            .flatten()
            .find(|e| e.instance_id == id)
    }

    /// [`Self::checkout_vtab_instance`] of instance `id` (a transaction callback).
    pub fn checkout_vtab_by_id(
        &mut self,
        id: u64,
        table_name: &str,
    ) -> Result<Box<dyn VirtualTable>> {
        let entry = self.entry_by_id_mut(id).ok_or_else(|| {
            SqliteError::new(ErrorCode::Error, format!("no such table: {table_name}"))
        })?;
        let prev = std::mem::replace(&mut entry.state, VTabInstanceState::Busy);
        match prev {
            VTabInstanceState::Available(vt) => {
                entry.busy_addr = vt_box_addr(&vt);
                entry.busy_caps = Some((vt.has_scalar_overloads(), vt.has_rename()));
                entry.busy_reentrant_err = vt.reentrant_error();
                entry.busy_best_index_fn = vt.reentrant_best_index_fn();
                Ok(vt)
            }
            VTabInstanceState::Busy => Err(entry.busy_reentrant_err.clone().unwrap_or_else(|| {
                SqliteError::new(
                    ErrorCode::Locked,
                    format!("virtual table \"{table_name}\" is locked"),
                )
            })),
        }
    }

    /// Puts instance `id` back after [`Self::checkout_vtab_by_id`].
    pub fn restore_vtab_by_id(&mut self, id: u64, vt: Box<dyn VirtualTable>) {
        if let Some(entry) = self.entry_by_id_mut(id) {
            entry.state = VTabInstanceState::Available(vt);
            entry.busy_caps = None;
            entry.busy_reentrant_err = None;
            entry.busy_best_index_fn = None;
        }
        self.reap_retired();
    }

    /// Instance `id` leaves the transaction (xCommit / xRollback done: `callFinaliser`
    /// unlocks the VTable `db->aVTrans` held).
    pub fn leave_tx_by_id(&mut self, id: u64) {
        if let Some(entry) = self.entry_by_id_mut(id) {
            entry.in_tx = false;
        }
        self.reap_retired();
    }

    /// `sqlite3VtabUnlock` reaching zero: a retired instance that neither its schema (see
    /// `unlock_pending`), a prepared statement, the open transaction nor a running callback
    /// holds is disconnected.
    fn reap_retired(&mut self) {
        if self.retired.is_empty() {
            return;
        }
        let mut i = 0;
        while i < self.retired.len() {
            let e = &self.retired[i];
            if e.stmt_refs == 0
                && !e.unlock_pending
                && !e.in_tx
                && matches!(e.state, VTabInstanceState::Available(_))
            {
                let mut entry = self.retired.swap_remove(i);
                if let VTabInstanceState::Available(ref mut vt) = entry.state {
                    let _ = vt.disconnect();
                }
            } else {
                i += 1;
            }
        }
    }

    /// The statement with handle `handle` (or none) runs from now on; returns the previous one.
    pub fn enter_stmt(&mut self, handle: Option<u64>) -> Option<u64> {
        std::mem::replace(&mut self.current_stmt, handle)
    }

    /// A prepare starts building a program: the instances it connects or finds are noted
    /// for a token until the program belongs to a statement (`adopt_program`) or is thrown
    /// away (`release_stmt` of the token). Returns the token and the previous statement.
    pub fn begin_program(&mut self) -> (u64, Option<u64>) {
        self.next_program_token += 1;
        let token = (1 << 63) | self.next_program_token;
        (token, self.enter_stmt(Some(token)))
    }

    /// The program built under `token` becomes statement `handle`'s (sqlite3Reprepare:
    /// `sqlite3VdbeSwap` and the finalization of the old program, whose VTables are unlocked
    /// after the new program has connected its own).
    pub fn adopt_program(&mut self, token: u64, handle: u64) {
        let new = self.stmt_instances.remove(&token).unwrap_or_default();
        let old = if new.is_empty() {
            self.stmt_instances.remove(&handle)
        } else {
            self.stmt_instances.insert(handle, new)
        };
        if let Some(old) = old {
            for id in old {
                if let Some(e) = self.entry_by_id_mut(id) {
                    e.stmt_refs = e.stmt_refs.saturating_sub(1);
                }
            }
            self.reap_retired();
        }
    }

    /// The running statement uses instance `id` (C: its program holds the VTable through a
    /// `P4_VTAB` operand). A statement prepared again for a table connected anew uses the new
    /// instance in place of the old one, which it releases after the new one is connected
    /// (sqlite3Reprepare frees the old program once the new one is built).
    pub fn note_stmt_ref(&mut self, id: u64) {
        let Some(handle) = self.current_stmt else {
            return;
        };
        if self.stmt_instances.get(&handle).is_some_and(|v| v.contains(&id)) {
            return;
        }
        let Some((db, table)) = self
            .entry_by_id_mut(id)
            .map(|e| {
                e.stmt_refs += 1;
                (e.db_name.clone(), e.table_name.clone())
            })
        else {
            return;
        };
        // The instances of the same table that the statement used before (only one: the
        // program it was prepared to before the table was connected anew).
        let held = self.stmt_instances.entry(handle).or_default().clone();
        let released: Vec<u64> = held
            .into_iter()
            .filter(|&other| {
                self.retired
                    .iter()
                    .chain(self.connected.values().flatten())
                    .find(|e| e.instance_id == other)
                    .is_some_and(|e| {
                        name_eq_ignore_case(&e.table_name, &table)
                            && name_eq_ignore_case(&e.db_name, &db)
                    })
            })
            .collect();
        let held = self.stmt_instances.entry(handle).or_default();
        held.retain(|o| !released.contains(o));
        held.push(id);
        if !released.is_empty() {
            for other in released {
                if let Some(e) = self.entry_by_id_mut(other) {
                    e.stmt_refs = e.stmt_refs.saturating_sub(1);
                }
            }
            self.reap_retired();
        }
    }

    /// [`Self::note_stmt_ref`] of the instance a `P4_VTAB` operand names.
    pub fn note_stmt_ref_p4(&mut self, p4_id: u64) {
        let id = self
            .connected
            .values()
            .flatten()
            .chain(self.retired.iter())
            .find(|e| e.p4_id == p4_id)
            .map(|e| e.instance_id);
        if let Some(id) = id {
            self.note_stmt_ref(id);
        }
    }

    /// The statement with handle `handle` is finalized: its program's VTables are unlocked.
    pub fn release_stmt(&mut self, handle: u64) {
        let Some(held) = self.stmt_instances.remove(&handle) else {
            return;
        };
        for id in held {
            if let Some(e) = self.entry_by_id_mut(id) {
                e.stmt_refs = e.stmt_refs.saturating_sub(1);
            }
        }
        self.reap_retired();
    }

    /// `(instance_id, db_name, table_name)` of the tables in the current transaction, retired
    /// ones included, in the order in which they joined it.
    pub fn active_tx_instances(&self) -> Vec<(u64, String, String)> {
        let mut active: Vec<&ConnectedVTabEntry> = self
            .connected
            .values()
            .flatten()
            .chain(self.retired.iter())
            .filter(|e| e.in_tx)
            .collect();
        active.sort_unstable_by_key(|e| e.tx_seq);
        active
            .into_iter()
            .map(|e| (e.instance_id, e.db_name.clone(), e.table_name.clone()))
            .collect()
    }

    /// Disconnects all connected virtual tables across all schemas (`sqlite3_close`).
    pub fn disconnect_all(&mut self) {
        let drained: Vec<Vec<ConnectedVTabEntry>> =
            self.connected.drain().map(|(_, b)| b).collect();
        let retired = std::mem::take(&mut self.retired);
        self.stmt_instances.clear();
        for mut entry in drained.into_iter().flatten().chain(retired) {
            if let VTabInstanceState::Available(ref mut vt) = entry.state {
                let _ = vt.disconnect();
            }
        }
    }

    /// Checks out only the `Box<dyn VirtualTable>` from `(db_name, table_name)` with zero allocations,
    /// marking the slot `Busy`.
    #[inline]
    pub fn checkout_vtab_instance(
        &mut self,
        db_name: &str,
        table_name: &str,
    ) -> Result<Box<dyn VirtualTable>> {
        let entry = self.get_connected_mut(db_name, table_name).ok_or_else(|| {
            SqliteError::new(ErrorCode::Error, format!("no such table: {table_name}"))
        })?;
        let prev = std::mem::replace(&mut entry.state, VTabInstanceState::Busy);
        match prev {
            VTabInstanceState::Available(vt) => {
                entry.busy_addr = vt_box_addr(&vt);
                entry.busy_caps = Some((vt.has_scalar_overloads(), vt.has_rename()));
                entry.busy_reentrant_err = vt.reentrant_error();
                entry.busy_best_index_fn = vt.reentrant_best_index_fn();
                Ok(vt)
            }
            VTabInstanceState::Busy => Err(entry.busy_reentrant_err.clone().unwrap_or_else(|| {
                SqliteError::new(
                    ErrorCode::Locked,
                    format!("virtual table \"{table_name}\" is locked"),
                )
            })),
        }
    }

    /// Restores a previously checked-out `Box<dyn VirtualTable>` back into its slot. An
    /// instance retired while it was checked out goes back to its retired entry.
    #[inline]
    pub fn restore_vtab(&mut self, db_name: &str, table_name: &str, vt: Box<dyn VirtualTable>) {
        if !self.retired.is_empty() {
            let addr = vt_box_addr(&vt);
            if let Some(pos) = self.retired.iter().position(|e| {
                matches!(e.state, VTabInstanceState::Busy)
                    && e.busy_addr == addr
                    && name_eq_ignore_case(&e.table_name, table_name)
                    && name_eq_ignore_case(&e.db_name, db_name)
            }) {
                self.retired[pos].state = VTabInstanceState::Available(vt);
                self.retired[pos].busy_reentrant_err = None;
                self.retired[pos].busy_best_index_fn = None;
                self.reap_retired();
                return;
            }
        }
        if let Some(entry) = self.get_connected_mut(db_name, table_name) {
            entry.state = VTabInstanceState::Available(vt);
            entry.busy_caps = None;
            entry.busy_reentrant_err = None;
            entry.busy_best_index_fn = None;
        }
    }

    /// Returns `true` if any connected virtual table is currently participating in a transaction (`in_tx`).
    #[inline]
    pub fn has_any_in_tx(&self) -> bool {
        (!self.connected.is_empty() && self.connected.values().flatten().any(|e| e.in_tx))
            || self.retired.iter().any(|e| e.in_tx)
    }

    /// `sqlite3VtabInTrans(db, pVTab)` (`vtab.c:1075`, trunk d8d4d15): returns true if this
    /// virtual table instance is currently participating in a transaction (`in_tx`).
    pub fn is_in_tx(&self, db_name: &str, table_name: &str, instance_id: u64) -> bool {
        if instance_id != 0 {
            if let Some(entry) = self.get_connected_by_id(table_name, instance_id) {
                return entry.in_tx;
            }
            if let Some(entry) = self.retired.iter().find(|e| e.instance_id == instance_id) {
                return entry.in_tx;
            }
        }
        self.get_connected(db_name, table_name).is_some_and(|e| e.in_tx)
    }

    /// Marks `(db_name, table_name)` as participating in the current transaction, after the
    /// tables that joined it earlier.
    pub fn mark_joined_tx(&mut self, db_name: &str, table_name: &str) {
        let seq = self.next_tx_seq;
        if let Some(entry) = self.get_connected_mut(db_name, table_name) {
            entry.in_tx = true;
            entry.tx_seq = seq;
            self.next_tx_seq = seq + 1;
        }
    }

    /// Returns all `(db_name, table_name)` keys currently marked `in_tx`, in the order in which
    /// the tables joined the transaction (never in the map's hash order, which differs from
    /// process to process and would make the order of shadow-table writes, and with it the
    /// page layout of the database file, random).
    pub fn active_tx_vtabs(&self) -> Vec<(String, String)> {
        let mut active: Vec<&ConnectedVTabEntry> = self
            .connected
            .values()
            .flatten()
            .chain(self.retired.iter())
            .filter(|e| e.in_tx)
            .collect();
        active.sort_unstable_by_key(|e| e.tx_seq);
        active
            .into_iter()
            .map(|e| (e.db_name.clone(), e.table_name.clone()))
            .collect()
    }

    /// Same tables in the same order as [`Self::active_tx_vtabs`], as `(tx_seq, db_name,
    /// table_name)` written into a buffer recycled between calls so the per-statement savepoint
    /// fan-out does not allocate. Hand the vector back with [`Self::recycle_tx_vtab_names`]
    /// when done.
    pub fn take_active_tx_vtabs(&mut self) -> Vec<(u64, u64, String, String)> {
        let mut out = std::mem::take(&mut self.tx_names_scratch);
        let mut n = 0usize;
        for e in self
            .connected
            .values()
            .flatten()
            .chain(self.retired.iter())
            .filter(|e| e.in_tx)
        {
            if let Some((seq, id, db_name, table_name)) = out.get_mut(n) {
                *seq = e.tx_seq;
                *id = e.instance_id;
                db_name.clear();
                db_name.push_str(&e.db_name);
                table_name.clear();
                table_name.push_str(&e.table_name);
            } else {
                out.push((e.tx_seq, e.instance_id, e.db_name.clone(), e.table_name.clone()));
            }
            n += 1;
        }
        out.truncate(n);
        if n > 1 {
            out.sort_unstable_by_key(|(seq, _, _, _)| *seq);
        }
        out
    }

    /// Returns a vector obtained from [`Self::take_active_tx_vtabs`] for reuse.
    #[inline]
    pub fn recycle_tx_vtab_names(&mut self, names: Vec<(u64, u64, String, String)>) {
        self.tx_names_scratch = names;
    }
}

/// Concrete [`VTabHostContext`] passed to virtual table callbacks with controlled internal sub-SQL access.
pub struct CoreVTabHostContext<'a, 'b, 'c> {
    pub ctx: &'a mut ExecContext<'b>,
    pub db_name: &'c str,
    pub table_name: &'c str,
    pub declared: Option<VTabDeclaredSchema>,
    pub config_risk_flags: Option<VTabRiskFlags>,
    pub constraint_support: bool,
    pub find_function: bool,
    pub nochange_unread: bool,
    pub uses_all_schemas: bool,
    pub conflict_mode: VTabConflictMode,
    /// For an UPDATE: `true` for every column the statement does not assign
    /// (`sqlite3_value_nochange`).
    pub nochange_cols: Vec<bool>,
    /// `pCtx->pVTable->pMod->pModule->xUpdate!=0`: the module can be written (it is not
    /// read-only); the caller sets it before xCreate / xConnect
    pub module_has_update: bool,
    ordinary_counted_sql: bool,
    syncing: bool,
    sync_error: Option<SqliteError>,
}

/// vtabCallConstructor(): "if( SQLITE_OK!=rc ){ if( zErr==0 ){ *pzErr = sqlite3MPrintf(db,
/// "vtable constructor failed: %s", zModuleName); } }" - an xCreate / xConnect that fails
/// without a message gets this one (`z_module_name` is the table name).
pub fn constructor_failed(err: SqliteError, z_module_name: &str) -> SqliteError {
    if err.code == ErrorCode::NoMem {
        // vtabCallConstructor (vtab.c:620): "if( rc==SQLITE_NOMEM ) sqlite3OomFault(db);" the
        // statement then ends in sqlite3ApiExit's "out of memory", whatever message the
        // constructor left (fuzzer's "fuzzer: out of memory").
        let mut e = SqliteError::new(ErrorCode::NoMem, "out of memory");
        e.extended_code = err.extended_code;
        return e;
    }
    if err.message.is_empty() {
        let mut e = SqliteError::new(err.code, format!("vtable constructor failed: {z_module_name}"));
        e.extended_code = err.extended_code;
        e
    } else {
        err
    }
}

impl<'a, 'b, 'c> CoreVTabHostContext<'a, 'b, 'c> {
    #[inline]
    pub fn new(ctx: &'a mut ExecContext<'b>, db_name: &'c str, table_name: &'c str) -> Self {
        Self {
            ctx,
            db_name,
            table_name,
            declared: None,
            config_risk_flags: None,
            constraint_support: false,
            find_function: false,
            nochange_unread: false,
            uses_all_schemas: false,
            conflict_mode: VTabConflictMode::Abort,
            nochange_cols: Vec::new(),
            module_has_update: false,
            ordinary_counted_sql: false,
            syncing: false,
            sync_error: None,
        }
    }

    pub fn take_declared_schema(&mut self) -> Result<VTabDeclaredSchema> {
        let mut decl = self.declared.take().ok_or_else(|| {
            SqliteError::new(
                ErrorCode::Error,
                format!("vtable constructor did not declare schema: {}", self.table_name),
            )
        })?;
        decl.config_risk_flags = self.config_risk_flags;
        decl.constraint_support = self.constraint_support;
        Ok(decl)
    }
}

impl CoreVTabHostContext<'_, '_, '_> {
    /// `sqlite3_step()` / `sqlite3_prepare()` of the SQL a module runs return
    /// `rc & db->errMask`: without `sqlite3_extended_result_codes(db, 1)` the module sees
    /// (and passes on) only the primary code of a nested statement's error.
    fn nested<T>(&self, r: Result<T>) -> Result<T> {
        r.map_err(|mut e| {
            if !self.ctx.inner.db_set.c_extended_result_codes {
                e.extended_code = e.code as i32;
            }
            e
        })
    }

    fn execute_sync_write(&mut self, sql: &str, params: &[Value]) -> Result<()> {
        let ctx = &mut self.ctx;
        // The outer statement can already have a statement journal on some pagers.
        let depth = ctx.inner.db_set.slots().iter()
            .filter_map(|slot| slot.btree.as_ref())
            .map(|bt| bt.pager().subsavepoint_depth())
            .max()
            .unwrap_or_default()
            .max(ctx.inner.savepoints.len());
        let parent = std::mem::replace(ctx.stmt_tx, StmtTxTracker {
            stmt_sp_slot: Some(depth),
            ..StmtTxTracker::default()
        });
        let deferred = ctx.inner.deferred_fk_suspects.clone();
        let mutation_count = ctx.inner.mutation_pipeline.len();
        let schema_generation = ctx.inner.schema_generation;
        let res = crate::vtab_sql::execute_internal_vtab_sql_counted(ctx, sql, params);
        let nested = std::mem::replace(ctx.stmt_tx, parent);
        ctx.stmt_tx.started_read_mask |= nested.started_read_mask;
        ctx.stmt_tx.read_db_mask |= nested.read_db_mask;
        ctx.stmt_tx.write_db_mask |= nested.write_db_mask;
        ctx.stmt_tx.touched_write_mask |= nested.touched_write_mask;
        let rollback = res.as_ref().is_err_and(|error| {
            error.conflict_effect != sqliters_types::ConflictResolutionEffect::Fail
                || error.extended_code == sqliters_types::extended::SQLITE_CONSTRAINT_FOREIGNKEY
        });
        let close: Result<()> = (|| {
            for (i, slot) in ctx.inner.db_set.slots_mut().iter_mut().enumerate() {
                let bit = 1_u16.checked_shl(i as u32).unwrap_or(0);
                if nested.touched_write_mask & bit == 0 {
                    continue;
                }
                if let Some(bt) = &mut slot.btree {
                    if rollback {
                        bt.rollback_to_subsavepoint(depth)?;
                    }
                    bt.pager_mut().release_subsavepoint(depth)?;
                }
            }
            Ok(())
        })();
        if rollback {
            ctx.inner.deferred_fk_suspects = deferred;
            ctx.inner.mutation_pipeline.truncate(mutation_count);
            if let Err(error) = &res
                && (error.conflict_effect == sqliters_types::ConflictResolutionEffect::Rollback
                    || schema_generation != ctx.inner.schema_generation
                    || matches!(error.code, ErrorCode::IoErr | ErrorCode::Full | ErrorCode::Interrupt | ErrorCode::Corrupt | ErrorCode::NoMem))
            {
                self.sync_error = Some(error.clone());
            }
        }
        if let Err(error) = &close {
            self.sync_error = Some(error.clone());
        }
        close.and(res.map(|_| ()))
    }

    /// The nested prepare of `PRAGMA 'x'.locking_mode` failed in sqlite3TwoPartName with
    /// "unknown database x": C records the qualifier's location within the nested SQL
    /// (`offset`).
    fn note_pragma_schema_error(&mut self, sql: &str, error: &SqliteError, offset: usize) {
        if error.extended_code == ErrorCode::Error as i32
            && self.table_name.eq_ignore_ascii_case("pragma_locking_mode")
            && self.ctx.inner.db_set.vtab_registry().has_automatic_pragma_module(self.table_name)
            && let Some(schema) = error.message.strip_prefix("unknown database ")
            // (C's message carries the qualifier token as written; the core's the name)
            && (sql == format!("{PRAGMA_SQL_PREFIX}{schema}.locking_mode")
                || sql == format!("{PRAGMA_SQL_PREFIX}{}.locking_mode", quote_string_literal(schema)))
        {
            self.ctx.stmt_tx.pragma_schema_error_offset = Some(offset);
        }
    }

    /// vdbe.c `OP_Transaction`: a statement that writes (the ones a module steps on its shadow
    /// tables, an incremental-blob handle opened for writing) is refused with SQLITE_CORRUPT
    /// while `SQLITE_CorruptRdOnly` is set.
    ///
    /// `counted`: the statement is an INSERT / REPLACE / DELETE (`changeCntOn`); it halts with
    /// its statement transaction rolled back, so `sqlite3VdbeHalt` stores 0 in `db->nChange`
    /// (`sqlite3VdbeSetChanges(db, 0)`). The VDBE of an incremental-blob handle counts nothing.
    #[inline]
    fn refuse_write_after_corruption(&mut self, counted: bool) -> Result<()> {
        if self.ctx.inner.db_set.corrupt_rdonly() {
            if counted {
                self.ctx.inner.runtime.last_changes = 0;
            }
            return Err(SqliteError::new(
                ErrorCode::Corrupt,
                "database disk image is malformed",
            ));
        }
        Ok(())
    }
}

impl VTabHostContext for CoreVTabHostContext<'_, '_, '_> {
    fn with_lent_sql(&mut self, f: &mut dyn FnMut(&mut dyn sqliters_types::LentSql)) -> bool {
        // (the constructor runs inside the prepare of the statement that names the table)
        let shared = self.ctx.shared.arc();
        self.ctx.publish();
        f(&mut crate::ScopedScalarSession { shared: &shared, inner: &mut *self.ctx.inner });
        true
    }
    fn resolve_path(&self, path: &std::path::Path) -> std::path::PathBuf {
        sqliters_vfs::rebase_relative(path).into_owned()
    }
    fn with_table(
        &mut self,
        db_name: &str,
        table_name: &str,
        f: &mut dyn FnMut(&mut dyn VTabHostContext) -> Result<()>,
    ) -> Result<()> {
        let mut sub = CoreVTabHostContext::new(&mut *self.ctx, db_name, table_name);
        f(&mut sub)
    }

    fn db_name(&self) -> &str {
        self.db_name
    }

    fn table_name(&self) -> &str {
        self.table_name
    }

    fn declare_vtab(&mut self, create_table_sql: &str) -> Result<()> {
        if self.ctx.stmt_tx.interrupt_vtab_declaration {
            // C validates the two keywords before it runs the parser. A valid prefix
            // then encounters a separator and the pending interrupt before TABLE.
            let message = if sqliters_codegen::vtab::has_declare_vtab_prefix(create_table_sql) {
                "interrupted"
            } else {
                "syntax error"
            };
            return Err(SqliteError::new(ErrorCode::Error, message));
        }
        let (table_schema, hidden_cols) =
            parse_declare_vtab_sql(self.table_name, create_table_sql)?;
        // sqlite3_declare_vtab(): "if( !HasRowid(pNew) && pCtx->pVTable->pMod->pModule->xUpdate!=0
        // && sqlite3PrimaryKeyIndex(pNew)->nKeyCol!=1 ) rc = SQLITE_ERROR;" WITHOUT ROWID virtual
        // tables must either be read-only (xUpdate==0) or else must have a single-column
        // PRIMARY KEY. (No error message is set: xConnect fails with the bare code.)
        if table_schema.without_rowid && self.module_has_update && table_schema.without_rowid_pk_cols.len() != 1 {
            return Err(SqliteError::new(ErrorCode::Error, ""));
        }
        self.declared = Some(VTabDeclaredSchema {
            table_schema,
            hidden_cols,
            config_risk_flags: self.config_risk_flags,
            constraint_support: self.constraint_support,
            find_function: self.find_function,
            nochange_unread: self.nochange_unread,
            uses_all_schemas: self.uses_all_schemas,
            declare_sql: create_table_sql.to_owned(),
        });
        Ok(())
    }

    fn set_vtab_config(&mut self, opt: VTabConfigOption) -> Result<()> {
        match opt {
            VTabConfigOption::ConstraintSupport => {
                self.constraint_support = true;
            }
            VTabConfigOption::Innocuous => {
                self.config_risk_flags = Some(VTabRiskFlags::Innocuous);
            }
            VTabConfigOption::DirectOnly => {
                self.config_risk_flags = Some(VTabRiskFlags::DirectOnly);
            }
            VTabConfigOption::FindFunction => {
                self.find_function = true;
            }
            VTabConfigOption::NochangeUnread => {
                self.nochange_unread = true;
            }
            VTabConfigOption::UsesAllSchemas => {
                self.uses_all_schemas = true;
            }
        }
        if let Some(ref mut decl) = self.declared {
            decl.config_risk_flags = self.config_risk_flags;
            decl.constraint_support = self.constraint_support;
            decl.find_function = self.find_function;
            decl.nochange_unread = self.nochange_unread;
            decl.uses_all_schemas = self.uses_all_schemas;
        }
        Ok(())
    }

    fn vtab_on_conflict(&self) -> VTabConflictMode {
        self.conflict_mode
    }

    fn vtab_nochange(&self, col_idx: usize) -> bool {
        self.nochange_cols.get(col_idx).copied().unwrap_or(false)
    }

    fn execute_sql(&mut self, sql: &str, params: &[Value]) -> Result<usize> {
        // (a module's statement is stepped inside the calling statement: OP_Init traces it as
        // "-- <sql>", vdbe.c "db->nVdbeExec>1")
        let trace = crate::vdbe_host::nested_trace_start(self.ctx, sql)?;
        let r = crate::vtab_sql::execute_internal_vtab_sql(self.ctx, sql, params);
        crate::vdbe_host::nested_trace_end(self.ctx, trace, sql)?;
        self.nested(r)
    }

    fn schema_generation(&self) -> u64 {
        self.ctx.inner.schema_generation
    }

    fn read_cursor_trips(&self) -> u64 {
        self.ctx
            .inner.db_set
            .slots()
            .iter()
            .filter_map(|slot| slot.btree.as_ref())
            .map(|bt| bt.read_trip_seq())
            .sum()
    }

    fn mutation_stamp(&self) -> (u64, u64, u32) {
        let total_changes = self.ctx.inner.runtime.total_changes;
        let dv: u32 = self
            .ctx
            .inner
            .db_set
            .slots()
            .iter()
            .filter_map(|slot| slot.btree.as_ref())
            .fold(self.ctx.inner.rollback_count as u32, |acc, bt| {
                acc.wrapping_add(bt.pager().raw_data_version())
                    .wrapping_add(bt.read_trip_seq() as u32)
            });
        (total_changes, self.ctx.inner.schema_generation, dv)
    }

    fn defensive(&self) -> bool {
        self.ctx.inner.db_set.defensive()
    }
    fn set_defensive(&mut self, on: bool) -> bool {
        let prev = self.ctx.inner.db_set.defensive();
        let cur = self.ctx.inner.db_set.set_defensive(on);
        self.ctx.inner.sync_writable_schema();
        if prev != cur {
            self.ctx.inner.schema_generation += 1;
            self.ctx.inner.db_set.c_expire_all();
            self.ctx.inner.v1_expire_generation += 1;
        }
        prev
    }
    fn set_writable_schema(&mut self, on: bool) -> bool {
        let prev = self.ctx.inner.db_set.writable_schema_flag();
        self.ctx.inner.db_set.set_writable_schema_flag(on);
        self.ctx.inner.sync_writable_schema();
        if prev != on {
            self.ctx.inner.schema_generation += 1;
            self.ctx.inner.db_set.c_expire_all();
            self.ctx.inner.v1_expire_generation += 1;
        }
        prev
    }
    fn stmt_vtab_rows(&mut self) -> Vec<sqliters_types::StmtVtabRow> {
        self.ctx.inner.stmt_vtab_rows()
    }

    fn db_status64(&mut self, op: i32, reset: bool) -> Result<(i64, i64)> {
        self.ctx.inner.db_status64_in_inner(op, reset)
    }

    fn bytecode_vtab_rows(
        &mut self,
        sql: &str,
        is_tables_used: bool,
        show_subprograms: bool,
    ) -> Result<Option<Vec<(i64, Vec<Value>)>>> {
        let shared = self.ctx.shared.arc();
        let mut stmt = match crate::Statement::prepare_in_session_flags(
            &shared,
            &mut *self.ctx.inner,
            sql,
            crate::PrepareMode::V2,
            0,
        ) {
            Ok(s) => s,
            Err(e) if e.code == ErrorCode::NoMem => return Err(e),
            Err(_) => return Ok(None),
        };
        let prog = stmt.compiled_program();
        let rows = prog.map(|p| {
            crate::bytecode_vtab::format_rows(
                &self.ctx.inner.db_set,
                &p,
                is_tables_used,
                show_subprograms,
            )
        });
        let _ = stmt.finalize_in_session(&shared, &mut *self.ctx.inner);
        Ok(rows)
    }

    fn bytecode_vtab_rows_from_pointer(
        &mut self,
        ptr: &sqliters_types::RuntimePointer,
        is_tables_used: bool,
        show_subprograms: bool,
    ) -> Result<Option<Vec<(i64, Vec<Value>)>>> {
        let Some(prog) = ptr.downcast_ref::<Arc<sqliters_vdbe::vdbeaux::Program>>("stmt-pointer")
        else {
            return Ok(None);
        };
        Ok(Some(crate::bytecode_vtab::format_rows(
            &self.ctx.inner.db_set,
            prog,
            is_tables_used,
            show_subprograms,
        )))
    }

    fn find_db_name(&self, name: &str) -> Option<usize> {
        self.ctx.inner.db_set.find_db_id(name).map(|id| id.index())
    }

    fn db_schema_name(&self, i_db: usize) -> Option<String> {
        self.ctx.inner.db_set.slot(DatabaseId(i_db)).map(|s| s.name.clone())
    }

    fn db_page_geometry(&mut self, i_db: usize) -> Result<Option<(u32, u32, u32)>> {
        let db_id = DatabaseId(i_db);
        if self.ctx.inner.db_set.slot(db_id).is_none_or(|s| s.btree.is_none()) {
            return Ok(None);
        }
        // (the statement's transaction on the database: `OP_Transaction` for every schema,
        // `sqlite3VtabUsesAllSchemas`)
        self.ctx.ensure_read_db(db_id, false)?;
        let Some(bt) = self.ctx.inner.db_set.slot(db_id).and_then(|s| s.btree.as_ref()) else {
            return Ok(None);
        };
        let pager = bt.pager();
        Ok(Some((pager.page_size(), pager.page_count(), pager.lock_byte_page())))
    }

    fn dbstat_btree_rows(&mut self, i_db: usize, root: u32, is_agg: bool) -> Result<Vec<Vec<Value>>> {
        let db_id = DatabaseId(i_db);
        // (the statement's transaction on the database: sqlite3VtabUsesAllSchemas)
        self.ctx.ensure_read_db(db_id, false)?;
        dbstat_btree_rows(&mut self.ctx.inner.db_set, db_id, root, is_agg)
    }

    fn db_read_page(&mut self, i_db: usize, pgno: u32) -> Result<Vec<u8>> {
        let db_id = DatabaseId(i_db);
        self.ctx.ensure_read_db(db_id, false)?;
        let bt = self
            .ctx
            .inner.db_set
            .slot_mut(db_id)
            .and_then(|s| s.btree.as_mut())
            .ok_or_else(|| SqliteError::new(ErrorCode::Error, "database is not open"))?;
        // sqlite3PagerGet of a page past the end of the database reads zeroes
        let pager = bt.pager_mut();
        if pgno > pager.page_count() && pgno != 0 {
            return Ok(vec![0u8; pager.page_size() as usize]);
        }
        Ok(pager.read_page_unchecked(pgno)?.to_vec())
    }

    fn db_begin_write_all(&mut self) -> Result<()> {
        let n = self.ctx.inner.db_set.slots().len();
        for i in 0..n {
            if self.ctx.inner.db_set.slot(DatabaseId(i)).is_some_and(|s| s.btree.is_some()) {
                self.ctx.ensure_write_db(DatabaseId(i), false)?;
            }
        }
        Ok(())
    }

    fn db_write_page(&mut self, i_db: usize, pgno: u32, data: Option<&[u8]>) -> Result<()> {
        let bt = self
            .ctx
            .inner.db_set
            .slot_mut(DatabaseId(i_db))
            .and_then(|s| s.btree.as_mut())
            .ok_or_else(|| SqliteError::new(ErrorCode::Error, "database is not open"))?;
        bt.pager_mut().write_raw_page(pgno, data)?;
        bt.invalidate_cursor_caches();
        Ok(())
    }

    fn db_truncate_image(&mut self, i_db: usize, pgno: u32) -> Result<()> {
        let Some(bt) = self.ctx.inner.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut()) else {
            return Ok(());
        };
        if pgno < bt.pager().page_count() {
            bt.pager_mut().truncate_image(pgno)?;
        }
        Ok(())
    }

    fn validate_ordinary_sql(&mut self, sql: &str) -> Result<()> {
        // sqlite3_prepare_v3(..., SQLITE_PREPARE_NO_VTAB): C's generator refuses a virtual table
        // (build.c:442, 465) and gives the statement's own error
        let _flags = crate::cgen::ModulePrepFlagsScope::enter(
            u32::from(crate::cgen::module_prep_flags()) | sqliters_codegen::consts::SQLITE_PREPARE_NO_VTAB as u32,
        );
        crate::vdbe_host::module_statement_prepare_check(self.ctx, sql)
    }

    fn restrict_counted_sql_to_ordinary_tables(&mut self) {
        self.ordinary_counted_sql = true;
    }

    fn execute_sql_flags(&mut self, sql: &str, params: &[Value], prepare_flags: u32) -> Result<usize> {
        let _flags = crate::cgen::ModulePrepFlagsScope::enter(prepare_flags);
        self.execute_sql(sql, params)
    }

    fn execute_sql_counted_flags(&mut self, sql: &str, params: &[Value], prepare_flags: u32) -> Result<usize> {
        let _flags = crate::cgen::ModulePrepFlagsScope::enter(prepare_flags);
        self.execute_sql_counted(sql, params)
    }

    fn query_sql_staged(&mut self, sql: &str, params: &[Value]) -> Result<Result<Vec<Vec<Value>>>> {
        // sqlite3_prepare_v2() first: its error carries the nested statement's message
        let prepared = crate::vdbe_host::module_statement_prepare_check(self.ctx, sql);
        self.nested(prepared)?;
        Ok(self.query_sql(sql, params))
    }

    fn query_sql_flags(&mut self, sql: &str, params: &[Value], prepare_flags: u32) -> Result<Vec<Vec<Value>>> {
        let _flags = crate::cgen::ModulePrepFlagsScope::enter(prepare_flags);
        self.query_sql(sql, params)
    }

    fn prepare_check_flags(&mut self, sql: &str, prepare_flags: u32) -> Result<()> {
        let _flags = crate::cgen::ModulePrepFlagsScope::enter(prepare_flags);
        let prepared = crate::vdbe_host::module_statement_prepare_check(self.ctx, sql);
        self.nested(prepared)
    }

    fn table_column_metadata(
        &mut self,
        db: Option<&str>,
        table: &str,
        column: &str,
    ) -> Result<(Option<String>, bool)> {
        let m = crate::table_column_metadata_in(self.ctx.inner, db, table, Some(column))?;
        Ok((m.data_type, m.primary_key))
    }

    fn query_sql_first_row_flags(&mut self, sql: &str, params: &[Value], prepare_flags: u32) -> Result<Option<Vec<Value>>> {
        let _first = crate::vdbe_host::ModuleFirstRowScope::enter();
        Ok(self.query_sql_flags(sql, params, prepare_flags)?.into_iter().next())
    }

    fn query_sql_first_int_flags(&mut self, sql: &str, params: &[Value], prepare_flags: u32) -> Result<Option<i64>> {
        let _flags = crate::cgen::ModulePrepFlagsScope::enter(prepare_flags);
        let trace = crate::vdbe_host::nested_trace_start(self.ctx, sql)?;
        let result = crate::vtab_sql::query_internal_vtab_sql_first_int(self.ctx, sql, params);
        if matches!(&result, Ok(Some(_))) {
            crate::vdbe_host::nested_trace_row(self.ctx, &trace, sql)?;
        }
        crate::vdbe_host::nested_trace_end(self.ctx, trace, sql)?;
        self.nested(result)
    }

    fn query_sql_first_pointer(
        &mut self,
        sql: &str,
        params: &[Value],
    ) -> Result<Option<sqliters_types::RuntimePointer>> {
        let trace = crate::vdbe_host::nested_trace_start(self.ctx, sql)?;
        let result = crate::vtab_sql::query_internal_vtab_sql_first_pointer(self.ctx, sql, params);
        if matches!(&result, Ok(Some(_))) {
            crate::vdbe_host::nested_trace_row(self.ctx, &trace, sql)?;
        }
        crate::vdbe_host::nested_trace_end(self.ctx, trace, sql)?;
        self.nested(result)
    }

    fn query_sql_first_blob_flags(
        &mut self,
        sql: &str,
        params: &[Value],
        prepare_flags: u32,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let _flags = crate::cgen::ModulePrepFlagsScope::enter(prepare_flags);
        let trace = crate::vdbe_host::nested_trace_start(self.ctx, sql)?;
        let result = crate::vtab_sql::query_internal_vtab_sql_first_blob(self.ctx, sql, params, out);
        if matches!(&result, Ok(true)) {
            crate::vdbe_host::nested_trace_row(self.ctx, &trace, sql)?;
        }
        crate::vdbe_host::nested_trace_end(self.ctx, trace, sql)?;
        self.nested(result)
    }

    fn query_sql(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>> {
        let trace = crate::vdbe_host::nested_trace_start(self.ctx, sql)?;
        let result = crate::vtab_sql::query_internal_vtab_sql(self.ctx, sql, params);
        if let Ok(rows) = &result {
            for _ in rows {
                crate::vdbe_host::nested_trace_row(self.ctx, &trace, sql)?;
            }
        }
        crate::vdbe_host::nested_trace_end(self.ctx, trace, sql)?;
        if let Err(error) = &result {
            self.note_pragma_schema_error(sql, error, PRAGMA_SQL_PREFIX.len());
        }
        self.nested(result)
    }

    /// pragma.c `pragmaVtabFilter()` / `pragmaVtabNext()`: the PRAGMA is prepared by C's
    /// generator and run on the machine. "if( rc!=SQLITE_OK ){ pTab->base.zErrMsg =
    /// sqlite3_mprintf("%s", sqlite3_errmsg(pTab->db)); return rc; }" - a prepare error keeps
    /// the nested message; a step error is the code sqlite3_finalize() returns, and the
    /// statement's message is sqlite3ErrStr() of it (the nested error stays the connection's,
    /// `StmtTxTracker::add_column_virtual_type_error`). A program the machine cannot run
    /// yet goes to the core.
    fn query_pragma(&mut self, sql: &str) -> Result<Vec<Vec<Value>>> {
        self.ctx.inner.c_read_pending_schema_rows()?;
        let (res, _) = {
            let ctx = &*self.ctx;
            crate::cgen::prepare_nested(
                &crate::cgen::DbState::of_ctx(ctx),
                &ctx.inner.functions,
                &ctx.inner.collations,
                sql,
                false,
                None,
            )
        };
        let prog = match res {
            sqliters_codegen::PrepareResult::Program(p) => p,
            sqliters_codegen::PrepareResult::Error { code, message, offset } => {
                let error = SqliteError::with_extended(code, message);
                if let Ok(offset) = usize::try_from(offset) {
                    self.note_pragma_schema_error(sql, &error, offset);
                }
                return self.nested(Err(error));
            }
            sqliters_codegen::PrepareResult::Unsupported(_) => return self.query_sql(sql, &[]),
        };
        if !prog.read_only || sqliters_vdbe::vdbe::unsupported_reason(&prog).is_some() {
            return self.query_sql(sql, &[]);
        }
        // build.c sqlite3CodeVerifySchemaAtToplevel -> sqlite3OpenTempDatabase: the generator
        // opens TEMP for a statement that verifies it (PRAGMA integrity_check names every
        // database), so its b-tree exists when the program runs (OP_IntegrityCk, vdbe.c:7626).
        if prog.btree_mask & 0b10 != 0 && !self.ctx.inner.db_set.is_temp_open() {
            let (encoding, writable_schema) = (self.ctx.inner.effective_encoding(), self.ctx.inner.writable_schema);
            self.ctx.inner.db_set.ensure_temp_open(encoding, writable_schema)?;
        }
        // (the statement pragmaVtabFilter prepares is traced as C traces a nested statement)
        let trace = crate::vdbe_host::nested_trace_start(self.ctx, sql)?;
        let result = crate::vdbe_host::run_shadow_query(self.ctx, std::sync::Arc::new(*prog), &[], false);
        if let Ok(rows) = &result {
            for _ in rows {
                crate::vdbe_host::nested_trace_row(self.ctx, &trace, sql)?;
            }
        }
        crate::vdbe_host::nested_trace_end(self.ctx, trace, sql)?;
        match result {
            Ok(rows) => Ok(rows),
            // (OP_Transaction found the schema changed by another connection: C's
            // sqlite3_step() prepares the PRAGMA again on the reloaded schema. Reloading it
            // from here is not ported (C-01): the core runs the PRAGMA, as before.)
            Err(e) if e.code == ErrorCode::Schema => self.query_sql(sql, &[]),
            Err(e) => {
                self.ctx.stmt_tx.add_column_virtual_type_error = Some(e.clone());
                Err(SqliteError::with_extended(e.extended_code, e.code.as_str()))
            }
        }
    }

    fn execute_sync_sql(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>> {
        let locked = || SqliteError::new(ErrorCode::Locked, "database table is locked");
        if !self.syncing || self.ctx.inner.authorizer.is_some() || self.ctx.inner.writable_schema {
            return Err(locked());
        }
        let (first_sql, tail) = split_first_statement(sql);
        if is_empty_or_comment(first_sql) {
            return Ok(Vec::new());
        }
        if !is_empty_or_comment(tail) {
            return Err(locked());
        }
        let tokens = tokenize(first_sql)?;
        let toks: Vec<&sqliters_syntax::Token<'_>> = tokens
            .iter()
            .filter(|t| !matches!(t.kind, TokenKind::Semi | TokenKind::Eof))
            .collect();
        let Some(first) = toks.first() else {
            return Ok(Vec::new());
        };
        let has_returning = toks
            .iter()
            .any(|t| t.kind == TokenKind::Id && t.text.eq_ignore_ascii_case("returning"));
        let parse_qname = |idx: usize| -> Option<QualifiedName> {
            let t0 = toks.get(idx)?;
            let name0 = dequote(t0.text);
            if toks.get(idx + 1).is_some_and(|t| t.kind == TokenKind::Dot)
                && let Some(t2) = toks.get(idx + 2)
            {
                Some(QualifiedName::qualified(name0, dequote(t2.text)))
            } else {
                Some(QualifiedName::unqualified(name0))
            }
        };
        let (is_select, write_target) = match first.kind {
            TokenKind::Select | TokenKind::Values => (true, None),
            TokenKind::With => {
                // WITH ... SELECT / INSERT / UPDATE / DELETE: treat SELECT as read, DML as write
                let mut depth = 0usize;
                let mut verb_idx = None;
                for (i, t) in toks.iter().enumerate().skip(1) {
                    match t.kind {
                        TokenKind::Lp => depth += 1,
                        TokenKind::Rp => depth = depth.saturating_sub(1),
                        TokenKind::Select | TokenKind::Values | TokenKind::Insert | TokenKind::Replace | TokenKind::Update | TokenKind::Delete
                            if depth == 0 =>
                        {
                            verb_idx = Some(i);
                            break;
                        }
                        _ => {}
                    }
                }
                match verb_idx.map(|i| toks[i].kind) {
                    Some(TokenKind::Select | TokenKind::Values) => (true, None),
                    _ => return Err(locked()),
                }
            }
            TokenKind::Create => {
                let mut i = 1;
                if toks.get(i).is_some_and(|t| t.kind == TokenKind::Temp) {
                    i += 1;
                }
                if toks.get(i).is_some_and(|t| t.kind == TokenKind::Table) {
                    (false, None)
                } else {
                    return Err(locked());
                }
            }
            TokenKind::Insert | TokenKind::Replace => {
                if has_returning {
                    return Err(locked());
                }
                let mut i = 1;
                if first.kind == TokenKind::Insert && toks.get(i).is_some_and(|t| t.kind == TokenKind::Or) {
                    i += 2;
                }
                if toks.get(i).is_some_and(|t| t.kind == TokenKind::Into) {
                    i += 1;
                }
                (false, parse_qname(i))
            }
            TokenKind::Update => {
                if has_returning {
                    return Err(locked());
                }
                let mut i = 1;
                if toks.get(i).is_some_and(|t| t.kind == TokenKind::Or) {
                    i += 2;
                }
                (false, parse_qname(i))
            }
            TokenKind::Delete => {
                if has_returning {
                    return Err(locked());
                }
                let mut i = 1;
                if toks.get(i).is_some_and(|t| t.kind == TokenKind::From) {
                    i += 1;
                }
                (false, parse_qname(i))
            }
            _ => return Err(locked()),
        };
        if write_target.as_ref().is_some_and(|target| self.ctx.inner.db_set.find_virtual_table_in_set(target).is_some()) {
            return Err(locked());
        }
        // (the module prepares it with SQLITE_PREPARE_NO_VTAB: C's generator refuses a virtual table)
        let _no_vtab = crate::cgen::ModulePrepFlagsScope::enter(
            u32::from(crate::cgen::module_prep_flags()) | sqliters_codegen::consts::SQLITE_PREPARE_NO_VTAB as u32,
        );
        crate::vdbe_host::module_statement_prepare_check(self.ctx, sql)?;
        if is_select {
            self.query_sql(sql, params)
        } else {
            self.refuse_write_after_corruption(true)?;
            let r = self.execute_sync_write(sql, params);
            self.nested(r)?;
            Ok(Vec::new())
        }
    }

    fn execute_sql_counted(&mut self, sql: &str, params: &[Value]) -> Result<usize> {
        let trace = crate::vdbe_host::nested_trace_start(self.ctx, sql)?;
        let r = crate::vtab_sql::execute_internal_vtab_sql_counted_mode(
            self.ctx,
            sql,
            params,
            self.ordinary_counted_sql,
        );
        crate::vdbe_host::nested_trace_end(self.ctx, trace, sql)?;
        self.nested(r)
    }

    fn flush_vtab_pending(&mut self, db_name: Option<&str>, table: &str) -> Result<()> {
        let db = db_name.unwrap_or(self.db_name).to_owned();
        vtab_flush_one(self.ctx, &db, table)
    }

    fn sql_function_exists(&self, name: &str) -> bool {
        crate::exec_ctx::ctx_functions!(self.ctx).has_scalar_name(name)
            || crate::exec_ctx::ctx_functions!(self.ctx).has_aggregate_name(name)
            || sqliters_vdbe::builtin_scalar_flags(name, true).is_some()
    }

    fn last_insert_rowid(&mut self) -> i64 {
        self.ctx.inner.runtime.last_insert_rowid
    }

    fn set_last_insert_rowid(&mut self, rowid: i64) {
        self.ctx.inner.runtime.last_insert_rowid = rowid;
    }

    fn vtab_cursor_positioned(&self) -> bool {
        let slots = &self.ctx.activity.other_vtab_cursors;
        if slots[0] == 0 {
            return false;
        }
        let key = crate::vtab_calls::vtab_cursor_key(self.db_name, self.table_name);
        slots.iter().any(|&k| k == key || k == 1)
    }

    fn blob_open(&mut self, table: &str, column: &str, rowid: i64, write: bool) -> Result<sqliters_types::ModuleBlob> {
        if write {
            self.refuse_write_after_corruption(false)?;
        }
        let r = crate::module_blob::ModuleBlob::open(self.ctx, self.db_name, table, column, rowid, write);
        self.nested(r).map(|b| sqliters_types::ModuleBlob(Box::new(b)))
    }

    fn blob_reopen(&mut self, blob: &mut sqliters_types::ModuleBlob, rowid: i64) -> Result<()> {
        let Some(b) = blob.0.downcast_mut::<crate::module_blob::ModuleBlob>() else {
            return Err(SqliteError::misuse("not a blob"));
        };
        let r = b.reopen(self.ctx, rowid);
        self.nested(r)
    }

    fn blob_bytes(&self, blob: &sqliters_types::ModuleBlob) -> usize {
        blob.0.downcast_ref::<crate::module_blob::ModuleBlob>().map_or(0, |b| b.bytes())
    }

    fn blob_read(&mut self, blob: &mut sqliters_types::ModuleBlob, buf: &mut [u8], offset: usize) -> Result<()> {
        let Some(b) = blob.0.downcast_mut::<crate::module_blob::ModuleBlob>() else {
            return Err(SqliteError::misuse("not a blob"));
        };
        let r = b.read(self.ctx, buf, offset);
        self.nested(r)
    }

    fn blob_write(&mut self, blob: &mut sqliters_types::ModuleBlob, data: &[u8], offset: usize) -> Result<()> {
        let Some(b) = blob.0.downcast_mut::<crate::module_blob::ModuleBlob>() else {
            return Err(SqliteError::misuse("not a blob"));
        };
        let r = b.write(self.ctx, data, offset);
        self.nested(r)
    }

    fn blob_close(&mut self, blob: sqliters_types::ModuleBlob) -> Result<()> {
        match blob.0.downcast::<crate::module_blob::ModuleBlob>() {
            Ok(b) => b.close(self.ctx),
            Err(_) => Ok(()),
        }
    }

}

/// The virtual table the schema declares (`Table.u.vtab`: `azArg[0]`, `azArg[3..]`).
struct VirtualTableRef {
    name: String,
    module_name: String,
    args: Vec<String>,
}

/// Ensures that a persistent virtual table `(db_id, vt_def)` or an eponymous module is connected
/// in `ctx.inner.db_set.vtab_registry`, returning its [`VTabDeclaredSchema`] and effective [`VTabRiskFlags`].
#[allow(clippy::type_complexity)]
pub fn ensure_vtab_connected(
    ctx: &mut ExecContext<'_>,
    db_id: DatabaseId,
    table_name: &str,
    allow_eponymous: bool,
) -> Result<Option<(String, String, Arc<VTabDeclaredSchema>, VTabRiskFlags)>> {
    // 1. Zero-alloc check if already connected in `(db_name, table_name)`
    {
        let db_name_ref = ctx
            .inner.db_set
            .slot(db_id)
            .map(|s| s.name.as_str())
            .unwrap_or("main");
        let connected = ctx.inner.db_set.vtab_registry().get_connected(db_name_ref, table_name).is_some();
        // (sqlite3FindTable(): the table is still in the schema)
        let still_in_schema = connected
            && crate::cgen::c_find_table(ctx.inner, db_id, table_name)
                .is_some_and(|t| t.kind == sqliters_codegen::mainapi::SchemaTableKind::Virtual);
        let db_name_ref = ctx
            .inner.db_set
            .slot(db_id)
            .map(|s| s.name.as_str())
            .unwrap_or("main");
        if let Some(entry) = ctx
            .inner.db_set
            .vtab_registry()
            .get_connected(db_name_ref, table_name)
        {
            if still_in_schema || (allow_eponymous && entry.is_eponymous) {
                let found = Some((
                    entry.db_name.clone(),
                    entry.table_name.clone(),
                    Arc::clone(&entry.declared),
                    entry.effective_risk_flags(),
                ));
                if !entry.is_eponymous {
                    let id = entry.instance_id;
                    ctx.inner.db_set.vtab_registry_mut().note_stmt_ref(id);
                }
                return Ok(found);
            }
        }
    }

    let db_name = ctx
        .inner.db_set
        .slot(db_id)
        .map(|s| s.name.clone())
        .unwrap_or_else(|| "main".to_owned());

    // 2. Check if `(db_id, table_name)` is a persistent `VirtualTableDef` in `slot.schema`
    let vt_def_opt = crate::cgen::c_find_table(ctx.inner, db_id, table_name)
        .filter(|t| t.kind == sqliters_codegen::mainapi::SchemaTableKind::Virtual)
        .map(|t| VirtualTableRef { name: t.z_name, module_name: t.module_name, args: t.args });

    if let Some(vt_def) = vt_def_opt {
        let module = ctx
            .inner.db_set
            .vtab_registry()
            .get_module(&vt_def.module_name)
            .ok_or_else(|| {
                SqliteError::new(
                    ErrorCode::Error,
                    format!("no such module: {}", vt_def.module_name),
                )
            })?;
        ctx.inner.db_set.vtab_registry_mut().begin_construct(&db_name, &vt_def.name)?;
        let built = (|| {
            let mut host_ctx = CoreVTabHostContext::new(ctx, &db_name, &vt_def.name);
            host_ctx.module_has_update = !module.is_read_only();
            let vt_box = catch_callback_panic("vtab xConnect", || {
                module.connect(&mut host_ctx, &vt_def.args)
            })
            .map_err(|e| {
                crate::cgen::note_vtab_constructor_failed(db_id.index(), &vt_def.name);
                constructor_failed(e, &vt_def.name)
            })?;
            let declared = Arc::new(host_ctx.take_declared_schema()?);
            Ok::<_, SqliteError>((vt_box, declared))
        })();
        ctx.inner.db_set.vtab_registry_mut().end_construct();
        let (vt_box, declared) = built?;
        let effective_risk = declared
            .config_risk_flags
            .unwrap_or_else(|| module.risk_flags());
        let shadow_suffixes = module
            .shadow_table_suffixes()
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let entry = ConnectedVTabEntry {
            db_name: db_name.clone(),
            table_name: vt_def.name.clone(),
            module_name: vt_def.module_name.clone(),
            module_risk_flags: module.risk_flags(),
            is_eponymous: module.is_eponymous(),
            is_eponymous_only: module.is_eponymous_only(),
            is_read_only: module.is_read_only(),
            shadow_suffixes,
            declared: Arc::clone(&declared),
            state: VTabInstanceState::Available(vt_box),
            in_tx: false,
            tx_seq: 0,
            instance_id: 0,
            busy_addr: 0,
            busy_caps: None,
            busy_best_index_err: None,
            busy_reentrant_err: None,
            busy_best_index_fn: None,
            p4_id: 0,
            stmt_refs: 0,
            unlock_pending: false,
        };
        let registry = ctx.inner.db_set.vtab_registry_mut();
        let id = registry.insert_connected(entry);
        if !module.is_eponymous() {
            registry.note_stmt_ref(id);
        }
        return Ok(Some((db_name, vt_def.name, declared, effective_risk)));
    }

    // 3. Check if `table_name` matches an eponymous module
    if allow_eponymous {
        let module_opt = ctx
            .inner.db_set
            .vtab_registry_mut()
            .get_or_register_module(table_name)
            .filter(|m| m.is_eponymous());
        if let Some(module) = module_opt {
            if ctx.inner.db_set.vtab_registry().is_closing() {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "database connection is closing",
                ));
            }
            let mod_name = module.name().to_owned();
            let (vt_box, declared) = {
                let mut host_ctx = CoreVTabHostContext::new(ctx, &db_name, &mod_name);
                host_ctx.module_has_update = !module.is_read_only();
                let vt_box =
                    catch_callback_panic("vtab xConnect", || module.connect(&mut host_ctx, &[]))
                        .map_err(|e| {
                            crate::cgen::note_vtab_constructor_failed(db_id.index(), table_name);
                            constructor_failed(e, &mod_name)
                        })?;
                let declared = Arc::new(host_ctx.take_declared_schema()?);
                (vt_box, declared)
            };
            let effective_risk = declared
                .config_risk_flags
                .unwrap_or_else(|| module.risk_flags());
            let shadow_suffixes = module
                .shadow_table_suffixes()
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            let entry = ConnectedVTabEntry {
                db_name: db_name.clone(),
                table_name: mod_name.clone(),
                module_name: mod_name.clone(),
                module_risk_flags: module.risk_flags(),
                is_eponymous: module.is_eponymous(),
                is_eponymous_only: module.is_eponymous_only(),
            is_read_only: module.is_read_only(),
                shadow_suffixes,
                declared: Arc::clone(&declared),
                state: VTabInstanceState::Available(vt_box),
                in_tx: false,
                tx_seq: 0,
                instance_id: 0,
                busy_addr: 0,
                busy_caps: None,
            busy_best_index_err: None,
                busy_reentrant_err: None,
                busy_best_index_fn: None,
                p4_id: 0,
                stmt_refs: 0,
                unlock_pending: false,
            };
            ctx.inner.db_set.vtab_registry_mut().insert_connected(entry);
            return Ok(Some((db_name, mod_name, declared, effective_risk)));
        }
    }

    Ok(None)
}

/// [`ensure_vtab_connected`] for a statement whose program does not hold the instance (see
/// [`without_stmt_refs`]): PRAGMA table_info / integrity_check, DROP TABLE, ALTER's checks.
pub(crate) fn ensure_vtab_connected_unheld(
    ctx: &mut ExecContext<'_>,
    db_id: DatabaseId,
    table_name: &str,
    allow_eponymous: bool,
) -> Result<Option<(String, String, Arc<VTabDeclaredSchema>, VTabRiskFlags)>> {
    without_stmt_refs(ctx, |ctx| ensure_vtab_connected(ctx, db_id, table_name, allow_eponymous))
}

/// Runs `f` without noting the instances it connects or finds for the running statement: C
/// resolves the name there (sqlite3ViewGetColumnNames, sqlite3VtabCallConnect) but codes no
/// `P4_VTAB` operand that would lock the VTable for the statement's program.
pub(crate) fn without_stmt_refs<R>(
    ctx: &mut ExecContext<'_>,
    f: impl FnOnce(&mut ExecContext<'_>) -> R,
) -> R {
    let prev = ctx.inner.db_set.vtab_registry_mut().enter_stmt(None);
    let result = f(ctx);
    ctx.inner.db_set.vtab_registry_mut().enter_stmt(prev);
    result
}

/// 1 when the outermost SQL savepoint is a transaction savepoint (`SAVEPOINT` issued in
/// autocommit mode): C does not count it in `db->nSavepoint`, so the savepoint numbers a
/// virtual table sees (`sqlite3VtabSavepoint`) are one lower than this engine's slot numbers
/// while it is open; the transaction savepoint itself is number -1 (`usize::MAX` here).
#[inline]
fn vtab_tx_savepoint_offset(ctx: &ExecContext<'_>) -> usize {
    usize::from(
        ctx.inner.savepoints
            .first()
            .is_some_and(|sp| sp.is_transaction_savepoint),
    )
}

/// Ensures `VirtualTable::begin` has been called on `(db_name, table_name)` prior to `update`.
#[inline]
pub fn vtab_begin_if_needed(
    ctx: &mut ExecContext<'_>,
    db_name: &str,
    table_name: &str,
) -> Result<()> {
    let already_in_tx = ctx
        .inner.db_set
        .vtab_registry()
        .get_connected(db_name, table_name)
        .is_some_and(|e| e.in_tx);
    if already_in_tx {
        return Ok(());
    }
    // vtab.c `sqlite3VtabBegin`: `iSvpt = db->nStatement + db->nSavepoint`; when it is not
    // zero the table is told about the innermost open savepoint only (`xSavepoint(iSvpt-1)`).
    // A transaction savepoint (SAVEPOINT in autocommit mode) is not counted in nSavepoint.
    let active_sp_depth = ctx.inner.savepoints.len() - vtab_tx_savepoint_offset(ctx)
        + usize::from(ctx.stmt_tx.stmt_sp_slot.is_some());
    let mut vt = ctx
        .inner.db_set
        .vtab_registry_mut()
        .checkout_vtab_instance(db_name, table_name)?;
    let res = {
        let mut host_ctx = CoreVTabHostContext::new(ctx, db_name, table_name);
        let mut res = catch_callback_panic("vtab xBegin", || vt.begin(&mut host_ctx));
        if res.is_ok() && active_sp_depth > 0 {
            res = catch_callback_panic("vtab xSavepoint", || {
                vt.savepoint(&mut host_ctx, active_sp_depth - 1)
            })
            .map_err(vtab_savepoint_hook_error);
        }
        res
    };
    ctx.inner.db_set
        .vtab_registry_mut()
        .restore_vtab(db_name, table_name, vt);
    res?;
    ctx.inner.db_set
        .vtab_registry_mut()
        .mark_joined_tx(db_name, table_name);
    Ok(())
}

/// vtab.c `sqlite3VtabCallCreate` (816-821): the table `xCreate` just added to `db->aVTrans`
/// is told about the innermost open savepoint (`xSavepoint(iSvpt-1)`, `iSvpt = nStatement +
/// nSavepoint`), as `sqlite3VtabBegin` does, so a ROLLBACK TO that undoes the CREATE also
/// invokes its xRollbackTo.
pub fn vtab_open_savepoint_after_create(
    ctx: &mut ExecContext<'_>,
    db_name: &str,
    table_name: &str,
) -> Result<()> {
    let active_sp_depth = ctx.inner.savepoints.len() - vtab_tx_savepoint_offset(ctx)
        + usize::from(ctx.stmt_tx.stmt_sp_slot.is_some());
    if active_sp_depth == 0 {
        return Ok(());
    }
    let mut vt = ctx
        .inner.db_set
        .vtab_registry_mut()
        .checkout_vtab_instance(db_name, table_name)?;
    let res = {
        let mut host_ctx = CoreVTabHostContext::new(ctx, db_name, table_name);
        catch_callback_panic("vtab xSavepoint", || vt.savepoint(&mut host_ctx, active_sp_depth - 1))
            .map_err(vtab_savepoint_hook_error)
    };
    ctx.inner.db_set
        .vtab_registry_mut()
        .restore_vtab(db_name, table_name, vt);
    res
}

/// Performs `VirtualTable::update` on `(db_name, table_name)` with active `conflict_mode`.
pub fn vtab_perform_update_with_conflict(
    ctx: &mut ExecContext<'_>,
    db_name: &str,
    table_name: &str,
    op: VTabUpdateOperation,
    conflict_mode: VTabConflictMode,
) -> Result<Option<i64>> {
    vtab_perform_update_with_nochange(ctx, db_name, table_name, op, conflict_mode, &[])
}

/// Like [`vtab_perform_update_with_conflict`]; `nochange_cols[i]` is true for every column an
/// UPDATE statement leaves unassigned (reported through `VTabHostContext::vtab_nochange`).
pub fn vtab_perform_update_with_nochange(
    ctx: &mut ExecContext<'_>,
    db_name: &str,
    table_name: &str,
    op: VTabUpdateOperation,
    conflict_mode: VTabConflictMode,
    nochange_cols: &[bool],
) -> Result<Option<i64>> {
    vtab_begin_if_needed(ctx, db_name, table_name)?;
    let mut vt = ctx
        .inner.db_set
        .vtab_registry_mut()
        .checkout_vtab_instance(db_name, table_name)?;
    let res = {
        let mut host_ctx = CoreVTabHostContext::new(ctx, db_name, table_name);
        host_ctx.conflict_mode = conflict_mode;
        host_ctx.nochange_cols = nochange_cols.to_vec();
        catch_callback_panic("vtab xUpdate", || vt.update(&mut host_ctx, op))
    };
    ctx.inner.db_set
        .vtab_registry_mut()
        .restore_vtab(db_name, table_name, vt);
    res
}

/// Invokes `VirtualTable::sync` on all virtual tables participating in the current transaction
/// (retired instances included: `db->aVTrans` still holds them).
pub fn vtab_sync_all(ctx: &mut ExecContext<'_>) -> Result<()> {
    let active = ctx.inner.db_set.vtab_registry().active_tx_instances();
    ctx.inner.db_set.vtab_in_sync_enter();
    let res = (|| {
        for (id, db_name, table_name) in active {
            let mut vt = ctx
                .inner.db_set
                .vtab_registry_mut()
                .checkout_vtab_by_id(id, &table_name)?;
            let res = {
                let mut host_ctx = CoreVTabHostContext::new(ctx, &db_name, &table_name);
                host_ctx.syncing = true;
                let result = catch_callback_panic("vtab xSync", || vt.sync(&mut host_ctx));
                result.and_then(|()| host_ctx.sync_error.map_or(Ok(()), Err))
            };
            ctx.inner.db_set.vtab_registry_mut().restore_vtab_by_id(id, vt);
            res?;
        }
        Ok(())
    })();
    ctx.inner.db_set.vtab_in_sync_leave();
    res
}

/// Invokes `VirtualTable::commit` on all virtual tables participating in the current transaction.
pub fn vtab_commit_all(ctx: &mut ExecContext<'_>) -> Result<()> {
    let active = ctx.inner.db_set.vtab_registry().active_tx_instances();
    let mut first_err: Option<SqliteError> = None;
    ctx.inner.db_set.vtab_in_sync_enter();
    for (id, db_name, table_name) in active {
        // vtab.c:1032 (callFinaliser): clear aVTrans before invoking xCommit so a re-entrant
        // commit/rollback never leaves a checked-out vtab stuck in the active transaction set.
        ctx.inner.db_set.vtab_registry_mut().leave_tx_by_id(id);
        let Ok(mut vt) = ctx
            .inner.db_set
            .vtab_registry_mut()
            .checkout_vtab_by_id(id, &table_name)
        else {
            continue;
        };
        let res = {
            let mut host_ctx = CoreVTabHostContext::new(ctx, &db_name, &table_name);
            catch_callback_panic("vtab xCommit", || vt.commit(&mut host_ctx))
        };
        ctx.inner.db_set.vtab_registry_mut().restore_vtab_by_id(id, vt);
        if let Err(e) = res
            && first_err.is_none()
        {
            first_err = Some(e);
        }
    }
    ctx.inner.db_set.vtab_in_sync_leave();
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Invokes `VirtualTable::rollback` on all virtual tables participating in the current transaction.
pub fn vtab_rollback_all(ctx: &mut ExecContext<'_>) {
    let active = ctx.inner.db_set.vtab_registry().active_tx_instances();
    ctx.inner.db_set.vtab_in_sync_enter();
    for (id, db_name, table_name) in active {
        // vtab.c:1032 (callFinaliser): clear aVTrans before invoking xRollback so a nested
        // ROLLBACK inside xSavepoint/xUpdate (trunk af745ea / d8d4d15) always removes the
        // checked-out virtual table from the active transaction set.
        ctx.inner.db_set.vtab_registry_mut().leave_tx_by_id(id);
        let Ok(mut vt) = ctx
            .inner.db_set
            .vtab_registry_mut()
            .checkout_vtab_by_id(id, &table_name)
        else {
            continue;
        };
        {
            let mut host_ctx = CoreVTabHostContext::new(ctx, &db_name, &table_name);
            let _ = catch_callback_panic("vtab xRollback", || vt.rollback(&mut host_ctx));
        }
        ctx.inner.db_set.vtab_registry_mut().restore_vtab_by_id(id, vt);
    }
    ctx.inner.db_set.vtab_in_sync_leave();
}

/// vtab.c `sqlite3VtabSavepoint`: the result code of xSavepoint / xRelease / xRollbackTo is all
/// the core takes — the module's `zErrMsg` is not imported (no `sqlite3VtabImportErrmsg`), so
/// the statement fails with `sqlite3ErrStr(rc)`.
#[cold]
fn vtab_savepoint_hook_error(mut e: sqliters_types::SqliteError) -> sqliters_types::SqliteError {
    e.message = e.code.as_str().to_owned();
    e
}

/// Invokes `VirtualTable::savepoint` on all virtual tables participating in the current transaction.
pub fn vtab_savepoint_all(ctx: &mut ExecContext<'_>, idx: usize) -> Result<()> {
    let idx = idx.wrapping_sub(vtab_tx_savepoint_offset(ctx));
    let active = ctx.inner.db_set.vtab_registry_mut().take_active_tx_vtabs();
    let mut result = Ok(());
    for (_, id, db_name, table_name) in &active {
        let mut vt = match ctx
            .inner.db_set
            .vtab_registry_mut()
            .checkout_vtab_by_id(*id, table_name)
        {
            Ok(vt) => vt,
            // The module is inside one of its own callbacks (xUpdate running "SAVEPOINT x"): C
            // calls its xSavepoint/xRelease re-entrantly, and FTS3 answers that with
            // bIgnoreSavepoint (fts3_write.c:4633, fts3.c:4012). A Rust module cannot be
            // entered while it is borrowed, so the call is skipped.
            Err(e) if e.code == ErrorCode::Locked => continue,
            Err(e) => {
                result = Err(e);
                break;
            }
        };
        let res = {
            let mut host_ctx = CoreVTabHostContext::new(ctx, db_name, table_name);
            catch_callback_panic("vtab xSavepoint", || vt.savepoint(&mut host_ctx, idx))
                .map_err(vtab_savepoint_hook_error)
        };
        ctx.inner.db_set.vtab_registry_mut().restore_vtab_by_id(*id, vt);
        if let Err(e) = res {
            result = Err(e);
            break;
        }
    }
    ctx.inner.db_set.vtab_registry_mut().recycle_tx_vtab_names(active);
    result
}

/// Invokes `VirtualTable::release` on all virtual tables participating in the current transaction.
pub fn vtab_release_all(ctx: &mut ExecContext<'_>, idx: usize) -> Result<()> {
    // The statement savepoint being released is already closed on the pagers: a write a
    // module makes from xRelease must not reopen it.
    if ctx.stmt_tx.stmt_sp_slot == Some(idx) {
        ctx.stmt_tx.stmt_sp_slot = None;
    }
    let idx = idx.wrapping_sub(vtab_tx_savepoint_offset(ctx));
    let active = ctx.inner.db_set.vtab_registry_mut().take_active_tx_vtabs();
    let mut result = Ok(());
    for (_, id, db_name, table_name) in &active {
        let mut vt = match ctx
            .inner.db_set
            .vtab_registry_mut()
            .checkout_vtab_by_id(*id, table_name)
        {
            Ok(vt) => vt,
            // The module is inside one of its own callbacks (xUpdate running "SAVEPOINT x"): C
            // calls its xSavepoint/xRelease re-entrantly, and FTS3 answers that with
            // bIgnoreSavepoint (fts3_write.c:4633, fts3.c:4012). A Rust module cannot be
            // entered while it is borrowed, so the call is skipped.
            Err(e) if e.code == ErrorCode::Locked => continue,
            Err(e) => {
                result = Err(e);
                break;
            }
        };
        let res = {
            let mut host_ctx = CoreVTabHostContext::new(ctx, db_name, table_name);
            catch_callback_panic("vtab xRelease", || vt.release(&mut host_ctx, idx))
                .map_err(vtab_savepoint_hook_error)
        };
        ctx.inner.db_set.vtab_registry_mut().restore_vtab_by_id(*id, vt);
        if let Err(e) = res {
            result = Err(e);
            break;
        }
    }
    ctx.inner.db_set.vtab_registry_mut().recycle_tx_vtab_names(active);
    result
}

/// Invokes `VirtualTable::rollback_to` on all virtual tables participating in the current transaction.
pub fn vtab_rollback_to_all(ctx: &mut ExecContext<'_>, idx: usize) -> Result<()> {
    let idx = idx.wrapping_sub(vtab_tx_savepoint_offset(ctx));
    let active = ctx.inner.db_set.vtab_registry().active_tx_instances();
    for (id, db_name, table_name) in active {
        let mut vt = match ctx
            .inner.db_set
            .vtab_registry_mut()
            .checkout_vtab_by_id(id, &table_name)
        {
            Ok(vt) => vt,
            // (as in vtab_savepoint_all: a module inside its own callback is not re-entered)
            Err(e) if e.code == ErrorCode::Locked => continue,
            Err(e) => return Err(e),
        };
        let res = {
            let mut host_ctx = CoreVTabHostContext::new(ctx, &db_name, &table_name);
            catch_callback_panic("vtab xRollbackTo", || vt.rollback_to(&mut host_ctx, idx))
                .map_err(vtab_savepoint_hook_error)
        };
        ctx.inner.db_set.vtab_registry_mut().restore_vtab_by_id(id, vt);
        res?;
    }
    Ok(())
}

/// C never writes a module's pending data out because some SQL statement is about to read:
/// what FTS5 holds in its pending-terms hash stays there until one of FTS5's own flush points
/// (xSync, xSavepoint, a nested xRelease, `sqlite3Fts5IndexBeginWrite`). Kept as the single
/// place the former call sites go through.
#[inline]
pub fn vtab_flush_shadow_all(_ctx: &mut ExecContext<'_>) -> Result<()> {
    Ok(())
}

/// `fts5VocabOpenMethod` -> `sqlite3Fts5FlushToDisk(pFts5)`: a cursor on an `fts5vocab` table
/// writes the pending data of the FTS5 table it describes (and of no other table) to disk.
pub fn vtab_flush_one(ctx: &mut ExecContext<'_>, target_db: &str, target_tbl: &str) -> Result<()> {
    // (With nothing pending the flush writes nothing; C still runs it on every cursor open.)
    if ctx
        .inner.db_set
        .vtab_registry()
        .get_connected(target_db, target_tbl)
        .is_none()
    {
        return Ok(());
    }
    let Ok(mut vt) = ctx
        .inner.db_set
        .vtab_registry_mut()
        .checkout_vtab_instance(target_db, target_tbl)
    else {
        return Ok(());
    };
    let res = {
        let mut host_ctx = CoreVTabHostContext::new(ctx, target_db, target_tbl);
        catch_callback_panic("vtab flush_before_shadow_access", || {
            vt.flush_before_shadow_access(&mut host_ctx)
        })
    };
    ctx.inner.db_set
        .vtab_registry_mut()
        .restore_vtab(target_db, target_tbl, vt);
    res
}

// ============================================================================
// Built-in `dbstat` Virtual Table (`sqlite/src/dbstat.c`)
// ============================================================================

const DBSTAT_SCHEMA: &str = "CREATE TABLE x(\
    name TEXT,\
    path TEXT,\
    pageno INTEGER,\
    pagetype TEXT,\
    ncell INTEGER,\
    payload INTEGER,\
    unused INTEGER,\
    mx_payload INTEGER,\
    pgoffset INTEGER,\
    pgsize INTEGER,\
    schema TEXT HIDDEN,\
    aggregate BOOLEAN HIDDEN\
)";

/// Built-in `dbstat` virtual table module (`VTabRiskFlags::DirectOnly`).
#[derive(Debug, Default, Clone, Copy)]
pub struct DbStatModule;

impl VirtualTableModule for DbStatModule {
    fn name(&self) -> &str {
        "dbstat"
    }

    fn risk_flags(&self) -> VTabRiskFlags {
        VTabRiskFlags::DirectOnly
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    /// (`dbstat` has no `xUpdate`)
    fn is_read_only(&self) -> bool {
        true
    }

    fn is_eponymous_only(&self) -> bool {
        false
    }

    fn create(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        self.connect(ctx, args)
    }

    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        // statConnect: the first argument names the database (sqlite3FindDb on the token),
        // else it is main (iDb 0); further arguments are ignored.
        let default_schema = match args.first() {
            Some(raw) => {
                let name = dequote(raw.trim());
                let found = ctx
                    .query_sql("SELECT name FROM pragma_database_list WHERE name = ?1 COLLATE NOCASE", &[Value::Text(name.clone())])
                    .ok()
                    .and_then(|rows| rows.into_iter().next())
                    .and_then(|r| r.into_iter().next())
                    .map(|v| v.to_text_lossy());
                match found {
                    Some(n) => Some(n),
                    None => {
                        return Err(SqliteError::new(ErrorCode::Error, format!("no such database: {raw}")));
                    }
                }
            }
            // "zDb" stays NULL: the main database (trunk 5af112c keeps the schema by name)
            None => None,
        };
        ctx.declare_vtab(DBSTAT_SCHEMA)?;
        let _ = ctx.set_vtab_config(VTabConfigOption::DirectOnly);
        Ok(Box::new(DbStatTable { default_schema }))
    }
}

#[derive(Debug)]
struct DbStatTable {
    /// `StatTable.zDb` (trunk 5af112c): the schema named when the table was created, by name
    /// (DETACH can renumber schemas); None means "main"
    default_schema: Option<String>,
}

impl VirtualTable for DbStatTable {
    /// `statBestIndex()` of dbstat.c (3.54.1), used by the port of C's code generator; the
    /// engine's executor plans with [`Self::best_index`].
    fn best_index_calls(&self, info: &mut VTabIndexInfo, calls: &mut dyn sqliters_types::VTabIndexInfoCalls) -> Result<()> {
        stat_best_index(info, Some(calls))
    }

    /// The core's executor plans with C's statBestIndex too.
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        stat_best_index(info, None)
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(DbStatCursor {
            default_schema: self.default_schema.clone(),
            rows: Vec::new(),
            pos: 0,
            pending_error: None,
        }))
    }
}

/// `statBestIndex()` of dbstat.c (3.54.1): idxNum 0x01 schema= (omitted), 0x02 name=,
/// 0x04 aggregate=, 0x08 ORDER BY name[, path] consumed; the arguments in that order.
fn stat_best_index(info: &mut VTabIndexInfo, mut calls: Option<&mut dyn sqliters_types::VTabIndexInfoCalls>) -> Result<()> {
        let mut i_schema = None;
        let mut i_name = None;
        let mut i_agg = None;

        // Look for a valid schema=? constraint. If found, change the idxNum to 1 and request
        // the value of that constraint be sent to xFilter. And lower the cost estimate to
        // encourage the constrained version to be used.
        for (i, c) in info.constraints.iter().enumerate() {
            if c.op != VTabConstraintOp::Eq {
                continue;
            }
            if !c.usable {
                // Force DBSTAT table should always be the right-most table in a join
                return Err(SqliteError::new(ErrorCode::Constraint, "unusable dbstat constraint"));
            }
            match c.i_column {
                // (trunk fbc8069) "const char *zColl = sqlite3_vtab_collation(pIdxInfo, i);
                // if( zColl && sqlite3StrICmp(zColl, sqlite3StrBINARY)==0 ) iName = i;"
                0 => {
                    let z_coll = calls.as_mut().map_or_else(|| "BINARY".to_owned(), |c| c.collation(i));
                    if z_coll.eq_ignore_ascii_case("BINARY") {
                        i_name = Some(i);
                    }
                }
                10 => {
                    // 11f44a0: schema names are matched without regard to case, so the
                    // constraint is only used with collation BINARY or NOCASE.
                    let z_coll = calls.as_mut().map_or_else(|| "BINARY".to_owned(), |c| c.collation(i));
                    if z_coll.eq_ignore_ascii_case("BINARY") || z_coll.eq_ignore_ascii_case("NOCASE") {
                        i_schema = Some(i);
                    }
                }
                11 => i_agg = Some(i),    // aggregate
                _ => {}
            }
        }
        let mut i = 0usize;
        if let Some(k) = i_schema {
            i += 1;
            info.constraint_usage[k].argv_index = i;
            info.constraint_usage[k].omit = true;
            info.idx_num |= 0x01;
        }
        if let Some(k) = i_name {
            i += 1;
            info.constraint_usage[k].argv_index = i;
            info.idx_num |= 0x02;
        }
        if let Some(k) = i_agg {
            i += 1;
            info.constraint_usage[k].argv_index = i;
            info.idx_num |= 0x04;
        }
        info.estimated_cost = 1.0;

        // Records are always returned in ascending order of (name, path). If this will satisfy
        // the client, set the orderByConsumed flag so that SQLite does not do an external sort.
        let ob = &info.order_by;
        if (ob.len() == 1 && ob[0].i_column == 0 && !ob[0].desc)
            || (ob.len() == 2 && ob[0].i_column == 0 && !ob[0].desc && ob[1].i_column == 1 && !ob[1].desc)
        {
            info.order_by_consumed = true;
            info.idx_num |= 0x08;
        }
        info.idx_flags |= sqliters_types::SQLITE_INDEX_SCAN_HEX;
        Ok(())
    }


#[derive(Debug)]
struct DbStatCursor {
    default_schema: Option<String>,
    /// the rows of the scan (`statColumn()` values) and their rowids
    rows: Vec<(Vec<Value>, i64)>,
    pos: usize,
    /// the error `statNext()` returns after the last row
    pending_error: Option<SqliteError>,
}

impl DbStatCursor {
    /// `sqlite3FindDbName()`: the name of the attached database `name` (case-insensitive;
    /// the last match wins, and "main" names the first).
    fn find_db_name(ctx: &mut dyn VTabHostContext, name: &str) -> Option<String> {
        let rows = ctx.query_sql("SELECT seq, name FROM pragma_database_list", &[]).ok()?;
        let dbs: Vec<(i64, String)> =
            rows.into_iter().map(|r| (r[0].to_integer_lossy(), r[1].to_text_lossy())).collect();
        dbs.iter()
            .rev()
            .find(|(seq, n)| n.eq_ignore_ascii_case(name) || (*seq == 0 && name.eq_ignore_ascii_case("main")))
            .map(|(_, n)| n.clone())
    }
}

impl VirtualCursor for DbStatCursor {
    /// `statFilter()` of dbstat.c with the plan of `statBestIndex()` (idxNum 0x01 schema=,
    /// 0x02 name=, 0x04 aggregate=, 0x08 ORDER BY name; the arguments in that order), then
    /// `statNext()` over each b-tree its query lists (the core walks one b-tree per call).
    fn filter_c(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
        _in_lists: &[Option<Vec<Value>>],
    ) -> Result<()> {
        self.rows.clear();
        self.pos = 0;
        self.pending_error = None;
        let mut i_arg = 0usize;
        let schema = if idx_num & 0x01 != 0 {
            // "pCsr->iDb = sqlite3FindDbName(pTab->db, zDbase); if( pCsr->iDb<0 ){ isEof }"
            let v = args.get(i_arg).cloned().unwrap_or(Value::Null);
            i_arg += 1;
            if v.is_null() {
                return Ok(());
            }
            match Self::find_db_name(ctx, &v.to_text_lossy()) {
                Some(n) => n,
                None => return Ok(()),
            }
        } else if let Some(z_db) = &self.default_schema {
            // (trunk 5af112c) "pCsr->iDb = sqlite3FindDbName(pTab->db, pTab->zDb); if( iDb<0 )
            // ... "no such database: %s" ... return SQLITE_ERROR"
            match Self::find_db_name(ctx, z_db) {
                Some(n) => n,
                None => return Err(SqliteError::new(ErrorCode::Error, format!("no such database: {z_db}"))),
            }
        } else {
            "main".to_owned()
        };
        let mut z_name: Option<String> = None;
        if idx_num & 0x02 != 0 {
            let v = args.get(i_arg).cloned().unwrap_or(Value::Null);
            i_arg += 1;
            if !v.is_null() {
                z_name = Some(v.to_text_lossy());
            }
        }
        // "pCsr->isAgg = sqlite3_value_double(argv[iArg++])!=0.0;"
        let is_agg = idx_num & 0x04 != 0 && args.get(i_arg).is_some_and(|v| v.to_real_lossy() != 0.0);
        let mut sql = format!(
            "SELECT * FROM (SELECT 'sqlite_schema' AS name,1 AS rootpage,'table' AS type UNION ALL SELECT name,rootpage,type FROM \"{}\".sqlite_schema WHERE rootpage!=0)",
            schema.replace('"', "\"\"")
        );
        if let Some(n) = &z_name {
            sql.push_str(&format!("WHERE name='{}'", n.replace('\'', "''")));
        }
        if idx_num & 0x08 != 0 {
            sql.push_str(" ORDER BY name");
        }
        let roots = ctx.query_sql(&sql, &[])?;
        'roots: for r in roots {
            let name = r.first().cloned().unwrap_or(Value::Null);
            // (u32)sqlite3_column_int64(pCsr->pStmt, 1)
            let root = r.get(1).map_or(0, Value::to_integer_lossy) as u32;
            let i_db = ctx.find_db_name(&schema).unwrap_or(0);
            for w in ctx.dbstat_btree_rows(i_db, root, is_agg)? {
                match w.first().map(Value::to_text_lossy).as_deref() {
                    Some("row") => {
                        let mut row = Vec::with_capacity(12);
                        row.push(name.clone());
                        row.extend_from_slice(&w[1..10]);
                        row.push(Value::Text(schema.clone()));
                        row.push(Value::Integer(i64::from(is_agg)));
                        self.rows.push((row, w[10].to_integer_lossy()));
                    }
                    Some("error") => {
                        let code = ErrorCode::from_raw_primary(w[2].to_integer_lossy() as i32);
                        self.pending_error = Some(SqliteError::new(code, w[1].to_text_lossy()));
                        break 'roots;
                    }
                    // an empty database: the scan ends
                    _ => break 'roots,
                }
            }
        }
        if self.rows.is_empty()
            && let Some(e) = self.pending_error.take()
        {
            return Err(e);
        }
        Ok(())
    }

    fn filter(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        self.filter_c(ctx, idx_num, idx_str, args, &[])
    }

    fn next(&mut self) -> Result<()> {
        if self.pos < self.rows.len() {
            self.pos += 1;
        }
        if self.pos >= self.rows.len()
            && let Some(e) = self.pending_error.take()
        {
            return Err(e);
        }
        Ok(())
    }

    fn eof(&self) -> bool {
        self.pos >= self.rows.len()
    }

    fn column(&self, col_idx: usize) -> Result<Value> {
        Ok(self.rows.get(self.pos).and_then(|(r, _)| r.get(col_idx).cloned()).unwrap_or(Value::Null))
    }

    /// `statRowid()`: the page number (the last page seen, for an aggregate row)
    fn rowid(&self) -> Result<i64> {
        Ok(self.rows.get(self.pos).map_or(0, |(_, rowid)| *rowid))
    }
}

/// The columns of a row of the dbstat walk ([`dbstat_btree_rows`]).
pub const DBSTAT_WALK_COLUMNS: [&str; 11] =
    ["kind", "path", "pageno", "pagetype", "ncell", "payload", "unused", "mx_payload", "pgoffset", "pgsize", "rowid"];

/// `DBSTAT_PAGE_PADDING_BYTES`: zero bytes after each page copy, so decoding a corrupt
/// page never reads past its buffer.
const DBSTAT_PAGE_PADDING_BYTES: usize = 256;

/// `StatCell`: size information for one cell of a b-tree page.
#[derive(Default)]
struct StatCell {
    n_local: i64,
    i_child_pg: u32,
    a_ovfl: Vec<u32>,
    n_last_ovfl: i64,
    i_ovfl: usize,
}

/// `StatPage`: one page on the path to the current page.
#[derive(Default)]
struct StatPage {
    i_pgno: u32,
    a_pg: Vec<u8>,
    i_cell: usize,
    z_path: String,
    flags: u8,
    n_cell: usize,
    n_unused: i64,
    a_cell: Vec<StatCell>,
    i_right_child_pg: u32,
    n_mx_payload: i32,
}

/// The walk of one b-tree by `statNext()` (the cursor's per-btree state and values).
struct StatWalk {
    is_agg: bool,
    pgsz: i64,
    n_usable: i64,
    db_size: u32,
    a_page: Vec<StatPage>,
    i_page: isize,
    root: Option<u32>,
    i_pageno: u32,
    z_path: Option<String>,
    z_pagetype: &'static str,
    n_page: i64,
    n_cell: i64,
    n_mx_payload: i32,
    n_unused: i64,
    n_payload: i64,
    i_offset: i64,
    sz_page: i64,
}

fn get2byte(a: &[u8], off: usize) -> usize {
    (usize::from(a.get(off).copied().unwrap_or(0)) << 8) | usize::from(a.get(off + 1).copied().unwrap_or(0))
}

fn get4byte(a: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([0, 1, 2, 3].map(|i| a.get(off + i).copied().unwrap_or(0)))
}

/// `sqlite3GetVarint()` over a padded buffer: (value, bytes read).
fn stat_get_varint(a: &[u8], off: usize) -> (u64, usize) {
    let byte = |i: usize| u64::from(a.get(off + i).copied().unwrap_or(0));
    let mut v: u64 = 0;
    for i in 0..8 {
        let b = byte(i);
        v = (v << 7) | (b & 0x7f);
        if b & 0x80 == 0 {
            return (v, i + 1);
        }
    }
    ((v << 8) | byte(8), 9)
}

/// `getVarint32()`: a value too large for 32 bits reads as 0xffffffff.
fn stat_get_varint32(a: &[u8], off: usize) -> (u32, usize) {
    let (v, n) = stat_get_varint(a, off);
    (u32::try_from(v).unwrap_or(u32::MAX), n)
}

/// `getLocalPayload()`
fn stat_local_payload(n_usable: i32, flags: u8, n_total: i32) -> i32 {
    let n_min_local = (n_usable - 12) * 32 / 255 - 23;
    let n_max_local = if flags == 0x0D { n_usable - 35 } else { (n_usable - 12) * 64 / 255 - 23 };
    let n_local = n_min_local.wrapping_add(n_total.wrapping_sub(n_min_local) % (n_usable - 4));
    if n_local > n_max_local { n_min_local } else { n_local }
}

/// `sqlite3PagerGet()` of a page whose content dbstat copies: page 0 and the locking page
/// are corrupt, a page past the end of the database reads as zeros.
fn stat_pager_get(btree: &mut sqliters_btree::Btree, db_size: u32, pgsz: i64, pgno: u32) -> Result<Vec<u8>> {
    let pager = btree.pager_mut();
    if pgno == 0 || pgno == pager.lock_byte_page() {
        return Err(SqliteError::corrupt_bkpt("dbstat page"));
    }
    if pgno > db_size {
        if pgno > pager.mx_pgno() {
            return Err(SqliteError::new(ErrorCode::Full, ErrorCode::Full.as_str()));
        }
        return Ok(vec![0; pgsz as usize]);
    }
    pager.read_page_unchecked(pgno).map(<[u8]>::to_vec)
}

impl StatWalk {
    /// `statGetPage()`
    fn get_page(&mut self, btree: &mut sqliters_btree::Btree, pgno: u32, i: usize) -> Result<()> {
        let mut data = stat_pager_get(btree, self.db_size, self.pgsz, pgno)?;
        data.resize(self.pgsz as usize + DBSTAT_PAGE_PADDING_BYTES, 0);
        self.a_page[i].a_pg = data;
        Ok(())
    }

    /// `statClearPage()`
    fn clear_page(&mut self, i: usize) {
        let a_pg = std::mem::take(&mut self.a_page[i].a_pg);
        self.a_page[i] = StatPage { a_pg, ..StatPage::default() };
    }

    /// `statResetCounts()`
    fn reset_counts(&mut self) {
        self.n_cell = 0;
        self.n_mx_payload = 0;
        self.n_unused = 0;
        self.n_payload = 0;
        self.sz_page = 0;
        self.n_page = 0;
    }

    /// `statSizeAndOffset()` (no ZIPVFS)
    fn size_and_offset(&mut self) {
        self.sz_page += self.pgsz;
        self.i_offset = self.sz_page.wrapping_mul(i64::from(self.i_pageno.wrapping_sub(1)));
    }

    /// `statDecodePage()`
    fn decode_page(&mut self, btree: &mut sqliters_btree::Btree, ip: usize) -> Result<()> {
        let sz_page = self.pgsz as usize;
        let n_usable = self.n_usable as i32;
        let (db_size, pgsz) = (self.db_size, self.pgsz);
        let p = &mut self.a_page[ip];
        let a_data_owned = p.a_pg.clone();
        let a_data = &a_data_owned[..];
        let hdr = if p.i_pgno == 1 { 100 } else { 0 };
        p.flags = a_data[hdr];
        let corrupt = |p: &mut StatPage| {
            p.flags = 0;
            p.n_cell = 0;
            p.a_cell.clear();
            Ok(())
        };
        let (is_leaf, mut n_hdr) = match p.flags {
            0x0A | 0x0D => (true, 8usize),
            0x05 | 0x02 => (false, 12usize),
            _ => return corrupt(p),
        };
        if p.i_pgno == 1 {
            n_hdr += 100;
        }
        p.n_cell = get2byte(a_data, hdr + 3);
        p.n_mx_payload = 0;
        // (trunk 9b0f74e) "nUnused = get2byte(&aHdr[5]); if( nUnused==0 ) nUnused = 65536;"
        let mut n_unused = get2byte(a_data, hdr + 5) as i64;
        if n_unused == 0 {
            n_unused = 65536;
        }
        n_unused -= n_hdr as i64 + 2 * p.n_cell as i64;
        n_unused += i64::from(a_data[hdr + 7]);
        let mut i_off = get2byte(a_data, hdr + 1);
        while i_off != 0 {
            if i_off >= sz_page {
                return corrupt(p);
            }
            n_unused += get2byte(a_data, i_off + 2) as i64;
            let i_next = get2byte(a_data, i_off);
            if i_next < i_off + 4 && i_next > 0 {
                return corrupt(p);
            }
            i_off = i_next;
        }
        p.n_unused = n_unused;
        p.i_right_child_pg = if is_leaf { 0 } else { get4byte(a_data, hdr + 8) };

        if p.n_cell > 0 {
            let mut cells: Vec<StatCell> = Vec::with_capacity(p.n_cell + 1);
            let flags = p.flags;
            for i in 0..p.n_cell {
                let mut cell = StatCell::default();
                let mut i_off = get2byte(a_data, n_hdr + i * 2);
                if i_off < n_hdr || i_off >= sz_page {
                    return corrupt(p);
                }
                if !is_leaf {
                    cell.i_child_pg = get4byte(a_data, i_off);
                    i_off += 4;
                }
                if flags != 0x05 {
                    let (n_payload, n) = stat_get_varint32(a_data, i_off);
                    i_off += n;
                    if flags == 0x0D {
                        i_off += stat_get_varint(a_data, i_off).1;
                    }
                    if n_payload > p.n_mx_payload as u32 {
                        p.n_mx_payload = n_payload as i32;
                    }
                    let n_local = stat_local_payload(n_usable, flags, n_payload as i32);
                    if n_local < 0 {
                        return corrupt(p);
                    }
                    cell.n_local = i64::from(n_local);
                    if n_payload > n_local as u32 {
                        let u4 = (n_usable - 4) as u32;
                        let n_ovfl = (n_payload.wrapping_sub(n_local as u32).wrapping_add(u4 - 1) / u4) as usize;
                        if i_off as i64 + i64::from(n_local) + 4 > i64::from(n_usable) || n_payload > 0x7fff_ffff {
                            return corrupt(p);
                        }
                        cell.n_last_ovfl =
                            i64::from(n_payload) - i64::from(n_local) - (n_ovfl as i64 - 1) * i64::from(u4);
                        // (each overflow page number is read from the page before it)
                        cell.a_ovfl.push(get4byte(a_data, i_off + n_local as usize));
                        for _ in 1..n_ovfl {
                            let prev = *cell.a_ovfl.last().unwrap_or(&0);
                            let data = stat_pager_get(btree, db_size, pgsz, prev)?;
                            cell.a_ovfl.push(get4byte(&data, 0));
                        }
                    }
                }
                cells.push(cell);
            }
            cells.push(StatCell::default());
            p.a_cell = cells;
        }
        Ok(())
    }

    /// `statNext()`: `Ok(false)` at the end of the walk.
    fn next(&mut self, btree: &mut sqliters_btree::Btree) -> Result<bool> {
        self.z_path = None;
        loop {
            let rc: Result<()>;
            if self.i_page < 0 {
                // Start measuring space on the next btree
                self.reset_counts();
                let Some(i_root) = self.root.take() else { return Ok(false) };
                if self.db_size == 0 {
                    return Ok(false);
                }
                rc = self.get_page(btree, i_root, 0);
                self.a_page[0].i_pgno = i_root;
                self.a_page[0].i_cell = 0;
                if !self.is_agg {
                    self.a_page[0].z_path = "/".to_owned();
                }
                self.i_page = 0;
                self.n_page = 1;
            } else {
                // Continue analyzing the btree previously started
                let ip = self.i_page as usize;
                if !self.is_agg {
                    self.reset_counts();
                }
                while self.a_page[ip].i_cell < self.a_page[ip].n_cell {
                    let ic = self.a_page[ip].i_cell;
                    while self.a_page[ip].a_cell[ic].i_ovfl < self.a_page[ip].a_cell[ic].a_ovfl.len() {
                        let cell = &self.a_page[ip].a_cell[ic];
                        let i_ovfl = cell.i_ovfl;
                        let last = i_ovfl == cell.a_ovfl.len() - 1;
                        let n_last = cell.n_last_ovfl;
                        self.n_page += 1;
                        self.i_pageno = cell.a_ovfl[i_ovfl];
                        self.size_and_offset();
                        if !last {
                            self.n_payload += self.n_usable - 4;
                        } else {
                            self.n_payload += n_last;
                            self.n_unused += self.n_usable - 4 - n_last;
                        }
                        self.a_page[ip].a_cell[ic].i_ovfl += 1;
                        if !self.is_agg {
                            self.z_pagetype = "overflow";
                            self.z_path = Some(format!("{}{:03x}+{:06x}", self.a_page[ip].z_path, ic, i_ovfl));
                            return Ok(true);
                        }
                    }
                    if self.a_page[ip].i_right_child_pg != 0 {
                        break;
                    }
                    self.a_page[ip].i_cell += 1;
                }
                let p = &self.a_page[ip];
                if p.i_right_child_pg == 0 || p.i_cell > p.n_cell {
                    self.clear_page(ip);
                    self.i_page -= 1;
                    if self.is_agg && self.i_page < 0 {
                        // the end of an aggregate over the whole btree
                        return Ok(true);
                    }
                    continue;
                }
                self.i_page += 1;
                if self.i_page as usize >= self.a_page.len() {
                    return Err(SqliteError::corrupt_bkpt("dbstat depth"));
                }
                let child = if p.i_cell == p.n_cell { p.i_right_child_pg } else { p.a_cell[p.i_cell].i_child_pg };
                let child_path = (!self.is_agg).then(|| format!("{}{:03x}/", p.z_path, p.i_cell));
                self.a_page[ip + 1].i_pgno = child;
                rc = self.get_page(btree, child, ip + 1);
                self.n_page += 1;
                self.a_page[ip + 1].i_cell = 0;
                if let Some(z) = child_path {
                    self.a_page[ip + 1].z_path = z;
                }
                self.a_page[ip].i_cell += 1;
            }

            // the values of the page reached
            rc?;
            let ip = self.i_page as usize;
            self.i_pageno = self.a_page[ip].i_pgno;
            self.decode_page(btree, ip)?;
            self.size_and_offset();
            let p = &self.a_page[ip];
            self.z_pagetype = match p.flags {
                0x05 | 0x02 => "internal",
                0x0D | 0x0A => "leaf",
                _ => "corrupted",
            };
            self.n_cell += p.n_cell as i64;
            self.n_unused += p.n_unused;
            if p.n_mx_payload > self.n_mx_payload {
                self.n_mx_payload = p.n_mx_payload;
            }
            if !self.is_agg {
                self.z_path = Some(p.z_path.clone());
            }
            let n_payload: i64 = p.a_cell.iter().take(p.n_cell).map(|c| c.n_local).sum();
            self.n_payload += n_payload;
            if self.is_agg {
                continue;
            }
            return Ok(true);
        }
    }

    /// The row's columns path..pgsize and its rowid (`statColumn()`, `statRowid()`).
    fn row(&self) -> Vec<Value> {
        let agg = self.is_agg;
        vec![
            Value::Text("row".to_owned()),
            if agg { Value::Null } else { self.z_path.clone().map_or(Value::Null, Value::Text) },
            Value::Integer(if agg { self.n_page } else { i64::from(self.i_pageno) }),
            if agg { Value::Null } else { Value::Text(self.z_pagetype.to_owned()) },
            Value::Integer(self.n_cell),
            Value::Integer(self.n_payload),
            Value::Integer(self.n_unused),
            Value::Integer(i64::from(self.n_mx_payload)),
            if agg { Value::Null } else { Value::Integer(self.i_offset) },
            Value::Integer(self.sz_page),
            Value::Integer(i64::from(self.i_pageno)),
        ]
    }
}

/// The dbstat rows of one b-tree of `db_id` rooted at `root` (`statNext()` from the row of
/// its root page until the walk ends): `[kind, path, pageno, pagetype, ncell, payload,
/// unused, mx_payload, pgoffset, pgsize, rowid]`; kind "row", or a last row "empty" (the
/// database has no pages: the scan ends) or "error" (pageno the code, path the message).
pub fn dbstat_btree_rows(db_set: &mut DatabaseSet, db_id: DatabaseId, root: u32, is_agg: bool) -> Result<Vec<Vec<Value>>> {
    let slot = db_set
        .slot_mut(db_id)
        .ok_or_else(|| SqliteError::new(ErrorCode::Error, "unknown database"))?;
    let pad = |mut r: Vec<Value>| {
        r.resize(DBSTAT_WALK_COLUMNS.len(), Value::Null);
        r
    };
    let Some(ref mut btree) = slot.btree else {
        return Ok(vec![pad(vec![Value::Text("empty".to_owned())])]);
    };
    let need_read_tx = btree.transaction_state() == sqliters_pager::TransactionState::Open;
    if need_read_tx {
        let _ = btree.begin_read();
    }
    let pager = btree.pager();
    let mut walk = StatWalk {
        is_agg,
        pgsz: i64::from(pager.page_size()),
        n_usable: i64::from(pager.usable_size()),
        db_size: pager.page_count(),
        a_page: (0..32).map(|_| StatPage::default()).collect(),
        i_page: -1,
        root: Some(root),
        i_pageno: 0,
        z_path: None,
        z_pagetype: "",
        n_page: 0,
        n_cell: 0,
        n_mx_payload: 0,
        n_unused: 0,
        n_payload: 0,
        i_offset: 0,
        sz_page: 0,
    };
    let mut out = Vec::new();
    if walk.db_size == 0 {
        out.push(pad(vec![Value::Text("empty".to_owned())]));
    }
    while walk.db_size != 0 {
        match walk.next(btree) {
            Ok(true) => out.push(walk.row()),
            Ok(false) => break,
            Err(e) => {
                out.push(pad(vec![
                    Value::Text("error".to_owned()),
                    Value::Text(e.message.clone()),
                    Value::Integer(e.code as i64),
                ]));
                break;
            }
        }
    }
    if need_read_tx {
        let _ = btree.end_read_if_unused();
    }
    Ok(out)
}

// ============================================================================
// Eponymous `pragma_*` Virtual Table Modules (`sqlite/src/pragma.c`)
// ============================================================================

#[derive(Debug, Clone)]
pub struct PragmaVTabModule {
    module_name: String,
    pragma_name: String,
    declare_sql: &'static str,
    visible_cols: usize,
    has_arg: bool,
    has_schema: bool,
    requires_arg: bool,
}

impl PragmaVTabModule {

    /// Checks if `name` is an eponymous `pragma_<name>` module and returns its descriptor.
    pub fn try_for_module_name(name: &str) -> Option<Self> {
        let lower = name.to_ascii_lowercase();
        let pragma_name = lower.strip_prefix("pragma_")?.to_owned();
        let (declare_sql, visible_cols, has_arg, has_schema, requires_arg) = match pragma_name
            .as_str()
        {
            "pragma_list" => ("CREATE TABLE x(name)", 1, false, false, false),
            "function_list" => (
                "CREATE TABLE x(name,builtin,type,enc,narg,flags)",
                6,
                false,
                false,
                false,
            ),
            "module_list" => ("CREATE TABLE x(name)", 1, false, false, false),
            "table_info" => (
                "CREATE TABLE x(cid,name,type,\"notnull\",dflt_value,pk,arg hidden,schema hidden)",
                6,
                true,
                true,
                true,
            ),
            "table_xinfo" => (
                "CREATE TABLE x(cid,name,type,\"notnull\",dflt_value,pk,hidden,arg hidden,schema hidden)",
                7,
                true,
                true,
                true,
            ),
            "index_list" => (
                "CREATE TABLE x(seq,name,\"unique\",origin,partial,arg hidden,schema hidden)",
                5,
                true,
                true,
                true,
            ),
            "index_info" => (
                "CREATE TABLE x(seqno,cid,name,arg hidden,schema hidden)",
                3,
                true,
                true,
                true,
            ),
            "index_xinfo" => (
                "CREATE TABLE x(seqno,cid,name,\"desc\",coll,\"key\",arg hidden,schema hidden)",
                6,
                true,
                true,
                true,
            ),
            "foreign_key_list" => (
                "CREATE TABLE x(id,seq,\"table\",\"from\",\"to\",on_update,on_delete,\"match\",arg hidden,schema hidden)",
                8,
                true,
                true,
                true,
            ),
            // pragma.c PragTyp_STATS (SQLITE_DEBUG only): NeedSchema|Result0|SchemaReq, so a
            // hidden `schema` column and no `arg`
            "stats" if sqliters_types::debug_enabled() => (
                "CREATE TABLE x(tbl,idx,wdth,hght,flgs,schema hidden)",
                5,
                false,
                true,
                false,
            ),
            "database_list" => ("CREATE TABLE x(seq,name,file)", 3, false, false, false),
            "collation_list" => ("CREATE TABLE x(seq,name)", 2, false, false, false),
            "compile_options" => ("CREATE TABLE x(compile_options)", 1, false, false, false),
            "temp_store" => ("CREATE TABLE x(temp_store)", 1, false, false, false),
            "threads" => ("CREATE TABLE x(threads)", 1, false, false, false),
            "encoding" => ("CREATE TABLE x(encoding)", 1, false, false, false),
            "cache_size" => ("CREATE TABLE x(cache_size,schema hidden)", 1, false, true, false),
            "locking_mode" => (
                "CREATE TABLE x(locking_mode,schema hidden)",
                1,
                false,
                true,
                false,
            ),
            "table_list" => (
                "CREATE TABLE x(schema,name,type,ncol,wr,strict,arg hidden)",
                6,
                true,
                false,
                false,
            ),
            "integrity_check" => (
                "CREATE TABLE x(integrity_check,arg hidden,schema hidden)",
                1,
                true,
                true,
                false,
            ),
            "quick_check" => (
                "CREATE TABLE x(quick_check,arg hidden,schema hidden)",
                1,
                true,
                true,
                false,
            ),
            "foreign_key_check" => (
                "CREATE TABLE x(\"table\",rowid,parent,fkid,arg hidden,schema hidden)",
                4,
                true,
                true,
                false,
            ),
            // The other pragmas with a result (PragFlg_Result0|Result1), declared as
            // pragmaVtabConnect does from pragma.h.
            "analysis_limit" => (
                "CREATE TABLE x(\"analysis_limit\")",
                1,
                false,
                false,
                false,
            ),
            "application_id" => (
                "CREATE TABLE x(\"application_id\")",
                1,
                false,
                false,
                false,
            ),
            "auto_vacuum" => (
                "CREATE TABLE x(\"auto_vacuum\",schema HIDDEN)",
                1,
                false,
                true,
                false,
            ),
            "automatic_index" => (
                "CREATE TABLE x(\"automatic_index\")",
                1,
                false,
                false,
                false,
            ),
            "busy_timeout" => (
                "CREATE TABLE x(\"timeout\")",
                1,
                false,
                false,
                false,
            ),
            "cache_spill" => (
                "CREATE TABLE x(\"cache_spill\",schema HIDDEN)",
                1,
                false,
                true,
                false,
            ),
            "cell_size_check" => (
                "CREATE TABLE x(\"cell_size_check\")",
                1,
                false,
                false,
                false,
            ),
            "checkpoint_fullfsync" => (
                "CREATE TABLE x(\"checkpoint_fullfsync\")",
                1,
                false,
                false,
                false,
            ),
            "count_changes" => (
                "CREATE TABLE x(\"count_changes\")",
                1,
                false,
                false,
                false,
            ),
            "data_version" => (
                "CREATE TABLE x(\"data_version\")",
                1,
                false,
                false,
                false,
            ),
            "default_cache_size" => (
                "CREATE TABLE x(\"cache_size\",schema HIDDEN)",
                1,
                false,
                true,
                false,
            ),
            "defer_foreign_keys" => (
                "CREATE TABLE x(\"defer_foreign_keys\")",
                1,
                false,
                false,
                false,
            ),
            "empty_result_callbacks" => (
                "CREATE TABLE x(\"empty_result_callbacks\")",
                1,
                false,
                false,
                false,
            ),
            "foreign_keys" => (
                "CREATE TABLE x(\"foreign_keys\")",
                1,
                false,
                false,
                false,
            ),
            "freelist_count" => (
                "CREATE TABLE x(\"freelist_count\")",
                1,
                false,
                false,
                false,
            ),
            "full_column_names" => (
                "CREATE TABLE x(\"full_column_names\")",
                1,
                false,
                false,
                false,
            ),
            "fullfsync" => (
                "CREATE TABLE x(\"fullfsync\")",
                1,
                false,
                false,
                false,
            ),
            "hard_heap_limit" => (
                "CREATE TABLE x(\"hard_heap_limit\")",
                1,
                false,
                false,
                false,
            ),
            "ignore_check_constraints" => (
                "CREATE TABLE x(\"ignore_check_constraints\")",
                1,
                false,
                false,
                false,
            ),
            "journal_mode" => (
                "CREATE TABLE x(\"journal_mode\",schema HIDDEN)",
                1,
                false,
                true,
                false,
            ),
            "journal_size_limit" => (
                "CREATE TABLE x(\"journal_size_limit\",schema HIDDEN)",
                1,
                false,
                true,
                false,
            ),
            "legacy_alter_table" => (
                "CREATE TABLE x(\"legacy_alter_table\")",
                1,
                false,
                false,
                false,
            ),
            "max_page_count" => (
                "CREATE TABLE x(\"max_page_count\",schema HIDDEN)",
                1,
                false,
                true,
                false,
            ),
            "optimize" => (
                "CREATE TABLE x(\"optimize\",arg HIDDEN)",
                1,
                true,
                false,
                false,
            ),
            "page_count" => (
                "CREATE TABLE x(\"page_count\",schema HIDDEN)",
                1,
                false,
                true,
                false,
            ),
            "page_size" => (
                "CREATE TABLE x(\"page_size\",schema HIDDEN)",
                1,
                false,
                true,
                false,
            ),
            "query_only" => (
                "CREATE TABLE x(\"query_only\")",
                1,
                false,
                false,
                false,
            ),
            "read_uncommitted" => (
                "CREATE TABLE x(\"read_uncommitted\")",
                1,
                false,
                false,
                false,
            ),
            "recursive_triggers" => (
                "CREATE TABLE x(\"recursive_triggers\")",
                1,
                false,
                false,
                false,
            ),
            "reverse_unordered_selects" => (
                "CREATE TABLE x(\"reverse_unordered_selects\")",
                1,
                false,
                false,
                false,
            ),
            "schema_version" => (
                "CREATE TABLE x(\"schema_version\")",
                1,
                false,
                false,
                false,
            ),
            "secure_delete" => (
                "CREATE TABLE x(\"secure_delete\")",
                1,
                false,
                false,
                false,
            ),
            "short_column_names" => (
                "CREATE TABLE x(\"short_column_names\")",
                1,
                false,
                false,
                false,
            ),
            "soft_heap_limit" => (
                "CREATE TABLE x(\"soft_heap_limit\")",
                1,
                false,
                false,
                false,
            ),
            "synchronous" => (
                "CREATE TABLE x(\"synchronous\",schema HIDDEN)",
                1,
                false,
                true,
                false,
            ),
            "trusted_schema" => (
                "CREATE TABLE x(\"trusted_schema\")",
                1,
                false,
                false,
                false,
            ),
            "user_version" => (
                "CREATE TABLE x(\"user_version\")",
                1,
                false,
                false,
                false,
            ),
            "writable_schema" => (
                "CREATE TABLE x(\"writable_schema\")",
                1,
                false,
                false,
                false,
            ),
            _ => return None,
        };
        Some(Self {
            module_name: lower,
            pragma_name,
            declare_sql,
            visible_cols,
            has_arg,
            has_schema,
            requires_arg,
        })
    }
}

impl VirtualTableModule for PragmaVTabModule {
    fn name(&self) -> &str {
        &self.module_name
    }

    /// `pragmaVtabConnect()` does not call `sqlite3_vtab_config()`: the tables are
    /// SQLITE_VTABRISK_Normal (refused inside views and triggers without trusted_schema).
    fn risk_flags(&self) -> VTabRiskFlags {
        VTabRiskFlags::Normal
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    fn is_eponymous_only(&self) -> bool {
        true
    }

    fn create(
        &self,
        _ctx: &mut dyn VTabHostContext,
        _args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        Err(SqliteError::new(
            ErrorCode::Error,
            format!("no such module: {}", self.module_name),
        ))
    }

    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        _args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        ctx.declare_vtab(self.declare_sql)?;
        Ok(Box::new(PragmaVTabTable { spec: self.clone() }))
    }
}

#[derive(Debug)]
struct PragmaVTabTable {
    spec: PragmaVTabModule,
}

impl VirtualTable for PragmaVTabTable {
    /// `pragmaVtabBestIndex()` of pragma.c (3.54.1), used by the port of C's code generator;
    /// the core's executor plans with [`Self::best_index`].
    fn best_index_calls(&self, info: &mut VTabIndexInfo, _calls: &mut dyn sqliters_types::VTabIndexInfoCalls) -> Result<()> {
        // PragmaVtab.iHidden: index of the first hidden column; nHidden: number of hidden
        // columns (the argument, then the schema)
        let i_hidden = self.spec.visible_cols as i32;
        let n_hidden = usize::from(self.spec.has_arg) + usize::from(self.spec.has_schema);
        info.estimated_cost = 1.0;
        if n_hidden == 0 {
            return Ok(());
        }
        let mut seen = [0usize; 2];
        for (i, c) in info.constraints.iter().enumerate() {
            if c.i_column < i_hidden {
                continue;
            }
            if c.op != VTabConstraintOp::Eq {
                continue;
            }
            if !c.usable {
                return Err(SqliteError::new(ErrorCode::Constraint, "unusable pragma constraint"));
            }
            let j = (c.i_column - i_hidden) as usize;
            seen[j] = i + 1;
        }
        if seen[0] == 0 {
            info.estimated_cost = 2_147_483_647.0;
            info.estimated_rows = 2_147_483_647;
            return Ok(());
        }
        let j = seen[0] - 1;
        info.constraint_usage[j].argv_index = 1;
        info.constraint_usage[j].omit = true;
        info.estimated_cost = 20.0;
        info.estimated_rows = 20;
        if seen[1] != 0 {
            let j = seen[1] - 1;
            info.constraint_usage[j].argv_index = 2;
            info.constraint_usage[j].omit = true;
        }
        Ok(())
    }

    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        let arg_col = self.spec.visible_cols as i32;
        let schema_col = (self.spec.visible_cols + usize::from(self.spec.has_arg)) as i32;
        let mut idx_num = 0i32;
        let mut arg_ci = None;
        let mut schema_ci = None;

        for (i, c) in info.constraints.iter().enumerate() {
            if self.spec.has_arg && c.i_column == arg_col {
                if !c.usable {
                    return Err(SqliteError::new(
                        ErrorCode::Constraint,
                        "unusable pragma arg constraint",
                    ));
                }
                if c.op == VTabConstraintOp::Eq {
                    arg_ci = Some(i);
                    idx_num |= 0x01;
                }
            } else if self.spec.has_schema && c.i_column == schema_col {
                if !c.usable {
                    return Err(SqliteError::new(
                        ErrorCode::Constraint,
                        "unusable pragma schema constraint",
                    ));
                }
                if c.op == VTabConstraintOp::Eq {
                    schema_ci = Some(i);
                    idx_num |= 0x02;
                }
            }
        }

        let mut argv_pos = 0usize;
        if let Some(ci) = arg_ci {
            argv_pos += 1;
            info.constraint_usage[ci].argv_index = argv_pos;
            info.constraint_usage[ci].omit = true;
        }
        if let Some(ci) = schema_ci {
            argv_pos += 1;
            info.constraint_usage[ci].argv_index = argv_pos;
            info.constraint_usage[ci].omit = true;
        }

        info.idx_num = idx_num;
        info.estimated_cost = 10.0;
        info.estimated_rows = 10;
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(PragmaVTabCursor {
            spec: self.spec.clone(),
            rows: Vec::new(),
            pos: 0,
            arg_val: Value::Null,
            schema_val: Value::Null,
        }))
    }
}

#[derive(Debug)]
struct PragmaVTabCursor {
    spec: PragmaVTabModule,
    rows: Vec<Vec<Value>>,
    pos: usize,
    arg_val: Value,
    schema_val: Value,
}


const PRAGMA_SQL_PREFIX: &str = "PRAGMA ";

fn quote_string_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

impl VirtualCursor for PragmaVTabCursor {
    /// `pragmaVtabFilter()` of pragma.c with the plan of `pragmaVtabBestIndex()`: idxNum 0,
    /// argv[0] the first hidden column (the argument, or the schema of a pragma without
    /// one), argv[1] the schema.
    fn filter_c(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        _idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
        _in_lists: &[Option<Vec<Value>>],
    ) -> Result<()> {
        let mut eng_idx = 0i32;
        let mut eng_args: Vec<Value> = Vec::new();
        // "j = (pTab->pName->mPragFlg & PragFlg_Result1)!=0 ? 0 : 1;" — azArg[0] the argument,
        // azArg[1] the schema; a NULL value leaves its slot empty
        let mut j = if self.spec.has_arg { 0 } else { 1 };
        for v in args {
            if !v.is_null() {
                if j == 0 {
                    eng_idx |= 0x01;
                } else {
                    eng_idx |= 0x02;
                }
            }
            j += 1;
        }
        let mut j = if self.spec.has_arg { 0 } else { 1 };
        for v in args {
            if !v.is_null() && (j == 0 || (j == 1 && eng_idx & 0x02 != 0)) {
                eng_args.push(v.clone());
            }
            j += 1;
        }
        self.filter(ctx, eng_idx, None, &eng_args)
    }

    fn filter(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        self.rows.clear();
        self.pos = 0;
        self.arg_val = Value::Null;
        self.schema_val = Value::Null;

        let mut arg_pos = 0usize;
        if (idx_num & 0x01) != 0 {
            self.arg_val = args.get(arg_pos).cloned().unwrap_or(Value::Null);
            arg_pos += 1;
        }
        if (idx_num & 0x02) != 0 {
            self.schema_val = args.get(arg_pos).cloned().unwrap_or(Value::Null);
        }

        if self.spec.requires_arg && self.arg_val.is_null() {
            return Ok(());
        }

        let schema = (!self.schema_val.is_null()).then(|| self.schema_val.to_text_lossy());
        let schema_prefix = schema.as_deref()
            .map(|name| format!("{}.", quote_string_literal(name)))
            .unwrap_or_default();

        // pragma.c pragmaVtabFilter: "if( type0<=SQLITE_FLOAT ) sqlite3_str_appendf(&acc, "=%s",
        // pCsr->azArg[0]); else sqlite3_str_appendf(&acc, "=%Q", pCsr->azArg[0]);"
        let pragma_sql = if !self.arg_val.is_null() {
            let arg = self.arg_val.to_text_lossy();
            let arg = if matches!(self.arg_val, Value::Integer(_) | Value::Real(_)) {
                arg
            } else {
                quote_string_literal(&arg)
            };
            format!("{PRAGMA_SQL_PREFIX}{schema_prefix}{}={arg}", self.spec.pragma_name)
        } else {
            format!("{PRAGMA_SQL_PREFIX}{schema_prefix}{}", self.spec.pragma_name)
        };

        self.rows = ctx.query_pragma(&pragma_sql).map_err(|mut error| {
            // pragmaVtabFilter constructs the qualifier with %Q. Preserve that token
            // in the sqlite3TwoPartName diagnostic from the nested PRAGMA.
            if let Some(name) = schema.as_deref()
                && error.code == ErrorCode::Error
                && error.message.strip_prefix("unknown database ") == Some(name)
            {
                error.message = format!("unknown database {}", quote_string_literal(name));
            }
            error
        })?;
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
        let Some(row) = self.rows.get(self.pos) else {
            return Ok(Value::Null);
        };
        if col_idx < self.spec.visible_cols {
            return Ok(row.get(col_idx).cloned().unwrap_or(Value::Null));
        }
        // pragmaVtabColumn(): "int k = i - pTab->iHidden; if( (pTab->pName->mPragFlg &
        // PragFlg_Result1)==0 ) k++; sqlite3_result_text(ctx, pCsr->azArg[k], ...)" (trunk
        // 2439a84: a schema-only pragma reads its schema from azArg[1]); azArg[] holds the
        // text of the arguments
        let text = |v: &Value| if v.is_null() { Value::Null } else { Value::Text(v.to_text_lossy()) };
        if self.spec.has_arg && col_idx == self.spec.visible_cols {
            return Ok(text(&self.arg_val));
        }
        if self.spec.has_schema && col_idx == self.spec.visible_cols + usize::from(self.spec.has_arg) {
            return Ok(text(&self.schema_val));
        }
        Ok(Value::Null)
    }

    fn rowid(&self) -> Result<i64> {
        Ok((self.pos + 1) as i64)
    }
}

/// Complete sorted list of 66 SQLite 3.54.1 pragma names (`PRAGMA pragma_list`).
pub const SQLITE_PRAGMA_LIST: &[&str] = &[
    "analysis_limit",
    "application_id",
    "auto_vacuum",
    "automatic_index",
    "busy_timeout",
    "cache_size",
    "cache_spill",
    "case_sensitive_like",
    "cell_size_check",
    "checkpoint_fullfsync",
    "collation_list",
    "compile_options",
    "count_changes",
    "data_version",
    "database_list",
    "default_cache_size",
    "defer_foreign_keys",
    "empty_result_callbacks",
    "encoding",
    "foreign_key_check",
    "foreign_key_list",
    "foreign_keys",
    "freelist_count",
    "full_column_names",
    "fullfsync",
    "function_list",
    "hard_heap_limit",
    "ignore_check_constraints",
    "incremental_vacuum",
    "index_info",
    "index_list",
    "index_xinfo",
    "integrity_check",
    "journal_mode",
    "journal_size_limit",
    "legacy_alter_table",
    "locking_mode",
    "max_page_count",
    "mmap_size",
    "module_list",
    "optimize",
    "page_count",
    "page_size",
    "pragma_list",
    "query_only",
    "quick_check",
    "read_uncommitted",
    "recursive_triggers",
    "reverse_unordered_selects",
    "schema_version",
    "secure_delete",
    "short_column_names",
    "shrink_memory",
    "soft_heap_limit",
    "synchronous",
    "table_info",
    "table_list",
    "table_xinfo",
    "temp_store",
    "temp_store_directory",
    "threads",
    "trusted_schema",
    "user_version",
    "wal_autocheckpoint",
    "wal_checkpoint",
    "writable_schema",
];

/// Built-in SQLite 3.54.1 functions reported by `PRAGMA function_list`: `(name, type, narg, flags)`.
pub const SQLITE_BUILTIN_FUNCTION_LIST: &[(&str, &str, i64, i64)] = &builtin_function_list();

/// `SQLITE_BUILTIN_FUNCTION_LIST` without the functions of the options this build does not have
/// (the math functions of func.c:3587 are only there with `SQLITE_ENABLE_MATH_FUNCTIONS`).
pub fn enabled_builtin_function_list() -> impl Iterator<Item = &'static (&'static str, &'static str, i64, i64)> {
    SQLITE_BUILTIN_FUNCTION_LIST
        .iter()
        .filter(|f| sqliters_codegen::builtin_gate::builtin_func_enabled(f.0))
}

const fn builtin_function_list() -> [(&'static str, &'static str, i64, i64); 166] {
    use sqliters_codegen::builtin_funcs::BUILTIN_FUNCS;
    use sqliters_codegen::consts::SQLITE_FUNC_INTERNAL;
    use sqliters_types::FunctionFlags;
    const MASK: u32 = FunctionFlags::DETERMINISTIC.0
        | FunctionFlags::DIRECTONLY.0
        | FunctionFlags::SUBTYPE.0
        | FunctionFlags::INNOCUOUS.0;

    // The pinned native dump preserves the sqlite3BuiltinFunctions hash walk.
    // pragmaFunclistLine hides internal functions and inverts SQLITE_FUNC_UNSAFE.
    let mut rows = [("", "", 0, 0); 166];
    let mut builtin = 0;
    let mut row = 0;
    while builtin < BUILTIN_FUNCS.len() {
        let (name, arity, flags, _, aggregate, window) = BUILTIN_FUNCS[builtin];
        if flags & SQLITE_FUNC_INTERNAL == 0 {
            let kind = if window { "w" } else if aggregate { "a" } else { "s" };
            rows[row] = (
                name,
                kind,
                arity as i64,
                ((flags & MASK) ^ FunctionFlags::INNOCUOUS.0) as i64,
            );
            row += 1;
        }
        builtin += 1;
    }
    assert!(row == rows.len());
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NullTable;

    impl VirtualTable for NullTable {
        fn best_index(&self, _info: &mut VTabIndexInfo) -> Result<()> {
            Ok(())
        }

        fn open(&self) -> Result<Box<dyn VirtualCursor>> {
            Err(SqliteError::new(ErrorCode::Error, "no cursor"))
        }
    }

    fn entry(db_name: &str, table_name: &str) -> ConnectedVTabEntry {
        let (table_schema, hidden_cols) =
            parse_declare_vtab_sql(table_name, "CREATE TABLE x(a)").unwrap();
        ConnectedVTabEntry {
            db_name: db_name.to_owned(),
            table_name: table_name.to_owned(),
            module_name: "null".to_owned(),
            module_risk_flags: VTabRiskFlags::Normal,
            is_eponymous: false,
            is_eponymous_only: false,
            is_read_only: false,
            shadow_suffixes: Vec::new(),
            declared: Arc::new(VTabDeclaredSchema {
                table_schema,
                hidden_cols,
                config_risk_flags: None,
                constraint_support: false,
                find_function: false,
                nochange_unread: false,
                uses_all_schemas: false,
                declare_sql: String::new(),
            }),
            state: VTabInstanceState::Available(Box::new(NullTable)),
            in_tx: false,
            tx_seq: 0,
            instance_id: 0,
            busy_addr: 0,
            busy_caps: None,
            busy_best_index_err: None,
            busy_reentrant_err: None,
            busy_best_index_fn: None,
            p4_id: 0,
            stmt_refs: 0,
            unlock_pending: false,
        }
    }

    /// The tables of a transaction are reported in the order in which they joined it, whatever
    /// order the registry's hash map happens to iterate in (every `VTabRegistry` has its own
    /// hash seed, so several registries are tried).
    #[test]
    fn transaction_fan_out_follows_join_order() {
        for round in 0..16usize {
            let mut reg = VTabRegistry::new();
            let names: Vec<String> = (0..24usize)
                .map(|i| format!("T{}", (i * 7 + round) % 24))
                .collect();
            for (i, name) in names.iter().enumerate() {
                reg.insert_connected(entry(if i % 5 == 0 { "temp" } else { "main" }, name));
            }
            assert!(reg.active_tx_vtabs().is_empty());
            assert!(!reg.has_any_in_tx());

            // Join in an order unrelated to the connection order, leaving some tables out.
            let mut want: Vec<(String, String)> = Vec::new();
            for (i, name) in names.iter().enumerate().rev().step_by(2) {
                let db_name = if i % 5 == 0 { "temp" } else { "main" };
                // Lookups are case-insensitive; the stored spelling is reported.
                reg.mark_joined_tx(&db_name.to_ascii_uppercase(), &name.to_ascii_lowercase());
                want.push((db_name.to_owned(), name.clone()));
            }
            assert!(reg.has_any_in_tx());
            assert_eq!(reg.active_tx_vtabs(), want, "round {round}");
            for _ in 0..2 {
                let taken = reg.take_active_tx_vtabs();
                let got: Vec<(String, String)> = taken
                    .iter()
                    .map(|(_, _, db_name, table_name)| (db_name.clone(), table_name.clone()))
                    .collect();
                assert_eq!(got, want, "round {round}");
                reg.recycle_tx_vtab_names(taken);
            }

            // A table that leaves the transaction and joins the next one goes to the back.
            let (first_db, first_name) = want.remove(0);
            reg.get_connected_mut(&first_db, &first_name).unwrap().in_tx = false;
            assert_eq!(reg.active_tx_vtabs(), want, "round {round}");
            reg.mark_joined_tx(&first_db, &first_name);
            want.push((first_db, first_name));
            assert_eq!(reg.active_tx_vtabs(), want, "round {round}");
            let taken = reg.take_active_tx_vtabs();
            let got: Vec<(String, String)> = taken
                .iter()
                .map(|(_, _, db_name, table_name)| (db_name.clone(), table_name.clone()))
                .collect();
            assert_eq!(got, want, "round {round}");
            reg.recycle_tx_vtab_names(taken);

            // Unknown tables do not consume a position.
            reg.mark_joined_tx("main", "no_such_table");
            assert_eq!(reg.active_tx_vtabs(), want, "round {round}");
        }
    }

    /// A table object that records its xDisconnect calls in a shared log.
    struct LoggedTable(u32, Arc<std::sync::Mutex<Vec<u32>>>);

    impl VirtualTable for LoggedTable {
        fn best_index(&self, _info: &mut VTabIndexInfo) -> Result<()> {
            Ok(())
        }

        fn open(&self) -> Result<Box<dyn VirtualCursor>> {
            Err(SqliteError::new(ErrorCode::Error, "no cursor"))
        }

        fn disconnect(&mut self) -> Result<()> {
            self.1.lock().unwrap().push(self.0);
            Ok(())
        }
    }

    fn logged(
        db_name: &str,
        table_name: &str,
        tag: u32,
        log: &Arc<std::sync::Mutex<Vec<u32>>>,
    ) -> ConnectedVTabEntry {
        ConnectedVTabEntry {
            state: VTabInstanceState::Available(Box::new(LoggedTable(tag, log.clone()))),
            ..entry(db_name, table_name)
        }
    }

    /// The instance a schema clear retires is disconnected once the statements that hold it
    /// are finalized, or prepared again for the instance connected anew (after it).
    #[test]
    fn retired_instance_waits_for_the_statements_that_hold_it() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut reg = VTabRegistry::new();
        let old = reg.insert_connected(logged("main", "e", 1, &log));
        for handle in [10, 11] {
            reg.enter_stmt(Some(handle));
            reg.note_stmt_ref(old);
            reg.note_stmt_ref(old);
        }
        reg.enter_stmt(None);
        reg.retire_schemas(None);
        assert!(log.lock().unwrap().is_empty());
        reg.release_stmt(10);
        assert!(log.lock().unwrap().is_empty());
        // Statement 11 is prepared again: the new program connects instance 2 first.
        let (program, prev) = reg.begin_program();
        assert_eq!(prev, None);
        let new = reg.insert_connected(logged("main", "e", 2, &log));
        reg.note_stmt_ref(new);
        reg.enter_stmt(prev);
        assert!(log.lock().unwrap().is_empty());
        reg.adopt_program(program, 11);
        assert_eq!(*log.lock().unwrap(), [1]);
        reg.release_stmt(11);
        assert_eq!(*log.lock().unwrap(), [1]);
        assert!(reg.get_connected("main", "e").is_some());
        // An unheld instance goes with the schema clear itself.
        reg.retire_schemas(Some(&["main".to_owned()]));
        assert_eq!(*log.lock().unwrap(), [1, 2]);
    }

    /// DETACH leaves the schema reference until the next sqlite3VtabUnlockList; a statement
    /// that holds the instance keeps it after that.
    #[test]
    fn detached_instance_waits_for_the_next_unlock() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut reg = VTabRegistry::new();
        reg.insert_connected(logged("aux", "a", 1, &log));
        let held = reg.insert_connected(logged("aux", "b", 2, &log));
        reg.insert_connected(logged("main", "c", 3, &log));
        reg.enter_stmt(Some(7));
        reg.note_stmt_ref(held);
        reg.enter_stmt(None);
        reg.retire_detached("AUX");
        assert!(log.lock().unwrap().is_empty());
        assert!(reg.get_connected("aux", "a").is_none());
        reg.unlock_pending();
        assert_eq!(*log.lock().unwrap(), [1]);
        reg.release_stmt(7);
        assert_eq!(*log.lock().unwrap(), [1, 2]);
        assert!(reg.get_connected("main", "c").is_some());
    }

    /// An instance still registered under the name of a table connected anew is disconnected
    /// (once nothing holds it), not dropped.
    #[test]
    fn replaced_instance_is_disconnected() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut reg = VTabRegistry::new();
        let first = reg.insert_connected(logged("main", "e", 1, &log));
        reg.enter_stmt(Some(3));
        reg.note_stmt_ref(first);
        reg.enter_stmt(None);
        reg.insert_connected(logged("main", "E", 2, &log));
        assert!(log.lock().unwrap().is_empty());
        reg.release_stmt(3);
        assert_eq!(*log.lock().unwrap(), [1]);
        reg.insert_connected(logged("main", "e", 3, &log));
        assert_eq!(*log.lock().unwrap(), [1, 2]);
        reg.disconnect_all();
        assert_eq!(*log.lock().unwrap(), [1, 2, 3]);
    }
}
