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
    Expr, FromClause, InsertSource, JoinConstraint, PragmaValue, QualifiedName,
    ResultColumn, SelectCore, SelectStmt, Stmt, TableOrSubquery, TriggerStep, WindowRef, dequote,
    parse_one,
};
use sqliters_types::{
    DatabaseId, ErrorCode, Result, SqliteError, VTabConfigOption, VTabConflictMode,
    VTabConstraintOp, VTabHostContext, VTabIndexInfo, VTabRiskFlags, VTabUpdateOperation, Value,
    VirtualCursor, VirtualTable, VirtualTableModule,
};

use crate::db_set::{DatabaseSet, RelationRef};
use crate::exec_ctx::{ExecContext, StmtTxTracker};
pub use crate::execution_context::catch_callback_panic;
use crate::schema::{ColumnSchema, TableSchema, build_table_schema_from_ast};
use crate::trigger::TriggerEventKind;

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

/// Parses a `CREATE TABLE ...` declaration passed to `declare_vtab`.
pub fn parse_declare_vtab_sql(
    table_name: &str,
    create_table_sql: &str,
) -> Result<(TableSchema, Vec<bool>)> {
    if create_table_sql.trim().is_empty() {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "vtable constructor did not declare schema",
        ));
    }
    if !sqliters_codegen::vtab::has_declare_vtab_prefix(create_table_sql) {
        return Err(SqliteError::new(ErrorCode::Error, "syntax error"));
    }
    // sqlite3_declare_vtab forwards the nested parser's message after checking the prefix.
    let parsed = parse_one(create_table_sql)
        .map_err(|err| SqliteError::new(ErrorCode::Error, err.message))?;
    let mut ct = match parsed {
        (Some(Stmt::CreateTable(ct)), tail) => {
            if !tail.trim().is_empty() {
                return Err(SqliteError::new(ErrorCode::Error, "syntax error"));
            }
            ct
        }
        (Some(Stmt::CreateTableAs { .. }), _) => {
            return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
        }
        _ => return Err(SqliteError::new(ErrorCode::Error, "syntax error")),
    };
    let mut hidden_cols = Vec::with_capacity(ct.columns.len());
    for cdef in &mut ct.columns {
        let raw_trimmed = cdef.type_name.trim();
        let pre_std = match raw_trimmed.to_ascii_uppercase().as_str() {
            "TEXT" | "INT" | "INTEGER" | "REAL" | "BLOB" | "NUM" => {
                raw_trimmed.to_ascii_uppercase()
            }
            _ => cdef.type_name.clone(),
        };
        let (cleaned, is_hidden) = strip_hidden_from_type_name(&pre_std);
        cdef.type_name = cleaned;
        hidden_cols.push(is_hidden);
    }
    let (mut tbl, _) = build_table_schema_from_ast(&ct, 0)?;
    // The standard-type spelling was decided above on the type as declared (before the
    // HIDDEN keyword was removed): "b integer hidden" stays "integer", like in C.
    for (col, cdef) in tbl.columns.iter_mut().zip(&ct.columns) {
        col.type_name.clone_from(&cdef.type_name);
    }
    tbl.name = table_name.to_owned();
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

const MAX_SUB_SQL_CACHE_ENTRIES: usize = 128;

/// Up to this many distinct connected table names, [`VTabRegistry`] lookups scan the keys
/// instead of hashing the requested name.
const SMALL_REGISTRY_SCAN_LIMIT: usize = 4;

/// Cached parse outcome for internal `VTabHostContext` sub-SQL.
pub enum CachedSubSql {
    Empty,
    Single(Arc<Stmt>),
    Multi,
}

struct RegisteredModule {
    name: String,
    implementation: Arc<dyn VirtualTableModule>,
    automatic_pragma: bool,
}

/// Per-connection registry of virtual table modules and connected virtual table instances.
pub struct VTabRegistry {
    modules: BTreeMap<String, RegisteredModule>,
    module_order: sqliters_codegen::trigger::CHash<()>,
    connected: HashMap<String, Vec<ConnectedVTabEntry>>,
    sub_sql_cache: HashMap<String, Arc<Stmt>>,
    /// The programs of the modules' own statements (C: the statements a module prepares once
    /// and keeps, e.g. fts5's and rtree's), with the key of the connection state they were
    /// coded in ([`crate::cgen::nested_prepare_key`]).
    module_programs: HashMap<String, (u64, Arc<sqliters_vdbe::vdbeaux::Program>)>,
    /// The machine of each kept program, reset and reused by the next call (C: the kept
    /// statement's `Vdbe`, `sqlite3_reset()` then `sqlite3_step()`).
    module_vms: HashMap<String, sqliters_vdbe::vdbe::Vdbe>,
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
    /// Recycled record buffer of the direct shadow-table writes (carries no state).
    pub shadow_scratch: Vec<u8>,
}

impl std::fmt::Debug for VTabRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VTabRegistry")
            .field("module_count", &self.modules.len())
            .field("connected", &self.connected)
            .field("sub_sql_cache_len", &self.sub_sql_cache.len())
            .field("trusted_schema", &self.trusted_schema)
            .field("defensive_mode", &self.defensive_mode)
            .field("internal_sql_depth", &self.internal_sql_depth)
            .finish()
    }
}

impl VTabRegistry {
    /// The kept program of module statement `sql` coded in the connection state `key`.
    pub(crate) fn module_program(&self, sql: &str, key: u64) -> Option<Arc<sqliters_vdbe::vdbeaux::Program>> {
        self.module_programs.get(sql).filter(|(k, _)| *k == key).map(|(_, p)| Arc::clone(p))
    }

    /// Forgets the kept program of module statement `sql`.
    pub(crate) fn forget_module_program(&mut self, sql: &str) {
        self.module_programs.remove(sql);
        self.module_vms.remove(sql);
    }

    /// Keeps the program of module statement `sql`.
    pub(crate) fn keep_module_program(&mut self, sql: &str, key: u64, program: Arc<sqliters_vdbe::vdbeaux::Program>) {
        if self.module_programs.len() >= 256 && !self.module_programs.contains_key(sql) {
            self.module_programs.clear();
            self.module_vms.clear();
        }
        self.module_vms.remove(sql);
        self.module_programs.insert(sql.to_owned(), (key, program));
    }

    /// The kept machine of module statement `sql` (taken; [`Self::put_module_vm`] returns it).
    pub(crate) fn take_module_vm(&mut self, sql: &str) -> Option<sqliters_vdbe::vdbe::Vdbe> {
        self.module_vms.remove(sql)
    }

    pub(crate) fn put_module_vm(&mut self, sql: &str, vm: sqliters_vdbe::vdbe::Vdbe) {
        if self.module_programs.contains_key(sql) {
            self.module_vms.insert(sql.to_owned(), vm);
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
            sub_sql_cache: HashMap::new(),
            module_programs: HashMap::new(),
            module_vms: HashMap::new(),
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
        }
        // sqlite3BuiltinExtensions: sqlite3DbpageRegister (SQLITE_ENABLE_DBPAGE_VTAB), then
        // sqlite3DbstatRegister
        if crate::dbpage::dbpage_vtab_enabled() {
            reg.register_module(Arc::new(crate::dbpage::DbpageModule));
        }
        if sqliters_types::dbstat_vtab_enabled() {
            reg.register_module(Arc::new(DbStatModule));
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
        let module: Arc<dyn VirtualTableModule> = match name.to_ascii_lowercase().as_str() {
            "json_each" => Arc::new(JsonEachModule),
            "json_tree" => Arc::new(JsonTreeModule),
            "jsonb_each" => Arc::new(JsonbEachModule),
            "jsonb_tree" => Arc::new(JsonbTreeModule),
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
    /// `vtabCallConstructor` (vtab.c:741): "Check that the virtual-table is not already being
    /// initialized"; otherwise the table joins `db->pVtabCtx` until [`Self::end_construct`].
    pub(crate) fn begin_construct(&mut self, db: &str, table: &str) -> Result<()> {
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

    /// Returns the sorted list of currently registered module names (`PRAGMA module_list`).
    pub fn module_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.modules.values().map(|module| module.name.clone()).collect();
        names.sort();
        names
    }

    /// Alias for [`Self::module_names`].
    #[inline]
    pub fn module_names_sorted(&self) -> Vec<String> {
        self.module_names()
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

    /// Returns `true` if a connected virtual table belongs to an eponymous-only read-only module.
    #[inline]
    pub fn is_connected_read_only(&self, db_name: &str, table_name: &str) -> bool {
        self.get_connected(db_name, table_name)
            .is_some_and(|entry| entry.is_eponymous_only || entry.is_read_only)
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

    /// Invalidates shadow-table caches across all currently available virtual table instances.
    pub fn invalidate_all_shadow_caches(&mut self) {
        for entry in self.connected.values_mut().flatten().chain(self.retired.iter_mut()) {
            if let VTabInstanceState::Available(ref mut vt) = entry.state {
                vt.invalidate_shadow_cache();
            }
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
                Ok(vt)
            }
            VTabInstanceState::Busy => Err(SqliteError::new(
                ErrorCode::Locked,
                format!("virtual table \"{table_name}\" is locked"),
            )),
        }
    }

    /// Puts instance `id` back after [`Self::checkout_vtab_by_id`].
    pub fn restore_vtab_by_id(&mut self, id: u64, vt: Box<dyn VirtualTable>) {
        if let Some(entry) = self.entry_by_id_mut(id) {
            entry.state = VTabInstanceState::Available(vt);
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
                Ok(vt)
            }
            VTabInstanceState::Busy => Err(SqliteError::new(
                ErrorCode::Locked,
                format!("virtual table \"{table_name}\" is locked"),
            )),
        }
    }

    /// Checks out the `Box<dyn VirtualTable>` from `(db_name, table_name)`, marking the slot `Busy`.
    /// Returns an error if the virtual table is already checked out (`Busy`) to prevent recursive aliasing.
    pub fn checkout_vtab(
        &mut self,
        db_name: &str,
        table_name: &str,
    ) -> Result<(
        Box<dyn VirtualTable>,
        Arc<VTabDeclaredSchema>,
        VTabRiskFlags,
    )> {
        let entry = self.get_connected_mut(db_name, table_name).ok_or_else(|| {
            SqliteError::new(ErrorCode::Error, format!("no such table: {table_name}"))
        })?;
        let prev = std::mem::replace(&mut entry.state, VTabInstanceState::Busy);
        match prev {
            VTabInstanceState::Available(vt) => {
                entry.busy_addr = vt_box_addr(&vt);
                let decl = Arc::clone(&entry.declared);
                let risk = entry.effective_risk_flags();
                Ok((vt, decl, risk))
            }
            VTabInstanceState::Busy => Err(SqliteError::new(
                ErrorCode::Locked,
                format!("virtual table \"{table_name}\" is locked"),
            )),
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
                self.reap_retired();
                return;
            }
        }
        if let Some(entry) = self.get_connected_mut(db_name, table_name) {
            entry.state = VTabInstanceState::Available(vt);
        }
    }

    /// Returns `true` if any connected virtual table is currently participating in a transaction (`in_tx`).
    #[inline]
    pub fn has_any_in_tx(&self) -> bool {
        (!self.connected.is_empty() && self.connected.values().flatten().any(|e| e.in_tx))
            || self.retired.iter().any(|e| e.in_tx)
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

    /// Looks up a cached single-statement AST for internal `VTabHostContext` sub-SQL, or parses and
    /// caches it when `sql` consists of a single statement with no trailing statements.
    pub fn get_or_parse_single_sub_sql(&mut self, sql: &str) -> Result<CachedSubSql> {
        if let Some(cached) = self.sub_sql_cache.get(sql) {
            return Ok(CachedSubSql::Single(Arc::clone(cached)));
        }
        let (opt_stmt, tail) = parse_one(sql)?;
        if !tail.trim().is_empty() {
            return Ok(CachedSubSql::Multi);
        }
        let Some(stmt) = opt_stmt else {
            return Ok(CachedSubSql::Empty);
        };
        let arc = Arc::new(stmt);
        if self.sub_sql_cache.len() >= MAX_SUB_SQL_CACHE_ENTRIES {
            self.sub_sql_cache.clear();
        }
        self.sub_sql_cache.insert(sql.to_owned(), Arc::clone(&arc));
        Ok(CachedSubSql::Single(arc))
    }
}

/// Validates whether a virtual table or table-valued function with `effective_risk` is allowed
/// in the current execution context (`trusted_schema` + top-level vs view/trigger).
pub fn check_vtab_risk(
    table_display_name: &str,
    effective_risk: VTabRiskFlags,
    trusted_schema: bool,
    in_view_or_trigger: bool,
) -> Result<()> {
    if in_view_or_trigger {
        match effective_risk {
            VTabRiskFlags::DirectOnly => {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("unsafe use of virtual table \"{table_display_name}\""),
                ));
            }
            VTabRiskFlags::Normal if !trusted_schema => {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("unsafe use of virtual table \"{table_display_name}\""),
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Checks if `(db_id, table_name)` is a shadow table of any virtual table in `db_id` when
/// `SQLITE_DBCONFIG_DEFENSIVE` is active and not inside internal `VTabHostContext` sub-SQL.
pub fn check_defensive_shadow_table_write(
    db_set: &DatabaseSet,
    db_id: DatabaseId,
    table_name: &str,
) -> Result<()> {
    let reg = db_set.vtab_registry();
    if !reg.defensive_mode || reg.internal_sql_depth > 0 {
        return Ok(());
    }
    let Some(slot) = db_set.slot(db_id) else {
        return Ok(());
    };
    if slot.schema.virtual_tables.is_empty() {
        return Ok(());
    }
    let candidate_lower = table_name.to_ascii_lowercase();
    for vt_def in &slot.schema.virtual_tables {
        let prefix = format!("{}_", vt_def.name.to_ascii_lowercase());
        if let Some(suffix) = candidate_lower.strip_prefix(&prefix)
            && let Some(module) = reg.get_module(&vt_def.module_name)
            && module
                .shadow_table_suffixes()
                .iter()
                .any(|s| s.eq_ignore_ascii_case(suffix))
        {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("table {table_name} may not be modified"),
            ));
        }
    }
    Ok(())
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
            if !self.ctx.db_set.c_extended_result_codes {
                e.extended_code = e.code as i32;
            }
            e
        })
    }

    fn execute_sync_write(&mut self, sql: &str, params: &[Value]) -> Result<()> {
        let ctx = &mut self.ctx;
        // The outer statement can already have a statement journal on some pagers.
        let depth = ctx.db_set.slots().iter()
            .filter_map(|slot| slot.btree.as_ref())
            .map(|bt| bt.pager().subsavepoint_depth())
            .max()
            .unwrap_or_default()
            .max(ctx.savepoints.len());
        let parent = std::mem::replace(ctx.stmt_tx, StmtTxTracker {
            stmt_sp_slot: Some(depth),
            ..StmtTxTracker::default()
        });
        let deferred = ctx.deferred_fk_suspects.clone();
        let mutation_count = ctx.mutation_pipeline.len();
        let schema_generation = *ctx.schema_generation;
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
            for (i, slot) in ctx.db_set.slots_mut().iter_mut().enumerate() {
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
            *ctx.deferred_fk_suspects = deferred;
            ctx.mutation_pipeline.truncate(mutation_count);
            if let Err(error) = &res
                && (error.conflict_effect == sqliters_types::ConflictResolutionEffect::Rollback
                    || schema_generation != *ctx.schema_generation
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
            && self.ctx.db_set.vtab_registry().has_automatic_pragma_module(self.table_name)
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
        if self.ctx.db_set.corrupt_rdonly() {
            if counted {
                self.ctx.runtime.last_changes = 0;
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
        *self.ctx.schema_generation
    }

    fn read_cursor_trips(&self) -> u64 {
        self.ctx
            .db_set
            .slots()
            .iter()
            .filter_map(|slot| slot.btree.as_ref())
            .map(|bt| bt.read_trip_seq())
            .sum()
    }

    fn defensive(&self) -> bool {
        self.ctx.db_set.defensive()
    }

    fn find_db_name(&self, name: &str) -> Option<usize> {
        self.ctx.db_set.find_db_id(name).map(|id| id.index())
    }

    fn db_schema_name(&self, i_db: usize) -> Option<String> {
        self.ctx.db_set.slot(DatabaseId(i_db)).map(|s| s.name.clone())
    }

    fn db_page_geometry(&mut self, i_db: usize) -> Result<Option<(u32, u32, u32)>> {
        let db_id = DatabaseId(i_db);
        if self.ctx.db_set.slot(db_id).is_none_or(|s| s.btree.is_none()) {
            return Ok(None);
        }
        // (the statement's transaction on the database: `OP_Transaction` for every schema,
        // `sqlite3VtabUsesAllSchemas`)
        self.ctx.ensure_read_db(db_id, false)?;
        let Some(bt) = self.ctx.db_set.slot(db_id).and_then(|s| s.btree.as_ref()) else {
            return Ok(None);
        };
        let pager = bt.pager();
        Ok(Some((pager.page_size(), pager.page_count(), pager.lock_byte_page())))
    }

    fn dbstat_btree_rows(&mut self, i_db: usize, root: u32, is_agg: bool) -> Result<Vec<Vec<Value>>> {
        let db_id = DatabaseId(i_db);
        // (the statement's transaction on the database: sqlite3VtabUsesAllSchemas)
        self.ctx.ensure_read_db(db_id, false)?;
        dbstat_btree_rows(self.ctx.db_set, db_id, root, is_agg)
    }

    fn db_read_page(&mut self, i_db: usize, pgno: u32) -> Result<Vec<u8>> {
        let db_id = DatabaseId(i_db);
        self.ctx.ensure_read_db(db_id, false)?;
        let bt = self
            .ctx
            .db_set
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
        let n = self.ctx.db_set.slots().len();
        for i in 0..n {
            if self.ctx.db_set.slot(DatabaseId(i)).is_some_and(|s| s.btree.is_some()) {
                self.ctx.ensure_write_db(DatabaseId(i), false)?;
            }
        }
        Ok(())
    }

    fn db_write_page(&mut self, i_db: usize, pgno: u32, data: Option<&[u8]>) -> Result<()> {
        let bt = self
            .ctx
            .db_set
            .slot_mut(DatabaseId(i_db))
            .and_then(|s| s.btree.as_mut())
            .ok_or_else(|| SqliteError::new(ErrorCode::Error, "database is not open"))?;
        bt.pager_mut().write_raw_page(pgno, data)?;
        bt.invalidate_cursor_caches();
        Ok(())
    }

    fn db_truncate_image(&mut self, i_db: usize, pgno: u32) -> Result<()> {
        let Some(bt) = self.ctx.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut()) else {
            return Ok(());
        };
        if pgno < bt.pager().page_count() {
            bt.pager_mut().truncate_image(pgno)?;
        }
        Ok(())
    }

    fn validate_ordinary_sql(&mut self, sql: &str) -> Result<()> {
        let (stmt, _) = parse_one(sql)?;
        match stmt {
            Some(stmt) => validate_ordinary_vtab_statement(self.ctx, &stmt),
            None => Ok(()),
        }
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

    fn query_sql_flags(&mut self, sql: &str, params: &[Value], prepare_flags: u32) -> Result<Vec<Vec<Value>>> {
        let _flags = crate::cgen::ModulePrepFlagsScope::enter(prepare_flags);
        self.query_sql(sql, params)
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
        let (res, _) = {
            let ctx = &*self.ctx;
            crate::cgen::prepare_nested(
                &crate::cgen::DbState::of_ctx(ctx),
                ctx.current_functions,
                ctx.collations,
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

    fn observes_progress(&self) -> bool {
        self.ctx.progress.is_enabled() && !self.ctx.authorizer.is_some()
    }

    fn observe_shadow_lookup(
        &mut self,
        sql: &str,
        params: &[Value],
    ) -> Result<Option<Option<Vec<Value>>>> {
        if self.observes_progress()
            && let Some(program) = crate::cgen::prepare_shadow_program(self.ctx, sql)
            && program.read_only
        {
            return crate::vdbe_host::run_shadow_row_lookup(self.ctx, program, params).map(Some);
        }
        Ok(None)
    }

    fn observe_shadow_write_scan(
        &mut self,
        sql: &str,
        params: &[Value],
    ) -> Result<Option<Vec<Vec<Value>>>> {
        let preparing_write_rows = self.ctx.stmt_tx.vtab_dml_scan
            || self.ctx.stmt_tx.touched_write_mask != 0;
        if preparing_write_rows && self.observes_progress()
            && let Some(program) = crate::cgen::prepare_shadow_program(self.ctx, sql)
            && program.read_only
        {
            return crate::vdbe_host::run_shadow_query(self.ctx, program, params, false).map(Some);
        }
        Ok(None)
    }

    fn execute_sync_sql(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>> {
        let locked = || SqliteError::new(ErrorCode::Locked, "database table is locked");
        if !self.syncing || self.ctx.authorizer.is_some() || *self.ctx.writable_schema {
            return Err(locked());
        }
        let (Some(stmt), tail) = parse_one(sql)? else {
            return Ok(Vec::new());
        };
        if parse_one(tail)?.0.is_some() {
            return Err(locked());
        }
        let write_target = match &stmt {
            Stmt::Insert(insert) if insert.returning.is_empty() => Some(&insert.table),
            Stmt::Update(update) if update.returning.is_empty() => Some(&update.table),
            Stmt::Delete(delete) if delete.returning.is_empty() => Some(&delete.table),
            Stmt::Select(_) | Stmt::CreateTable(_) => None,
            _ => return Err(locked()),
        };
        if write_target.is_some_and(|target| self.ctx.db_set.find_virtual_table_in_set(target).is_some()) {
            return Err(locked());
        }
        validate_ordinary_vtab_statement(self.ctx, &stmt)?;
        if matches!(stmt, Stmt::Select(_)) {
            self.query_sql(sql, params)
        } else {
            self.refuse_write_after_corruption(true)?;
            let r = self.execute_sync_write(sql, params);
            self.nested(r)?;
            Ok(Vec::new())
        }
    }

    fn shadow_blob_get(
        &mut self,
        shadow_table: &str,
        hint: &mut sqliters_types::ShadowHint,
        rowid: i64,
        col_idx: usize,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        crate::shadow_blob::shadow_blob_get(
            self.ctx,
            self.db_name,
            shadow_table,
            hint,
            rowid,
            col_idx,
            out,
        )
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
        self.ctx.functions.has_scalar_name(name)
            || self.ctx.functions.has_aggregate_name(name)
            || sqliters_vdbe::builtin_scalar_flags(name, true).is_some()
    }

    fn last_insert_rowid(&mut self) -> i64 {
        self.ctx.runtime.last_insert_rowid
    }

    fn set_last_insert_rowid(&mut self, rowid: i64) {
        self.ctx.runtime.last_insert_rowid = rowid;
    }

    fn vtab_cursor_positioned(&self) -> bool {
        let slots = &self.ctx.activity.other_vtab_cursors;
        if slots[0] == 0 {
            return false;
        }
        let key = crate::vtab_calls::vtab_cursor_key(self.db_name, self.table_name);
        slots.iter().any(|&k| k == key || k == 1)
    }

    fn shadow_blob_read(
        &mut self,
        shadow_table: &str,
        hint: &mut sqliters_types::ShadowHint,
        rowid: i64,
        col_idx: usize,
        out: &mut [u8],
    ) -> Result<sqliters_types::ShadowBlobRead> {
        crate::shadow_blob::shadow_blob_read(
            self.ctx,
            self.db_name,
            shadow_table,
            hint,
            rowid,
            col_idx,
            out,
        )
    }

    fn shadow_blob_write(
        &mut self,
        shadow_table: &str,
        hint: &mut sqliters_types::ShadowHint,
        rowid: i64,
        col_idx: usize,
        offset: usize,
        data: &[u8],
    ) -> Result<bool> {
        self.refuse_write_after_corruption(false)?;
        let r = crate::shadow_blob::shadow_blob_write(
            self.ctx,
            self.db_name,
            shadow_table,
            hint,
            rowid,
            col_idx,
            offset,
            data,
        );
        self.nested(r)
    }

}

/// Ensures that a persistent virtual table `(db_id, vt_def)` or an eponymous module is connected
/// in `ctx.db_set.vtab_registry`, returning its [`VTabDeclaredSchema`] and effective [`VTabRiskFlags`].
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
            .db_set
            .slot(db_id)
            .map(|s| s.name.as_str())
            .unwrap_or("main");
        if let Some(entry) = ctx
            .db_set
            .vtab_registry()
            .get_connected(db_name_ref, table_name)
        {
            let still_in_schema = ctx
                .db_set
                .slot(db_id)
                .is_some_and(|s| s.schema.find_virtual_table(table_name).is_some());
            if still_in_schema || (allow_eponymous && entry.is_eponymous) {
                let found = Some((
                    entry.db_name.clone(),
                    entry.table_name.clone(),
                    Arc::clone(&entry.declared),
                    entry.effective_risk_flags(),
                ));
                if !entry.is_eponymous {
                    let id = entry.instance_id;
                    ctx.db_set.vtab_registry_mut().note_stmt_ref(id);
                }
                return Ok(found);
            }
        }
    }

    let db_name = ctx
        .db_set
        .slot(db_id)
        .map(|s| s.name.clone())
        .unwrap_or_else(|| "main".to_owned());

    // 2. Check if `(db_id, table_name)` is a persistent `VirtualTableDef` in `slot.schema`
    let vt_def_opt = ctx
        .db_set
        .slot(db_id)
        .and_then(|s| s.schema.find_virtual_table(table_name).cloned());

    if let Some(vt_def) = vt_def_opt {
        let module = ctx
            .db_set
            .vtab_registry()
            .get_module(&vt_def.module_name)
            .ok_or_else(|| {
                SqliteError::new(
                    ErrorCode::Error,
                    format!("no such module: {}", vt_def.module_name),
                )
            })?;
        ctx.db_set.vtab_registry_mut().begin_construct(&db_name, &vt_def.name)?;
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
        ctx.db_set.vtab_registry_mut().end_construct();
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
            p4_id: 0,
            stmt_refs: 0,
            unlock_pending: false,
        };
        let registry = ctx.db_set.vtab_registry_mut();
        let id = registry.insert_connected(entry);
        if !module.is_eponymous() {
            registry.note_stmt_ref(id);
        }
        return Ok(Some((db_name, vt_def.name, declared, effective_risk)));
    }

    // 3. Check if `table_name` matches an eponymous module
    if allow_eponymous {
        let module_opt = ctx
            .db_set
            .vtab_registry_mut()
            .get_or_register_module(table_name)
            .filter(|m| m.is_eponymous());
        if let Some(module) = module_opt {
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
                p4_id: 0,
                stmt_refs: 0,
                unlock_pending: false,
            };
            ctx.db_set.vtab_registry_mut().insert_connected(entry);
            return Ok(Some((db_name, mod_name, declared, effective_risk)));
        }
    }

    Ok(None)
}

/// Returns `true` if `expr` could contain a subquery or `IN <table>` that might reference a virtual table.
fn expr_may_reference_relation(expr: &Expr) -> bool {
    match expr {
        Expr::Null
        | Expr::Bool(_)
        | Expr::Integer(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::OversizedHex(_)
        | Expr::CurrentTimeKw(_)
        | Expr::Bind(_)
        | Expr::Column(_)
        | Expr::Raise { .. } => false,
        Expr::InSubquery { .. }
        | Expr::InTable { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. } => true,
        Expr::Unary { expr: inner, .. }
        | Expr::Collate { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::Cast { expr: inner, .. } => expr_may_reference_relation(inner),
        Expr::Binary { left, right, .. } => {
            expr_may_reference_relation(left) || expr_may_reference_relation(right)
        }
        Expr::Between {
            expr: e, low, high, ..
        } => {
            expr_may_reference_relation(e)
                || expr_may_reference_relation(low)
                || expr_may_reference_relation(high)
        }
        Expr::InList { expr: e, list, .. } => {
            expr_may_reference_relation(e) || list.iter().any(expr_may_reference_relation)
        }
        Expr::Like {
            expr: e,
            pattern,
            escape,
            ..
        } => {
            expr_may_reference_relation(e)
                || expr_may_reference_relation(pattern)
                || escape.as_deref().is_some_and(expr_may_reference_relation)
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_may_reference_relation)
                || branches
                    .iter()
                    .any(|(w, t)| expr_may_reference_relation(w) || expr_may_reference_relation(t))
                || else_expr
                    .as_deref()
                    .is_some_and(expr_may_reference_relation)
        }
        Expr::RowValue(elems) => elems.iter().any(expr_may_reference_relation),
        Expr::FunctionCall {
            args, filter, over, ..
        } => {
            let args_ref = args.all_exprs().any(expr_may_reference_relation);
            args_ref
                || filter.as_deref().is_some_and(expr_may_reference_relation)
                || match over {
                    Some(WindowRef::Spec(ws)) => {
                        ws.partition_by.iter().any(expr_may_reference_relation)
                            || ws
                                .order_by
                                .iter()
                                .any(|ob| expr_may_reference_relation(&ob.expr))
                    }
                    _ => false,
                }
        }
    }
}

/// Lazily connects any persistent virtual tables or eponymous modules referenced by `stmt`
/// (including through views and triggers) and enforces [`VTabRiskFlags`] (`trusted_schema`,
/// `DirectOnly`, `Innocuous`).
pub fn ensure_stmt_vtabs_connected(ctx: &mut ExecContext<'_>, stmt: &Stmt) -> Result<()> {
    // Ultra-fast zero-alloc path for ordinary-table and already-connected virtual-table DML / single-table SELECT
    // with no triggers and no subqueries in expressions.
    match stmt {
        Stmt::Insert(ins)
            if ins.ctes.is_empty()
                && ins.upsert_clauses.is_empty()
                && ins.returning.is_empty()
                && !ctx.db_set.has_any_triggers() =>
        {
            let simple_source = match &ins.source {
                InsertSource::DefaultValues => true,
                InsertSource::Values(rows) => rows
                    .iter()
                    .all(|r| !r.iter().any(expr_may_reference_relation)),
                InsertSource::Select(_) => false,
            };
            if simple_source {
                match ctx.db_set.find_relation_ref_in_set(&ins.table) {
                    Ok(Some((db_id, RelationRef::Table(tbl)))) => {
                        if ctx.db_set.vtab_registry().internal_sql_depth == 0
                            && ctx.db_set.is_shadow_table_metadata(db_id, &tbl.name)
                        {
                            vtab_on_user_shadow_access(ctx)?;
                        }
                        return Ok(());
                    }
                    Ok(None) => {
                        if let Some((_db_id, _db_name, entry)) =
                            ctx.db_set.find_connected_vtab_entry_in_set(&ins.table, true)
                            && !entry.module_name.eq_ignore_ascii_case("fts5vocab")
                            && !entry.module_name.eq_ignore_ascii_case("dbstat")
                        {
                            let held = (!entry.is_eponymous).then_some(entry.instance_id);
                            if let Some(id) = held {
                                ctx.db_set.vtab_registry_mut().note_stmt_ref(id);
                            }
                            return Ok(());
                        }
                    }
                    _ => {}
                }
            }
        }
        Stmt::Select(sel)
            if sel.ctes.is_empty()
                && sel.body.compounds.is_empty()
                && !sel
                    .order_by
                    .iter()
                    .any(|ob| expr_may_reference_relation(&ob.expr))
                && sel.limit.as_ref().is_none_or(|l| {
                    !expr_may_reference_relation(&l.limit)
                        && !l
                            .offset
                            .as_ref()
                            .is_some_and(expr_may_reference_relation)
                }) =>
        {
            if let SelectCore::Select {
                projection,
                from: Some(fc),
                selection,
                group_by,
                having,
                windows,
                ..
            } = &sel.body.head
                && fc.joins.is_empty()
                && windows.is_empty()
                && let TableOrSubquery::Table {
                    name, table_args, ..
                } = &fc.head
                && table_args
                    .as_ref()
                    .is_none_or(|a| !a.iter().any(expr_may_reference_relation))
                && !projection.iter().any(|rc| {
                    matches!(rc, ResultColumn::Expr { expr, .. } if expr_may_reference_relation(expr))
                })
                && !selection.as_ref().is_some_and(expr_may_reference_relation)
                && !group_by.iter().any(expr_may_reference_relation)
                && !having.as_ref().is_some_and(expr_may_reference_relation)
            {
                match ctx.db_set.find_relation_ref_in_set(name) {
                    Ok(Some((db_id, RelationRef::Table(tbl)))) if table_args.is_none() => {
                        if ctx.db_set.vtab_registry().internal_sql_depth == 0
                            && ctx.db_set.is_shadow_table_metadata(db_id, &tbl.name)
                        {
                            vtab_on_user_shadow_access(ctx)?;
                        }
                        return Ok(());
                    }
                    Ok(None) => {
                        if let Some((_db_id, _db_name, entry)) =
                            ctx.db_set.find_connected_vtab_entry_in_set(name, true)
                            && !entry.module_name.eq_ignore_ascii_case("fts5vocab")
                            && !entry.module_name.eq_ignore_ascii_case("dbstat")
                        {
                            let held = (!entry.is_eponymous).then_some(entry.instance_id);
                            if let Some(id) = held {
                                ctx.db_set.vtab_registry_mut().note_stmt_ref(id);
                            }
                            return Ok(());
                        }
                    }
                    _ => {}
                }
            }
        }
        Stmt::Update(upd)
            if upd.ctes.is_empty()
                && upd.from.is_none()
                && upd.returning.is_empty()
                && !ctx.db_set.has_any_triggers()
                && !upd
                    .assignments
                    .iter()
                    .any(|a| expr_may_reference_relation(&a.expr))
                && !upd
                    .selection
                    .as_ref()
                    .is_some_and(expr_may_reference_relation) =>
        {
            if let Ok(Some((db_id, RelationRef::Table(tbl)))) =
                ctx.db_set.find_relation_ref_in_set(&upd.table)
            {
                if ctx.db_set.vtab_registry().internal_sql_depth == 0
                    && ctx.db_set.is_shadow_table_metadata(db_id, &tbl.name)
                {
                    vtab_on_user_shadow_access(ctx)?;
                }
                return Ok(());
            }
        }
        Stmt::Delete(del)
            if del.ctes.is_empty()
                && del.returning.is_empty()
                && !ctx.db_set.has_any_triggers()
                && !del
                    .selection
                    .as_ref()
                    .is_some_and(expr_may_reference_relation) =>
        {
            if let Ok(Some((db_id, RelationRef::Table(tbl)))) =
                ctx.db_set.find_relation_ref_in_set(&del.table)
            {
                if ctx.db_set.vtab_registry().internal_sql_depth == 0
                    && ctx.db_set.is_shadow_table_metadata(db_id, &tbl.name)
                {
                    vtab_on_user_shadow_access(ctx)?;
                }
                return Ok(());
            }
        }
        _ => {}
    }

    let mut visited_views = VTabReferenceWalk::default();
    ensure_stmt_vtabs_connected_inner(ctx, stmt, None, false, &mut visited_views)
}

#[derive(Default)]
struct VTabReferenceWalk {
    visited: Vec<(DatabaseId, String)>,
    ordinary_only: bool,
    /// Resolving one stored view or trigger (`renameTestSchema`): the triggers of a DML step's
    /// target are not part of it.
    schema_object: bool,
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
    let prev = ctx.db_set.vtab_registry_mut().enter_stmt(None);
    let result = f(ctx);
    ctx.db_set.vtab_registry_mut().enter_stmt(prev);
    result
}

pub(crate) fn validate_ordinary_vtab_statement(ctx: &mut ExecContext<'_>, stmt: &Stmt) -> Result<()> {
    let mut visited_views = VTabReferenceWalk {
        ordinary_only: true,
        ..VTabReferenceWalk::default()
    };
    ensure_stmt_vtabs_connected_inner(ctx, stmt, None, false, &mut visited_views)
}

struct CteScope<'a> {
    parent: Option<&'a CteScope<'a>>,
    definitions: &'a [sqliters_syntax::CommonTableExpr],
    visited: std::cell::RefCell<Vec<bool>>,
}

impl<'a> CteScope<'a> {
    fn new(parent: Option<&'a Self>, definitions: &'a [sqliters_syntax::CommonTableExpr]) -> Option<Self> {
        (!definitions.is_empty()).then(|| Self {
            parent,
            definitions,
            visited: std::cell::RefCell::new(vec![false; definitions.len()]),
        })
    }
}

fn ensure_stmt_vtabs_connected_inner(
    ctx: &mut ExecContext<'_>,
    stmt: &Stmt,
    cte_names: Option<&CteScope<'_>>,
    in_view_or_trigger: bool,
    visited_views: &mut VTabReferenceWalk,
) -> Result<()> {
    match stmt {
        Stmt::Explain { stmt: inner, .. } => ensure_stmt_vtabs_connected_inner(
            ctx,
            inner,
            cte_names,
            in_view_or_trigger,
            visited_views,
        ),
        Stmt::Select(sel) => {
            ensure_select_vtabs_connected(ctx, sel, cte_names, in_view_or_trigger, visited_views)
        }
        Stmt::CreateTableAs { query, .. } => {
            ensure_select_vtabs_connected(ctx, query, cte_names, in_view_or_trigger, visited_views)
        }
        // C's ALTER TABLE ADD COLUMN verifies CHECK / NOT NULL / STRICT constraints with a
        // nested "SELECT ... FROM pragma_quick_check(..)" (sqlite3AlterFinishAddColumn): the
        // port of C's code generator reaches that eponymous table through a connected instance.
        Stmt::AlterTable {
            action: sqliters_syntax::AlterTableAction::AddColumn { .. },
            ..
        } => {
            let q = QualifiedName::unqualified("pragma_quick_check");
            let _ =
                ensure_qname_vtab_connected(ctx, &q, None, true, in_view_or_trigger, visited_views);
            Ok(())
        }
        Stmt::Insert(ins) => {
            let scope = CteScope::new(cte_names, &ins.ctes);
            let active_ctes = scope.as_ref().or(cte_names);
            ensure_qname_vtab_connected(
                ctx,
                &ins.table,
                None,
                true,
                in_view_or_trigger,
                visited_views,
            )?;
            match &ins.source {
                InsertSource::Select(sel) => ensure_select_vtabs_connected(
                    ctx,
                    sel,
                    active_ctes,
                    in_view_or_trigger,
                    visited_views,
                )?,
                InsertSource::Values(rows) => {
                    for row in rows {
                        for e in row {
                            ensure_expr_vtabs_connected(
                                ctx,
                                e,
                                active_ctes,
                                in_view_or_trigger,
                                visited_views,
                            )?;
                        }
                    }
                }
                InsertSource::DefaultValues => {}
            }
            for uc in &ins.upsert_clauses {
                if let Some(ref t) = uc.target
                    && let Some(ref w) = t.where_clause
                {
                    ensure_expr_vtabs_connected(
                        ctx,
                        w,
                        active_ctes,
                        in_view_or_trigger,
                        visited_views,
                    )?;
                }
                if let sqliters_syntax::UpsertAction::DoUpdate {
                    assignments,
                    where_clause,
                } = &uc.action
                {
                    for a in assignments {
                        ensure_expr_vtabs_connected(
                            ctx,
                            &a.expr,
                            active_ctes,
                            in_view_or_trigger,
                            visited_views,
                        )?;
                    }
                    if let Some(w) = where_clause {
                        ensure_expr_vtabs_connected(
                            ctx,
                            w,
                            active_ctes,
                            in_view_or_trigger,
                            visited_views,
                        )?;
                    }
                    if visited_views.ordinary_only {
                        let modified_cols: Vec<&str> = assignments.iter()
                            .flat_map(|assignment| assignment.columns.iter().map(String::as_str))
                            .collect();
                        ensure_dml_triggers_vtabs_connected(
                            ctx,
                            &ins.table,
                            TriggerEventKind::Update,
                            Some(&modified_cols),
                            visited_views,
                        )?;
                    }
                }
            }
            for rc in &ins.returning {
                if let ResultColumn::Expr { expr, .. } = rc {
                    ensure_expr_vtabs_connected(
                        ctx,
                        expr,
                        active_ctes,
                        in_view_or_trigger,
                        visited_views,
                    )?;
                }
            }
            ensure_dml_triggers_vtabs_connected(
                ctx,
                &ins.table,
                TriggerEventKind::Insert,
                None,
                visited_views,
            )?;
            Ok(())
        }
        Stmt::Update(upd) => {
            let scope = CteScope::new(cte_names, &upd.ctes);
            let active_ctes = scope.as_ref().or(cte_names);
            ensure_qname_vtab_connected(
                ctx,
                &upd.table,
                None,
                true,
                in_view_or_trigger,
                visited_views,
            )?;
            for a in &upd.assignments {
                ensure_expr_vtabs_connected(
                    ctx,
                    &a.expr,
                    active_ctes,
                    in_view_or_trigger,
                    visited_views,
                )?;
            }
            if let Some(ref from) = upd.from {
                ensure_from_vtabs_connected(
                    ctx,
                    from,
                    active_ctes,
                    in_view_or_trigger,
                    visited_views,
                )?;
            }
            if let Some(ref w) = upd.selection {
                ensure_expr_vtabs_connected(
                    ctx,
                    w,
                    active_ctes,
                    in_view_or_trigger,
                    visited_views,
                )?;
            }
            for rc in &upd.returning {
                if let ResultColumn::Expr { expr, .. } = rc {
                    ensure_expr_vtabs_connected(
                        ctx,
                        expr,
                        active_ctes,
                        in_view_or_trigger,
                        visited_views,
                    )?;
                }
            }
            let modified_cols = visited_views.ordinary_only.then(|| {
                upd.assignments.iter()
                    .flat_map(|assignment| assignment.columns.iter().map(String::as_str))
                    .collect::<Vec<_>>()
            });
            ensure_dml_triggers_vtabs_connected(
                ctx,
                &upd.table,
                TriggerEventKind::Update,
                modified_cols.as_deref(),
                visited_views,
            )?;
            Ok(())
        }
        Stmt::Delete(del) => {
            let scope = CteScope::new(cte_names, &del.ctes);
            let active_ctes = scope.as_ref().or(cte_names);
            ensure_qname_vtab_connected(
                ctx,
                &del.table,
                None,
                true,
                in_view_or_trigger,
                visited_views,
            )?;
            if let Some(ref w) = del.selection {
                ensure_expr_vtabs_connected(
                    ctx,
                    w,
                    active_ctes,
                    in_view_or_trigger,
                    visited_views,
                )?;
            }
            for rc in &del.returning {
                if let ResultColumn::Expr { expr, .. } = rc {
                    ensure_expr_vtabs_connected(
                        ctx,
                        expr,
                        active_ctes,
                        in_view_or_trigger,
                        visited_views,
                    )?;
                }
            }
            ensure_dml_triggers_vtabs_connected(
                ctx,
                &del.table,
                TriggerEventKind::Delete,
                None,
                visited_views,
            )?;
            Ok(())
        }
        Stmt::DropTable { name, .. } => {
            if let Some((db_id, vt_name)) = ctx
                .db_set
                .find_virtual_table_in_set(name)
                .map(|(id, v)| (id, v.name.clone()))
            {
                let _ = ensure_vtab_connected(ctx, db_id, &vt_name, false)?;
            }
            Ok(())
        }
        Stmt::AlterTable { table, .. } => {
            if let Some((db_id, vt_name)) = ctx
                .db_set
                .find_virtual_table_in_set(table)
                .map(|(id, v)| (id, v.name.clone()))
            {
                let _ = ensure_vtab_connected(ctx, db_id, &vt_name, false)?;
            }
            Ok(())
        }
        Stmt::Pragma {
            schema,
            name,
            value: Some(pv),
        } => {
            if name.eq_ignore_ascii_case("table_info") || name.eq_ignore_ascii_case("table_xinfo") {
                let tname = match pv {
                    PragmaValue::Ident(s) | PragmaValue::String(s) => s.clone(),
                    PragmaValue::Integer(n) => n.to_string(),
                };
                let qn = match schema {
                    Some(s) => QualifiedName::qualified(s.clone(), tname),
                    None => QualifiedName::unqualified(tname),
                };
                // (pragma.c reads the columns; its program has no `P4_VTAB` operand)
                without_stmt_refs(ctx, |ctx| {
                    ensure_qname_vtab_connected(
                        ctx,
                        &qn,
                        cte_names,
                        true,
                        in_view_or_trigger,
                        visited_views,
                    )
                })?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn ensure_dml_triggers_vtabs_connected(
    ctx: &mut ExecContext<'_>,
    target: &QualifiedName,
    event: TriggerEventKind,
    modified_cols: Option<&[&str]>,
    visited_views: &mut VTabReferenceWalk,
) -> Result<()> {
    if visited_views.schema_object || !ctx.db_set.has_any_triggers() {
        return Ok(());
    }
    let Ok(Some((db_id, rel))) = ctx.db_set.find_relation_ref_in_set(target) else {
        return Ok(());
    };
    let rel_name = match rel {
        RelationRef::CatalogTable => return Ok(()),
        RelationRef::Table(t) => t.name.clone(),
        RelationRef::View(v) => v.name.clone(),
    };
    let triggers = ctx.db_set.triggers_for_relation(db_id, &rel_name);
    for (trig_db_id, tr) in triggers {
        if !tr.matches_event_and_columns(event, modified_cols) {
            continue;
        }
        let trig_visit_key = (
            trig_db_id,
            format!("__trigger__:{}", tr.name.to_ascii_lowercase()),
        );
        if visited_views.visited.contains(&trig_visit_key) {
            continue;
        }
        visited_views.visited.push(trig_visit_key);
        // sqlite3FixSrcList / fixExprCb: a TEMP trigger is not fromDDL (pFix->bTemp)
        let from_ddl = trig_db_id != DatabaseId::TEMP;
        if let Some(ref w) = tr.when_clause {
            ensure_expr_vtabs_connected(ctx, w, None, from_ddl, visited_views)?;
        }
        for step in &tr.body {
            let step_stmt = match step {
                TriggerStep::Select(s) => Stmt::Select(s.clone()),
                TriggerStep::Insert(i) => Stmt::Insert(i.clone()),
                TriggerStep::Update(u) => Stmt::Update(u.clone()),
                TriggerStep::Delete(d) => Stmt::Delete(d.clone()),
            };
            ensure_stmt_vtabs_connected_inner(ctx, &step_stmt, None, from_ddl, visited_views)?;
        }
    }
    Ok(())
}

fn ensure_qname_vtab_connected(
    ctx: &mut ExecContext<'_>,
    qname: &QualifiedName,
    cte_names: Option<&CteScope<'_>>,
    allow_eponymous: bool,
    in_view_or_trigger: bool,
    visited_views: &mut VTabReferenceWalk,
) -> Result<()> {
    if qname.schema.is_none() {
        for scope in std::iter::successors(cte_names, |scope| scope.parent) {
            if let Some((index, definition)) = scope.definitions.iter().enumerate()
                .find(|(_, definition)| definition.name.eq_ignore_ascii_case(&qname.name))
            {
                // A recursive reference is already being resolved in its lexical scope.
                if std::mem::replace(&mut scope.visited.borrow_mut()[index], true) {
                    return Ok(());
                }
                return ensure_select_vtabs_connected(
                    ctx, &definition.query, Some(scope), in_view_or_trigger, visited_views,
                );
            }
        }
    }
    let missing_table = || SqliteError::new(
        ErrorCode::Error,
        format!("no such table: {}", qname.display_name()),
    );
    if visited_views.ordinary_only && ctx.db_set.find_virtual_table_in_set(qname).is_some() {
        return Err(missing_table());
    }
    if let Ok(Some((db_id, rel))) = ctx.db_set.find_relation_ref_in_set(qname) {
        match rel {
            RelationRef::CatalogTable => return Ok(()),
            RelationRef::Table(tbl) => {
                if !visited_views.ordinary_only && ctx.db_set.vtab_registry().internal_sql_depth == 0
                    && ctx.db_set.is_shadow_table_metadata(db_id, &tbl.name)
                {
                    vtab_on_user_shadow_access(ctx)?;
                }
                return Ok(());
            }
            RelationRef::View(v) => {
                let v_key = (db_id, v.name.to_ascii_lowercase());
                if !visited_views.visited.contains(&v_key) {
                    let v_select = v.select.clone();
                    visited_views.visited.push(v_key.clone());
                    // (a TEMP view is not fromDDL: sqlite3FixSrcList with bTemp)
                    let res = ensure_select_vtabs_connected(
                        ctx, &v_select, None, db_id != DatabaseId::TEMP, visited_views,
                    );
                    if let Some(pos) = visited_views.visited.iter().rposition(|k| k == &v_key) {
                        visited_views.visited.remove(pos);
                    }
                    res?;
                }
                return Ok(());
            }
        }
    }
    if visited_views.ordinary_only {
        return Err(missing_table());
    }
    if let Some((db_id, vt_name, vt_mod, vt_args)) = ctx
        .db_set
        .find_virtual_table_in_set(qname)
        .map(|(id, v)| (id, v.name.clone(), v.module_name.clone(), v.args.clone()))
    {
        let _ = (&vt_mod, &vt_args);
        if let Some((_, connected_name, _, risk)) =
            ensure_vtab_connected(ctx, db_id, &vt_name, false)?
        {
            check_vtab_risk(
                &connected_name,
                risk,
                ctx.db_set.vtab_registry().trusted_schema,
                in_view_or_trigger,
            )?;
        }
        return Ok(());
    }
    if allow_eponymous {
        if ctx.db_set.vtab_registry().internal_sql_depth == 0
            && ctx.db_set.vtab_registry().has_any_in_tx()
            && qname.name.eq_ignore_ascii_case("dbstat")
        {
            vtab_flush_shadow_all(ctx)?;
        }
        let db_id = match &qname.schema {
            Some(s) => match ctx.db_set.resolve_schema_or_err(Some(s)) {
                Ok(id) => id,
                Err(_) => return Ok(()),
            },
            None => DatabaseId::MAIN,
        };
        if let Some((_, mod_name, _, risk)) = ensure_vtab_connected(ctx, db_id, &qname.name, true)?
        {
            check_vtab_risk(
                &mod_name,
                risk,
                ctx.db_set.vtab_registry().trusted_schema,
                in_view_or_trigger,
            )?;
        }
    }
    Ok(())
}

fn ensure_select_vtabs_connected(
    ctx: &mut ExecContext<'_>,
    sel: &SelectStmt,
    cte_names: Option<&CteScope<'_>>,
    in_view_or_trigger: bool,
    visited_views: &mut VTabReferenceWalk,
) -> Result<()> {
    let scope = CteScope::new(cte_names, &sel.ctes);
    let active_ctes = scope.as_ref().or(cte_names);
    ensure_select_core_vtabs_connected(
        ctx,
        &sel.body.head,
        active_ctes,
        in_view_or_trigger,
        visited_views,
    )?;
    for (_, right) in &sel.body.compounds {
        ensure_select_core_vtabs_connected(
            ctx,
            right,
            active_ctes,
            in_view_or_trigger,
            visited_views,
        )?;
    }
    for ob in &sel.order_by {
        ensure_expr_vtabs_connected(
            ctx,
            &ob.expr,
            active_ctes,
            in_view_or_trigger,
            visited_views,
        )?;
    }
    if let Some(ref lim) = sel.limit {
        ensure_expr_vtabs_connected(
            ctx,
            &lim.limit,
            active_ctes,
            in_view_or_trigger,
            visited_views,
        )?;
        if let Some(ref off) = lim.offset {
            ensure_expr_vtabs_connected(ctx, off, active_ctes, in_view_or_trigger, visited_views)?;
        }
    }
    Ok(())
}

fn ensure_select_core_vtabs_connected(
    ctx: &mut ExecContext<'_>,
    core: &SelectCore,
    cte_names: Option<&CteScope<'_>>,
    in_view_or_trigger: bool,
    visited_views: &mut VTabReferenceWalk,
) -> Result<()> {
    match core {
        SelectCore::Select {
            projection,
            from,
            selection,
            group_by,
            having,
            windows,
            ..
        } => {
            if let Some(f) = from {
                ensure_from_vtabs_connected(ctx, f, cte_names, in_view_or_trigger, visited_views)?;
            }
            for rc in projection {
                if let ResultColumn::Expr { expr, .. } = rc {
                    ensure_expr_vtabs_connected(
                        ctx,
                        expr,
                        cte_names,
                        in_view_or_trigger,
                        visited_views,
                    )?;
                }
            }
            if let Some(w) = selection {
                ensure_expr_vtabs_connected(ctx, w, cte_names, in_view_or_trigger, visited_views)?;
            }
            for g in group_by {
                ensure_expr_vtabs_connected(ctx, g, cte_names, in_view_or_trigger, visited_views)?;
            }
            if let Some(h) = having {
                ensure_expr_vtabs_connected(ctx, h, cte_names, in_view_or_trigger, visited_views)?;
            }
            for (_, ws) in windows {
                for p in &ws.partition_by {
                    ensure_expr_vtabs_connected(
                        ctx,
                        p,
                        cte_names,
                        in_view_or_trigger,
                        visited_views,
                    )?;
                }
                for ob in &ws.order_by {
                    ensure_expr_vtabs_connected(
                        ctx,
                        &ob.expr,
                        cte_names,
                        in_view_or_trigger,
                        visited_views,
                    )?;
                }
            }
            Ok(())
        }
        SelectCore::Values(rows) => {
            for row in rows {
                for e in row {
                    ensure_expr_vtabs_connected(
                        ctx,
                        e,
                        cte_names,
                        in_view_or_trigger,
                        visited_views,
                    )?;
                }
            }
            Ok(())
        }
    }
}

fn ensure_from_vtabs_connected(
    ctx: &mut ExecContext<'_>,
    from: &FromClause,
    cte_names: Option<&CteScope<'_>>,
    in_view_or_trigger: bool,
    visited_views: &mut VTabReferenceWalk,
) -> Result<()> {
    ensure_tos_vtabs_connected(
        ctx,
        &from.head,
        cte_names,
        in_view_or_trigger,
        visited_views,
    )?;
    for join in &from.joins {
        ensure_tos_vtabs_connected(
            ctx,
            &join.right,
            cte_names,
            in_view_or_trigger,
            visited_views,
        )?;
        if let Some(JoinConstraint::On(ref on_expr)) = join.constraint {
            ensure_expr_vtabs_connected(
                ctx,
                on_expr,
                cte_names,
                in_view_or_trigger,
                visited_views,
            )?;
        }
    }
    Ok(())
}

fn ensure_tos_vtabs_connected(
    ctx: &mut ExecContext<'_>,
    tos: &TableOrSubquery,
    cte_names: Option<&CteScope<'_>>,
    in_view_or_trigger: bool,
    visited_views: &mut VTabReferenceWalk,
) -> Result<()> {
    match tos {
        TableOrSubquery::Table {
            name, table_args, ..
        } => {
            ensure_qname_vtab_connected(
                ctx,
                name,
                cte_names,
                true,
                in_view_or_trigger,
                visited_views,
            )?;
            if let Some(args) = table_args {
                for a in args {
                    ensure_expr_vtabs_connected(
                        ctx,
                        a,
                        cte_names,
                        in_view_or_trigger,
                        visited_views,
                    )?;
                }
            }
            Ok(())
        }
        TableOrSubquery::TableFunction {
            schema, name, args, ..
        } => {
            let qn = QualifiedName {
                schema: schema.clone(),
                name: name.clone(),
            };
            ensure_qname_vtab_connected(
                ctx,
                &qn,
                cte_names,
                true,
                in_view_or_trigger,
                visited_views,
            )?;
            for a in args {
                ensure_expr_vtabs_connected(ctx, a, cte_names, in_view_or_trigger, visited_views)?;
            }
            Ok(())
        }
        TableOrSubquery::Subquery { query, .. } => {
            ensure_select_vtabs_connected(ctx, query, cte_names, in_view_or_trigger, visited_views)
        }
    }
}

fn ensure_expr_vtabs_connected(
    ctx: &mut ExecContext<'_>,
    expr: &Expr,
    cte_names: Option<&CteScope<'_>>,
    in_view_or_trigger: bool,
    visited_views: &mut VTabReferenceWalk,
) -> Result<()> {
    if !expr_may_reference_relation(expr) {
        return Ok(());
    }
    match expr {
        Expr::Null
        | Expr::Bool(_)
        | Expr::Integer(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Blob(_)
        | Expr::OversizedHex(_)
        | Expr::CurrentTimeKw(_)
        | Expr::Bind(_)
        | Expr::Column(_)
        | Expr::Raise { .. } => Ok(()),
        Expr::Unary { expr: inner, .. }
        | Expr::Collate { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::Cast { expr: inner, .. } => {
            ensure_expr_vtabs_connected(ctx, inner, cte_names, in_view_or_trigger, visited_views)
        }
        Expr::Binary { left, right, .. } => {
            ensure_expr_vtabs_connected(ctx, left, cte_names, in_view_or_trigger, visited_views)?;
            ensure_expr_vtabs_connected(ctx, right, cte_names, in_view_or_trigger, visited_views)
        }
        Expr::Between {
            expr: e, low, high, ..
        } => {
            ensure_expr_vtabs_connected(ctx, e, cte_names, in_view_or_trigger, visited_views)?;
            ensure_expr_vtabs_connected(ctx, low, cte_names, in_view_or_trigger, visited_views)?;
            ensure_expr_vtabs_connected(ctx, high, cte_names, in_view_or_trigger, visited_views)
        }
        Expr::InList { expr: e, list, .. } => {
            ensure_expr_vtabs_connected(ctx, e, cte_names, in_view_or_trigger, visited_views)?;
            for item in list {
                ensure_expr_vtabs_connected(
                    ctx,
                    item,
                    cte_names,
                    in_view_or_trigger,
                    visited_views,
                )?;
            }
            Ok(())
        }
        Expr::InSubquery {
            expr: e, subquery, ..
        } => {
            ensure_expr_vtabs_connected(ctx, e, cte_names, in_view_or_trigger, visited_views)?;
            ensure_select_vtabs_connected(
                ctx,
                subquery,
                cte_names,
                in_view_or_trigger,
                visited_views,
            )
        }
        Expr::InTable { expr: e, table, .. } => {
            ensure_expr_vtabs_connected(ctx, e, cte_names, in_view_or_trigger, visited_views)?;
            ensure_qname_vtab_connected(
                ctx,
                table,
                cte_names,
                true,
                in_view_or_trigger,
                visited_views,
            )
        }
        Expr::Subquery(sub) | Expr::Exists { subquery: sub, .. } => {
            ensure_select_vtabs_connected(ctx, sub, cte_names, in_view_or_trigger, visited_views)
        }
        Expr::Like {
            expr: e,
            pattern,
            escape,
            ..
        } => {
            ensure_expr_vtabs_connected(ctx, e, cte_names, in_view_or_trigger, visited_views)?;
            ensure_expr_vtabs_connected(
                ctx,
                pattern,
                cte_names,
                in_view_or_trigger,
                visited_views,
            )?;
            if let Some(esc) = escape {
                ensure_expr_vtabs_connected(
                    ctx,
                    esc,
                    cte_names,
                    in_view_or_trigger,
                    visited_views,
                )?;
            }
            Ok(())
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                ensure_expr_vtabs_connected(ctx, op, cte_names, in_view_or_trigger, visited_views)?;
            }
            for (w, t) in branches {
                ensure_expr_vtabs_connected(ctx, w, cte_names, in_view_or_trigger, visited_views)?;
                ensure_expr_vtabs_connected(ctx, t, cte_names, in_view_or_trigger, visited_views)?;
            }
            if let Some(el) = else_expr {
                ensure_expr_vtabs_connected(ctx, el, cte_names, in_view_or_trigger, visited_views)?;
            }
            Ok(())
        }
        Expr::RowValue(elems) => {
            for item in elems {
                ensure_expr_vtabs_connected(
                    ctx,
                    item,
                    cte_names,
                    in_view_or_trigger,
                    visited_views,
                )?;
            }
            Ok(())
        }
        Expr::FunctionCall {
            args, filter, over, ..
        } => {
            for a in args.all_exprs() {
                ensure_expr_vtabs_connected(
                    ctx,
                    a,
                    cte_names,
                    in_view_or_trigger,
                    visited_views,
                )?;
            }
            if let Some(f) = filter {
                ensure_expr_vtabs_connected(ctx, f, cte_names, in_view_or_trigger, visited_views)?;
            }
            if let Some(WindowRef::Spec(ws)) = over {
                for p in &ws.partition_by {
                    ensure_expr_vtabs_connected(
                        ctx,
                        p,
                        cte_names,
                        in_view_or_trigger,
                        visited_views,
                    )?;
                }
                for ob in &ws.order_by {
                    ensure_expr_vtabs_connected(
                        ctx,
                        &ob.expr,
                        cte_names,
                        in_view_or_trigger,
                        visited_views,
                    )?;
                }
            }
            Ok(())
        }
    }
}

/// 1 when the outermost SQL savepoint is a transaction savepoint (`SAVEPOINT` issued in
/// autocommit mode): C does not count it in `db->nSavepoint`, so the savepoint numbers a
/// virtual table sees (`sqlite3VtabSavepoint`) are one lower than this engine's slot numbers
/// while it is open; the transaction savepoint itself is number -1 (`usize::MAX` here).
#[inline]
fn vtab_tx_savepoint_offset(ctx: &ExecContext<'_>) -> usize {
    usize::from(
        ctx.savepoints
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
        .db_set
        .vtab_registry()
        .get_connected(db_name, table_name)
        .is_some_and(|e| e.in_tx);
    if already_in_tx {
        return Ok(());
    }
    // vtab.c `sqlite3VtabBegin`: `iSvpt = db->nStatement + db->nSavepoint`; when it is not
    // zero the table is told about the innermost open savepoint only (`xSavepoint(iSvpt-1)`).
    // A transaction savepoint (SAVEPOINT in autocommit mode) is not counted in nSavepoint.
    let active_sp_depth = ctx.savepoints.len() - vtab_tx_savepoint_offset(ctx)
        + usize::from(ctx.stmt_tx.stmt_sp_slot.is_some());
    let mut vt = ctx
        .db_set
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
    ctx.db_set
        .vtab_registry_mut()
        .restore_vtab(db_name, table_name, vt);
    res?;
    ctx.db_set
        .vtab_registry_mut()
        .mark_joined_tx(db_name, table_name);
    Ok(())
}

/// Performs `VirtualTable::update` on `(db_name, table_name)`.
pub fn vtab_perform_update(
    ctx: &mut ExecContext<'_>,
    db_name: &str,
    table_name: &str,
    op: VTabUpdateOperation,
) -> Result<Option<i64>> {
    vtab_perform_update_with_conflict(ctx, db_name, table_name, op, VTabConflictMode::Abort)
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
        .db_set
        .vtab_registry_mut()
        .checkout_vtab_instance(db_name, table_name)?;
    let res = {
        let mut host_ctx = CoreVTabHostContext::new(ctx, db_name, table_name);
        host_ctx.conflict_mode = conflict_mode;
        host_ctx.nochange_cols = nochange_cols.to_vec();
        catch_callback_panic("vtab xUpdate", || vt.update(&mut host_ctx, op))
    };
    ctx.db_set
        .vtab_registry_mut()
        .restore_vtab(db_name, table_name, vt);
    res
}

/// Invokes `VirtualTable::sync` on all virtual tables participating in the current transaction
/// (retired instances included: `db->aVTrans` still holds them).
pub fn vtab_sync_all(ctx: &mut ExecContext<'_>) -> Result<()> {
    let active = ctx.db_set.vtab_registry().active_tx_instances();
    for (id, db_name, table_name) in active {
        let mut vt = ctx
            .db_set
            .vtab_registry_mut()
            .checkout_vtab_by_id(id, &table_name)?;
        let res = {
            let mut host_ctx = CoreVTabHostContext::new(ctx, &db_name, &table_name);
            host_ctx.syncing = true;
            let result = catch_callback_panic("vtab xSync", || vt.sync(&mut host_ctx));
            result.and_then(|()| host_ctx.sync_error.map_or(Ok(()), Err))
        };
        ctx.db_set.vtab_registry_mut().restore_vtab_by_id(id, vt);
        res?;
    }
    Ok(())
}

/// Invokes `VirtualTable::commit` on all virtual tables participating in the current transaction.
pub fn vtab_commit_all(ctx: &mut ExecContext<'_>) -> Result<()> {
    let active = ctx.db_set.vtab_registry().active_tx_instances();
    let mut first_err: Option<SqliteError> = None;
    for (id, db_name, table_name) in active {
        let Ok(mut vt) = ctx
            .db_set
            .vtab_registry_mut()
            .checkout_vtab_by_id(id, &table_name)
        else {
            continue;
        };
        let res = {
            let mut host_ctx = CoreVTabHostContext::new(ctx, &db_name, &table_name);
            catch_callback_panic("vtab xCommit", || vt.commit(&mut host_ctx))
        };
        let registry = ctx.db_set.vtab_registry_mut();
        registry.restore_vtab_by_id(id, vt);
        registry.leave_tx_by_id(id);
        if let Err(e) = res
            && first_err.is_none()
        {
            first_err = Some(e);
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Invokes `VirtualTable::rollback` on all virtual tables participating in the current transaction.
pub fn vtab_rollback_all(ctx: &mut ExecContext<'_>) {
    let active = ctx.db_set.vtab_registry().active_tx_instances();
    for (id, db_name, table_name) in active {
        let Ok(mut vt) = ctx
            .db_set
            .vtab_registry_mut()
            .checkout_vtab_by_id(id, &table_name)
        else {
            continue;
        };
        {
            let mut host_ctx = CoreVTabHostContext::new(ctx, &db_name, &table_name);
            let _ = catch_callback_panic("vtab xRollback", || vt.rollback(&mut host_ctx));
        }
        let registry = ctx.db_set.vtab_registry_mut();
        registry.restore_vtab_by_id(id, vt);
        registry.leave_tx_by_id(id);
    }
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
    let active = ctx.db_set.vtab_registry_mut().take_active_tx_vtabs();
    let mut result = Ok(());
    for (_, id, db_name, table_name) in &active {
        let mut vt = match ctx
            .db_set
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
        ctx.db_set.vtab_registry_mut().restore_vtab_by_id(*id, vt);
        if let Err(e) = res {
            result = Err(e);
            break;
        }
    }
    ctx.db_set.vtab_registry_mut().recycle_tx_vtab_names(active);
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
    let active = ctx.db_set.vtab_registry_mut().take_active_tx_vtabs();
    let mut result = Ok(());
    for (_, id, db_name, table_name) in &active {
        let mut vt = match ctx
            .db_set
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
        ctx.db_set.vtab_registry_mut().restore_vtab_by_id(*id, vt);
        if let Err(e) = res {
            result = Err(e);
            break;
        }
    }
    ctx.db_set.vtab_registry_mut().recycle_tx_vtab_names(active);
    result
}

/// Invokes `VirtualTable::rollback_to` on all virtual tables participating in the current transaction.
pub fn vtab_rollback_to_all(ctx: &mut ExecContext<'_>, idx: usize) -> Result<()> {
    let idx = idx.wrapping_sub(vtab_tx_savepoint_offset(ctx));
    let active = ctx.db_set.vtab_registry().active_tx_instances();
    for (id, db_name, table_name) in active {
        let mut vt = match ctx
            .db_set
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
        ctx.db_set.vtab_registry_mut().restore_vtab_by_id(id, vt);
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
        .db_set
        .vtab_registry()
        .get_connected(target_db, target_tbl)
        .is_none()
    {
        return Ok(());
    }
    let Ok(mut vt) = ctx
        .db_set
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
    ctx.db_set
        .vtab_registry_mut()
        .restore_vtab(target_db, target_tbl, vt);
    res
}

/// Flushes buffered `in_tx` virtual tables and invalidates clean shadow caches when user SQL
/// directly touches a shadow table.
pub fn vtab_on_user_shadow_access(ctx: &mut ExecContext<'_>) -> Result<()> {
    vtab_flush_shadow_all(ctx)?;
    ctx.db_set
        .vtab_registry_mut()
        .invalidate_all_shadow_caches();
    Ok(())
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
                10 => i_schema = Some(i), // schema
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

const fn builtin_function_list() -> [(&'static str, &'static str, i64, i64); 161] {
    use sqliters_codegen::builtin_funcs::BUILTIN_FUNCS;
    use sqliters_codegen::consts::SQLITE_FUNC_INTERNAL;
    use sqliters_types::FunctionFlags;
    const MASK: u32 = FunctionFlags::DETERMINISTIC.0
        | FunctionFlags::DIRECTONLY.0
        | FunctionFlags::SUBTYPE.0
        | FunctionFlags::INNOCUOUS.0;

    // The pinned native dump preserves the sqlite3BuiltinFunctions hash walk.
    // pragmaFunclistLine hides internal functions and inverts SQLITE_FUNC_UNSAFE.
    let mut rows = [("", "", 0, 0); 161];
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
