//! Adapter between the engine and the port of C's code generator (`sqliters-codegen`).
//!
//! Step V1 uses the code generator for one thing only: `EXPLAIN <stmt>` prints C's listing
//! when the generator supports the whole statement. Statements are still executed by the
//! engine's executor. This module is the single place where connection state (flags, text
//! encoding, attached databases, application functions and collations) is handed to the
//! generator; later steps add the schema objects (C's `Table` / `Column` / `Index`) here.

use std::sync::Arc;

use sqliters_codegen::builtin_funcs::{BUILTIN_FUNCS, BuiltinFunc, CONNECTION_FUNCS};
use sqliters_codegen::build_tab::SchemaRow;
use sqliters_codegen::consts::{SQLITE_DqsDML, SQLITE_LegacyFileFmt, SQLITE_TrustedSchema};
use sqliters_codegen::pragma::FunctionListAuthorization;
use sqliters_codegen::sqliteint::{PartialIndexBinding, VTable, VtabConnect, VtabModule};
use sqliters_codegen::vtab::{IndexInfo, IndexInfoHidden};
use sqliters_codegen::{Db, DbInfo, Host, PrepareResult};
use sqliters_types::{
    ErrorCode, FunctionFlags, SqliteError, TextEncoding, VTabConstraint, VTabConstraintOp, VTabIndexInfo, VTabIndexInfoCalls, VTabOrderBy,
    VTabRiskFlags, VTabScalarFunction, Value,
};
use sqliters_vdbe::vdbeaux::{FuncDef, Program};

use crate::ConnectionInner;
use crate::execution_context::{CollationRegistry, FunctionRegistry};

/// `SQLITE_FUNC_UNSAFE` (the same bit as `SQLITE_INNOCUOUS`, with the meaning inverted)
const SQLITE_FUNC_UNSAFE: u32 = 0x0020_0000;

#[derive(Clone, Copy)]
enum PrepareBindings<'a> {
    Unbound,
    Read(&'a [Value]),
    PartialIndex { root: u32, binding: PartialIndexBinding<'a> },
}

struct EngineHost<'a> {
    bindings: PrepareBindings<'a>,
    function_list_authorization: Option<FunctionListAuthorization>,
    /// `db->xAuth`: the connection's authorizer, through the memo of the statement being
    /// prepared (see [`AuthMemo`]) or, for a statement a running one prepares, directly
    authorizer: Option<(&'a crate::driver::AuthorizerSlot, Option<Arc<AuthMemo>>)>,
    /// the number of authorizer calls of this run of the generator
    auth_seq: std::cell::Cell<usize>,
    functions: &'a FunctionRegistry,
    collations: &'a CollationRegistry,
    db_set: &'a crate::db_set::DatabaseSet,
    busy_timeout: Option<i64>,
    wal_autocheckpoint: i32,
    default_locking_mode: i64,
    explain_file_control: bool,
    /// set by [`Host::note_schema_loaded`]
    schema_loaded: std::cell::Cell<bool>,
    /// Inspect preparation without invoking application virtual-table callbacks.
    suppress_vtab_callbacks: bool,
    deferred_vtab_connect: Option<&'a std::cell::Cell<bool>>,
    /// The virtual tables the generator needed but the registry has no connection for (an
    /// alter.c function after OP_ParseSchema cleared the schema): the caller connects them
    /// (C: `sqlite3VtabCallConnect()`) and runs the function again
    vtab_misses: Option<&'a std::cell::RefCell<Vec<(usize, String)>>>,
    /// The virtual-table instances handed to the generator: id -> (database, table)
    vtabs: std::cell::RefCell<Vec<(u64, String, String)>>,
    vtab_index_capture: Option<&'a std::cell::RefCell<Vec<CapturedVtabIndex>>>,
    /// The imposter tables of every database (lower case) and their `imposterTable`, computed
    /// on first use: the generator asks for each table of a schema it loads.
    imposters: std::cell::OnceCell<Vec<(usize, String, u8)>>,
}

#[derive(Debug)]
pub(crate) struct CapturedVtabIndex {
    pub(crate) db_name: String,
    pub(crate) table_name: String,
    pub(crate) input: VTabIndexInfo,
    pub(crate) output: VTabIndexInfo,
    pub(crate) rhs: Vec<Option<Value>>,
}

/// `SQLITE_INDEX_CONSTRAINT_*` -> the engine's operator.
fn vtab_op_from_c(op: u8) -> VTabConstraintOp {
    match op {
        2 => VTabConstraintOp::Eq,
        4 => VTabConstraintOp::Gt,
        8 => VTabConstraintOp::Le,
        16 => VTabConstraintOp::Lt,
        32 => VTabConstraintOp::Ge,
        64 => VTabConstraintOp::Match,
        65 => VTabConstraintOp::Like,
        66 => VTabConstraintOp::Glob,
        67 => VTabConstraintOp::Regexp,
        68 => VTabConstraintOp::Ne,
        69 => VTabConstraintOp::IsNot,
        70 => VTabConstraintOp::IsNotNull,
        71 => VTabConstraintOp::IsNull,
        72 => VTabConstraintOp::Is,
        73 => VTabConstraintOp::Limit,
        74 => VTabConstraintOp::Offset,
        x => VTabConstraintOp::Function(x),
    }
}

/// The calls of an engine module into the generator's `HiddenIndexInfo` during xBestIndex.
struct CallsAdapter<'x> {
    h: &'x mut dyn IndexInfoHidden,
    /// The `sqlite3_vtab_in(.., bHandle>=0)` requests of the module (replayed with its plan).
    in_requests: Vec<(usize, i32)>,
}

impl VTabIndexInfoCalls for CallsAdapter<'_> {
    fn vtab_in(&mut self, i_cons: usize, b_handle: i32) -> bool {
        if b_handle >= 0 {
            self.in_requests.push((i_cons, b_handle));
        }
        self.h.vtab_in(i_cons as i32, b_handle)
    }
    fn rhs_value(&mut self, i_cons: usize) -> Option<Value> {
        self.h.rhs_value(i_cons as i32).1
    }
    fn distinct(&self) -> i32 {
        self.h.distinct()
    }
    fn collation(&mut self, i_cons: usize) -> String {
        self.h.collation(i_cons as i32).unwrap_or_else(|| "BINARY".to_owned())
    }
}

/// One xBestIndex call of the module during a prepare: what it was asked and what it decided.
struct BestIndexMemoEntry {
    db: String,
    tab: String,
    input: VTabIndexInfo,
    rhs: Vec<Option<Value>>,
    distinct: i32,
    output: VTabIndexInfo,
    rc: (i32, Option<String>),
    in_requests: Vec<(usize, i32)>,
}

#[derive(Default)]
struct BestIndexMemo {
    entries: Vec<BestIndexMemoEntry>,
    cursor: usize,
}

thread_local! {
    /// C prepares a statement once, so a module's xBestIndex runs once for each plan the
    /// planner weighs. The engine can run C's code generator over the same statement more than
    /// once (a probe, then the program): while a memo is open, the first pass calls the module
    /// and later passes asking the same in the same order get its recorded answers.
    static BEST_INDEX_MEMO: std::cell::RefCell<Option<BestIndexMemo>> = const { std::cell::RefCell::new(None) };
}

thread_local! {
    /// A code generation pass whose program never runs (a diagnostic compile while the engine's
    /// own executor plans and asks the modules itself): xBestIndex is not called.
    static DRY_BEST_INDEX: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` with the modules' xBestIndex left out of C's code generator (see [`DRY_BEST_INDEX`]).
pub(crate) fn without_best_index_calls<R>(f: impl FnOnce() -> R) -> R {
    let prev = DRY_BEST_INDEX.with(|c| c.replace(true));
    let r = f();
    DRY_BEST_INDEX.with(|c| c.set(prev));
    r
}

thread_local! {
    /// While a statement is prepared ([`begin_vtab_miss_log`]): the virtual tables the
    /// generator asked for that are not connected, in the order it asked.
    static VTAB_MISSES: std::cell::RefCell<Option<Vec<(usize, String)>>> =
        const { std::cell::RefCell::new(None) };
    /// The constructor errors of the virtual tables the statement being prepared asked for
    /// and the connection could not connect (`(iDb, table, rc, zErr)`).
    static VTAB_CONNECT_ERRORS: std::cell::RefCell<Vec<(usize, String, i32, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// While a statement is prepared ([`VtabConnectErrorsScope`]): the virtual tables whose
    /// constructor already failed in this prepare (`(iDb, table)`), wherever it ran.
    static VTAB_CONSTRUCTOR_FAILED: std::cell::RefCell<Option<Vec<(usize, String)>>> =
        const { std::cell::RefCell::new(None) };
}

/// The constructor (xConnect / xCreate) of virtual table `table` of database `i_db` failed
/// while a statement is prepared: C ran it once, in the prepare (vtabCallConstructor()), so the
/// prepare is not tried again for it.
pub(crate) fn note_vtab_constructor_failed(i_db: usize, table: &str) {
    VTAB_CONSTRUCTOR_FAILED.with(|f| {
        if let Some(failed) = f.borrow_mut().as_mut() {
            failed.push((i_db, table.to_owned()));
        }
    });
}

/// Whether the constructor of `table` of database `i_db` failed in the statement being prepared.
pub(crate) fn vtab_constructor_failed(i_db: usize, table: &str) -> bool {
    VTAB_CONSTRUCTOR_FAILED.with(|f| {
        f.borrow().as_ref().is_some_and(|failed| failed.iter().any(|(d, t)| *d == i_db && t.eq_ignore_ascii_case(table)))
    })
}

fn note_vtab_miss(i_db: usize, table: &str) {
    VTAB_MISSES.with(|m| {
        if let Some(misses) = m.borrow_mut().as_mut()
            && !misses.iter().any(|(d, t)| *d == i_db && t.eq_ignore_ascii_case(table))
        {
            misses.push((i_db, table.to_owned()));
        }
    });
}

fn vtab_connect_error(i_db: usize, table: &str) -> Option<(i32, String)> {
    VTAB_CONNECT_ERRORS.with(|e| {
        e.borrow().iter().find(|(d, t, _, _)| *d == i_db && t.eq_ignore_ascii_case(table)).map(|(_, _, rc, z)| (*rc, z.clone()))
    })
}

/// Starts noting the virtual tables the generator asks to connect that are not connected
/// (C connects them as it codes the statement: sqlite3ViewGetColumnNames() /
/// sqlite3VtabCallConnect() -> vtabCallConstructor()). Returns the log of an enclosing
/// prepare, for [`end_vtab_miss_log`].
pub(crate) fn begin_vtab_miss_log() -> Option<Vec<(usize, String)>> {
    VTAB_MISSES.with(|m| m.borrow_mut().replace(Vec::new()))
}

/// The tables noted since [`begin_vtab_miss_log`] returned `outer`.
pub(crate) fn end_vtab_miss_log(outer: Option<Vec<(usize, String)>>) -> Vec<(usize, String)> {
    VTAB_MISSES.with(|m| std::mem::replace(&mut *m.borrow_mut(), outer)).unwrap_or_default()
}

/// The constructor of virtual table `table` of database `i_db` failed with `rc` and `z_err`
/// while the statement was prepared: the generator's `vtabCallConstructor()` reports it.
pub(crate) fn note_vtab_connect_error(i_db: usize, table: &str, rc: i32, z_err: String) {
    VTAB_CONNECT_ERRORS.with(|e| e.borrow_mut().push((i_db, table.to_owned(), rc, z_err)));
}

/// The constructor errors of [`note_vtab_connect_error`] belong to one prepare: entering
/// sets those of an enclosing prepare aside, dropping restores them.
/// (The failed constructors of [`note_vtab_constructor_failed`] too.)
pub(crate) struct VtabConnectErrorsScope(Vec<(usize, String, i32, String)>, Option<Vec<(usize, String)>>);

impl VtabConnectErrorsScope {
    pub(crate) fn enter() -> Self {
        Self(
            VTAB_CONNECT_ERRORS.with(|e| std::mem::take(&mut *e.borrow_mut())),
            VTAB_CONSTRUCTOR_FAILED.with(|f| f.borrow_mut().replace(Vec::new())),
        )
    }
}

impl Drop for VtabConnectErrorsScope {
    fn drop(&mut self) {
        let outer = std::mem::take(&mut self.0);
        VTAB_CONNECT_ERRORS.with(|e| *e.borrow_mut() = outer);
        let outer_failed = self.1.take();
        VTAB_CONSTRUCTOR_FAILED.with(|f| *f.borrow_mut() = outer_failed);
    }
}

/// Opens the xBestIndex memo of one statement; `false` when one is open already.
#[doc(hidden)]
pub fn begin_best_index_memo() -> bool {
    BEST_INDEX_MEMO.with(|m| {
        let mut m = m.borrow_mut();
        if m.is_some() {
            return false;
        }
        *m = Some(BestIndexMemo::default());
        true
    })
}

/// Closes the memo [`begin_best_index_memo`] opened.
#[doc(hidden)]
pub fn end_best_index_memo() {
    BEST_INDEX_MEMO.with(|m| *m.borrow_mut() = None);
}

/// A code generation pass begins: the module's calls are compared from the first again.
fn best_index_memo_new_pass() {
    BEST_INDEX_MEMO.with(|m| {
        if let Some(memo) = m.borrow_mut().as_mut() {
            memo.cursor = 0;
        }
    });
}

/// `sqlite3CreateFunc()`: the `funcFlags` of an application-defined function.
pub(crate) fn func_flags(flags: FunctionFlags) -> u32 {
    let extra = flags.0
        & (FunctionFlags::DETERMINISTIC.0
            | FunctionFlags::DIRECTONLY.0
            | FunctionFlags::SUBTYPE.0
            | FunctionFlags::INNOCUOUS.0
            | FunctionFlags::RESULT_SUBTYPE.0);
    // The SQLITE_INNOCUOUS flag is the same bit as SQLITE_FUNC_UNSAFE. But the meaning is
    // inverted. So flip the bit.
    1 /* SQLITE_UTF8 */ | (extra ^ SQLITE_FUNC_UNSAFE)
}

/// The public function registration APIs supply SQLITE_UTF8 to sqlite3CreateFunc.
pub(crate) fn registration_replaces_definition(
    functions: &FunctionRegistry,
    name: &str,
    arity: Option<usize>,
) -> bool {
    if functions.scalar_mask_matches(name, arity) {
        return false;
    }
    let scalar = arity.map_or_else(
        || functions.has_scalar_overload(name, None).then_some(None),
        |argc| functions.find_scalar(name, argc).map(|definition| definition.arity),
    );
    let aggregates = functions.aggregate_overloads(name);
    let n_arg = arity.map_or(-1, |argc| argc as i16);
    let exact_utf8 = |&(candidate, registered_arity, flags, _, _, _): &BuiltinFunc| {
        candidate.eq_ignore_ascii_case(name) && registered_arity == n_arg
            && flags & sqliters_codegen::consts::SQLITE_FUNC_ENCMASK == TextEncoding::Utf8 as u32
    };
    if scalar == Some(arity)
        || aggregates.iter().any(|&(registered_arity, _, _)| registered_arity == arity)
        || CONNECTION_FUNCS.iter().any(exact_utf8)
    {
        return true;
    }
    // A compatible connection-local overload takes precedence even if a
    // built-in with the requested arity would otherwise be a better match.
    if scalar.is_some()
        || aggregates.iter().any(|&(registered_arity, _, _)| registered_arity.is_none())
        || CONNECTION_FUNCS.iter().any(|&(candidate, registered_arity, _, _, _, _)| {
            candidate.eq_ignore_ascii_case(name) && registered_arity == -1
        })
    {
        return false;
    }
    BUILTIN_FUNCS.iter().any(exact_utf8)
}

/// The function catalog used when the legacy compiler needs C's function flags.
pub(crate) struct FunctionHost<'a>(pub &'a FunctionRegistry);

impl Host for FunctionHost<'_> {
    fn find_collation(&self, _name: &str) -> Option<String> {
        None
    }

    fn deleted_user_arities(&self, name: &str) -> Vec<i16> {
        self.0.deleted_scalar_arities(name).iter()
            .map(|arity| arity.map_or(-1, |argc| argc as i16))
            .collect()
    }

    fn user_functions(&self, name: &str) -> Vec<Arc<FuncDef>> {
        // The functions every connection of the reference build registers at open (FTS5,
        // R-Tree, MATCH) are described by the generator's own table, with C's flags.
        // The MATCH stub has those same flags in the registry. Include its definitions so
        // the compiler can also see application replacements and additional arities.
        if !name.eq_ignore_ascii_case("match")
            && CONNECTION_FUNCS.iter().any(|f| f.0.eq_ignore_ascii_case(name))
        {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (arity, flags) in self.0.scalar_overloads(name) {
            out.push(Arc::new(FuncDef {
                n_arg: arity.map_or(-1, |n| n as i16),
                func_flags: self.0.c_like_flags(name, arity).unwrap_or_else(|| func_flags(flags)),
                name: name.to_ascii_lowercase(),
                user_data: -1,
                x_finalize: false,
                x_value: false,
                vtab_scalar: None,
            }));
        }
        for (arity, flags, supports_window) in self.0.aggregate_overloads(name) {
            out.push(Arc::new(FuncDef {
                n_arg: arity.map_or(-1, |n| n as i16),
                func_flags: self.0.c_like_flags(name, arity).unwrap_or_else(|| func_flags(flags)),
                name: name.to_ascii_lowercase(),
                user_data: -1,
                x_finalize: true,
                x_value: supports_window,
                vtab_scalar: None,
            }));
        }
        out
    }
}

impl Host for EngineHost<'_> {
    fn prepare_interrupt_pending(&self) -> bool {
        self.deferred_vtab_connect.is_some()
    }

    fn bound_value(&self, i_var: usize) -> Option<Value> {
        let PrepareBindings::Read(values) = self.bindings else { return None };
        values.get(i_var.checked_sub(1)?)
            .filter(|v| !matches!(v, Value::Null)).cloned()
    }

    fn partial_index_predicate_binding(&self, root_pgno: u32) -> Option<PartialIndexBinding<'_>> {
        match self.bindings {
            PrepareBindings::PartialIndex { root, binding } if root == root_pgno => Some(binding),
            _ => None,
        }
    }

    fn pragma_collations(&self) -> Option<Vec<String>> {
        Some(self.collations.all_collation_names())
    }
    fn pragma_module_names(&self) -> Option<Vec<String>> {
        Some(self.db_set.vtab_registry().module_names_in_hash_order())
    }
    fn authorize(
        &self,
        code: i32,
        z_arg1: Option<&str>,
        z_arg2: Option<&str>,
        z_arg3: Option<&str>,
        z_auth_context: Option<&str>,
    ) -> i32 {
        let Some((slot, memo)) = &self.authorizer else {
            return 0;
        };
        let k = self.auth_seq.get();
        self.auth_seq.set(k + 1);
        match memo {
            Some(memo) => memo.call(slot, k, code, [z_arg1, z_arg2, z_arg3, z_auth_context]),
            None => slot.call(code, z_arg1, z_arg2, z_arg3, z_auth_context),
        }
    }

    fn pragma_function_list_authorization(&self) -> Option<FunctionListAuthorization> {
        self.function_list_authorization
    }
    fn pragma_function_list(&self) -> Option<Vec<Vec<Value>>> {
        Some(crate::engine::pragma_function_list(self.functions).rows)
    }
    fn pragma_file_control(&self, i_db: usize, name: &str, value: Option<&str>)
        -> sqliters_types::Result<Option<String>> {
        if !self.explain_file_control {
            return Ok(None);
        }
        self.db_set.pragma_file_control(sqliters_types::DatabaseId(i_db), name, value)
    }
    fn pragma_temp_directory(&self) -> Option<String> {
        sqliters_vfs::temporary_directory()
    }
    fn pragma_mmap_size(&self, i_db: usize, request: Option<i64>) -> Option<sqliters_types::Result<Option<i64>>> {
        let slot = self.db_set.slots().get(i_db)?;
        if i_db == 1 && slot.btree.is_none() { return Some(Ok(None)); }
        Some(slot.btree.as_ref()?.pager().predict_mmap_size(request))
    }
    fn pragma_text(&self, i_db: usize, name: &str) -> Option<String> {
        if name == "lock_status" {
            // PRAGMA lock_status: sqlite3_file_control(SQLITE_FCNTL_LOCKSTATE) of the database
            // file; "closed" without a pager, None ("unknown") when no file answers (a TEMP
            // database still in the page cache has no file yet)
            let slot = self.db_set.slots().get(i_db)?;
            let Some(bt) = slot.btree.as_ref() else { return Some("closed".to_owned()) };
            if i_db == 1
                && self.db_set.temp_store() == crate::db_set::TempStoreMode::Default
                && bt.pager().page_count() <= bt.pager().cache_size().unsigned_abs()
            {
                return None;
            }
            return bt.pager().lock_state_for_diagnostics().ok().flatten().map(|l| l.as_diagnostic_str().to_owned());
        }
        if name != "filename" { return None; }
        let slot = self.db_set.slots().get(i_db)?;
        // The generator can predict opening an unnamed TEMP Btree before the
        // real prepare effects are applied to the connection.
        if i_db == 1 && slot.btree.is_none() { return Some(String::new()); }
        match slot.btree.as_ref()?.db_path() {
            Some(path) => path.to_str().map(str::to_owned),
            None => Some(String::new()),
        }
    }
    fn note_pragma_effect(&self, effect: sqliters_codegen::pragma::PrepareEffect) {
        C_PRAGMA_EFFECTS.with(|effects| effects.borrow_mut().push(effect));
    }
    fn pragma_int(&self, i_db: usize, name: &str) -> Option<i64> {
        if name == "temp_store" { return Some(self.db_set.temp_store().as_int()); }
        if name == "temp_transaction" {
            return Some(i64::from(self.db_set.slots().get(1)?.btree.as_ref()
                .is_some_and(|bt| bt.transaction_state() != sqliters_pager::TransactionState::Open)));
        }
        if name == "default_locking_mode" { return Some(self.default_locking_mode); }
        if name == "busy_timeout" { return self.busy_timeout; }
        if name == "wal_autocheckpoint" { return Some(i64::from(self.wal_autocheckpoint)); }
        if i_db == 1 && name == "cache_size" {
            return Some(i64::from(self.db_set.temp_schema_cache_size()));
        }
        let slot = self.db_set.slots().get(i_db)?;
        if i_db == 1 && slot.btree.is_none() {
            if name == "locking_mode" { return Some(1); }
            if name == "locking_mode_settable" { return Some(0); }
        }
        if i_db == 1 && slot.btree.is_none() && name == "cache_spill" {
            let size = u32::try_from(self.db_set.next_page_size).ok()
                .filter(|n| sqliters_pager::DatabaseHeader::is_valid_page_size(*n))
                .unwrap_or(self.db_set.attach_page_size());
            return Some(i64::from(sqliters_pager::Pager::initial_spill_size(size)));
        }
        // A read-only generator inspection predicts sqlite3OpenTempDatabase without
        // opening the real TEMP Btree. Its new BtShared has no fixed size or auto-vacuum
        // flags (btree.c:2729–2755), before this PRAGMA's prepare effects are applied.
        if i_db == 1 && slot.btree.is_none()
            && matches!(name, "auto_vacuum" | "auto_vacuum_fixed")
        {
            return Some(0);
        }
        let bt = slot.btree.as_ref()?;
        match name {
            "page_size" => Some(i64::from(bt.pager().page_size())),
            "locking_mode" => Some(i64::from(bt.pager().locking_mode() == sqliters_pager::LockingMode::Exclusive)),
            "locking_mode_settable" => Some(i64::from(bt.pager().can_set_locking_mode())),
            "auto_vacuum" => Some(bt.auto_vacuum_mode() as i64),
            "auto_vacuum_fixed" => Some(i64::from(bt.pager().is_page_size_fixed())),
            "cache_size" => Some(i64::from(bt.schema_cache_size())),
            "cache_spill" => Some(i64::from(bt.pager().spill_size())),
            "journal_size_limit" => Some(bt.pager().journal_size_limit()),
            "secure_delete" => Some(i64::from(bt.secure_delete_setting())),
            "synchronous" => Some(if i_db == 1 { 0 } else { i64::from(bt.pager().synchronous()) }),
            _ => None,
        }
    }
    fn note_schema_loaded(&self) {
        self.schema_loaded.set(true);
    }

    fn note_temp_opened(&self) {
        C_TEMP_OPENED.with(|c| c.set(true));
    }

    fn deleted_user_arities(&self, name: &str) -> Vec<i16> {
        FunctionHost(self.functions).deleted_user_arities(name)
    }

    fn user_functions(&self, name: &str) -> Vec<Arc<FuncDef>> {
        FunctionHost(self.functions).user_functions(name)
    }

    fn find_collation(&self, name: &str) -> Option<String> {
        self.collations.registered_name(name)
    }

    fn table_imposter(&self, i_db: usize, name: &str) -> u8 {
        let imposters = self.imposters.get_or_init(|| {
            self.db_set
                .slots()
                .iter()
                .enumerate()
                .flat_map(|(i, slot)| {
                    slot.schema.tables.iter().filter(|t| t.imposter != 0)
                        .map(move |t| (i, t.name.to_ascii_lowercase(), t.imposter))
                })
                .collect()
        });
        imposters.iter().find(|(i, n, _)| *i == i_db && n.eq_ignore_ascii_case(name)).map_or(0, |e| e.2)
    }

    fn temp_trigger_detached(&self, name: &str) -> bool {
        self.db_set.slots().get(1).is_some_and(|temp| {
            temp.schema.triggers.iter().any(|tr| tr.detached_to_temp && tr.name.eq_ignore_ascii_case(name))
        })
    }

    fn schema_rows(&self, i_db: usize) -> Vec<SchemaRow> {
        let Some(slot) = self.db_set.slots().get(i_db) else { return Vec::new() };
        let schema = &slot.schema;
        // "SELECT*FROM sqlite_schema ORDER BY rowid": every object with its row
        let mut rows: Vec<(i64, SchemaRow)> = Vec::new();
        for t in &schema.tables {
            rows.push((
                t.schema_rowid,
                SchemaRow { ty: "table".into(), name: t.name.clone(), tbl_name: t.name.clone(), rootpage: t.root_pgno, sql: Some(t.raw_sql.clone()) },
            ));
        }
        for ix in &schema.indexes {
            rows.push((
                ix.schema_rowid,
                SchemaRow { ty: "index".into(), name: ix.name.clone(), tbl_name: ix.table_name.clone(), rootpage: ix.root_pgno, sql: ix.raw_sql.clone() },
            ));
        }
        for v in &schema.views {
            rows.push((v.schema_rowid, SchemaRow { ty: "view".into(), name: v.name.clone(), tbl_name: v.name.clone(), rootpage: 0, sql: Some(v.raw_sql.clone()) }));
        }
        for vt in &schema.virtual_tables {
            rows.push((vt.schema_rowid, SchemaRow { ty: "table".into(), name: vt.name.clone(), tbl_name: vt.name.clone(), rootpage: 0, sql: Some(vt.sql.clone()) }));
        }
        for tr in &schema.triggers {
            rows.push((
                tr.schema_rowid,
                SchemaRow { ty: "trigger".into(), name: tr.name.clone(), tbl_name: tr.tbl_name.clone(), rootpage: 0, sql: Some(tr.raw_sql.clone()) },
            ));
        }
        rows.sort_by_key(|(rowid, _)| *rowid);
        rows.into_iter().map(|(_, r)| r).collect()
    }

    fn stat1_rows(&self, i_db: usize) -> Vec<(String, Option<String>, String)> {
        // analysisLoader() sees the rows in the order its "SELECT tbl,idx,stat FROM
        // sqlite_stat1" scan returned them: reversed under PRAGMA reverse_unordered_selects
        self.db_set.slots().get(i_db).map_or_else(Vec::new, |s| {
            // (C's in-memory statistics: the rows it read, not the ones written since)
            let mut rows = s.c_stat_rows.clone().unwrap_or_else(|| s.schema.stat1_rows.clone());
            if s.c_stat_reverse {
                rows.reverse();
            }
            rows
        })
    }

    fn rowest_clamped_tables(&self, i_db: usize) -> Vec<String> {
        self.db_set
            .slots()
            .get(i_db)
            .map_or_else(Vec::new, |s| s.c_rowest_tables.iter().cloned().collect())
    }

    fn note_rowest_clamped(&self, i_db: usize, table: &str) {
        C_ROWEST.with(|c| c.borrow_mut().push((i_db, table.to_ascii_lowercase())));
    }

    fn maybe_reanalyze_tables(&self, i_db: usize) -> Vec<String> {
        self.db_set.slots().get(i_db).map_or_else(Vec::new, |s| {
            s.c_maybe_reanalyze
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .cloned()
                .collect()
        })
    }

    fn note_maybe_reanalyze(&self, i_db: usize, table: &str) {
        if let Some(s) = self.db_set.slots().get(i_db) {
            s.c_maybe_reanalyze
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(table.to_ascii_lowercase());
        }
    }

    fn rowest_clamped(&self, i_db: usize) -> bool {
        self.db_set
            .slots()
            .get(i_db)
            .is_some_and(|s| s.c_rowest_clamped)
    }

    fn tbl_hash_log(&self, i_db: usize) -> Option<(Vec<String>, Vec<(bool, String)>)> {
        self.db_set
            .slots()
            .get(i_db)
            .and_then(|s| s.c_tbl_hash.clone())
    }

    fn take_schema_cache(&self) -> Option<Box<sqliters_codegen::sqliteint::SchemaCache>> {
        self.db_set.c_schema_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    }

    fn keep_schema_cache(&self, cache: Box<sqliters_codegen::sqliteint::SchemaCache>) {
        *self.db_set.c_schema_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cache);
    }

    fn schema_log_position(&self, i_db: usize) -> Option<sqliters_codegen::sqliteint::SchemaPos> {
        let slot = self.db_set.slots().get(i_db)?;
        Some(sqliters_codegen::sqliteint::SchemaPos {
            database: slot.schema_instance_id.0,
            generation: slot.c_clear_seq,
            n_event: slot.c_schema_log.len(),
            fingerprint: slot.catalog_fingerprint(),
        })
    }

    fn schema_events_since(&self, i_db: usize, at: sqliters_codegen::sqliteint::SchemaPos)
        -> Option<(sqliters_codegen::sqliteint::SchemaPos, Vec<sqliters_codegen::sqliteint::SchemaEvent>)>
    {
        let slot = self.db_set.slots().get(i_db)?;
        let n = slot.c_schema_log.len();
        if slot.schema_instance_id.0 != at.database || slot.c_clear_seq != at.generation
            || !slot.c_loaded || at.n_event > n
        {
            return None;
        }
        // (the schema rows changed by the noted changes only: otherwise the objects are
        // loaded again)
        let expected = if at.n_event < n { slot.c_schema_log[n - 1].1 } else { at.fingerprint };
        let now = slot.catalog_fingerprint();
        if expected != now {
            return None;
        }
        let events = slot.c_schema_log[at.n_event..].iter().map(|(e, _)| e.clone()).collect();
        Some((sqliters_codegen::sqliteint::SchemaPos { n_event: n, fingerprint: now, ..at }, events))
    }

    fn created_since_load(&self, i_db: usize, name: &str) -> bool {
        self.db_set.slots().get(i_db).is_some_and(|s| s.c_incremental.contains(name))
    }

    fn vtab_module(&self, name: &str, lazy: bool) -> Option<VtabModule> {
        if self.suppress_vtab_callbacks && self.deferred_vtab_connect.is_none() { return None; }
        let reg = self.db_set.vtab_registry();
        let (module, reg_name) = match reg.get_module(name) {
            Some(m) => (m, reg.registered_module_name(name).unwrap_or(name).to_owned()),
            None if lazy => {
                let (reg_name, m) = crate::vtab::VTabRegistry::lazy_module(name)?;
                (m, reg_name)
            }
            None => return None,
        };
        let has_integrity = ["fts3", "fts4", "fts5", "rtree", "rtree_i32", "geopoly"]
            .iter()
            .any(|m| reg_name.eq_ignore_ascii_case(m));
        Some(VtabModule {
            name: reg_name,
            eponymous: module.is_eponymous(),
            shadow_names: module.shadow_table_suffixes().iter().map(|s| (*s).to_owned()).collect(),
            // the built-in modules whose C sqlite3_module (iVersion 4) has an xIntegrity
            has_integrity,
        })
    }

    fn vtab_connect(&self, i_db: usize, table: &str, _module: &str, _args: &[String], eponymous: bool) -> VtabConnect {
        if let Some(deferred) = self.deferred_vtab_connect {
            deferred.set(true);
        }
        if self.suppress_vtab_callbacks { return VtabConnect::Unsupported; }
        let Some(slot) = self.db_set.slots().get(i_db) else { return VtabConnect::Unsupported };
        let reg = self.db_set.vtab_registry();
        // (the engine connects the virtual tables a statement names before the generator runs,
        // see `prepare_in_session()`; a table it could not connect stays unsupported. An
        // eponymous table may be connected under the schema the statement named.)
        let entry = reg.get_connected(&slot.name, table).or_else(|| if eponymous { reg.get_connected_eponymous(table) } else { None });
        let Some(entry) = entry else {
            if let Some(misses) = self.vtab_misses {
                misses.borrow_mut().push((i_db, table.to_owned()));
            } else if let Some((rc, z_err)) = vtab_connect_error(i_db, table) {
                // (the connection ran the constructor for this prepare and it failed)
                return VtabConnect::Err(rc, z_err);
            } else {
                note_vtab_miss(i_db, table);
            }
            return VtabConnect::Unsupported;
        };
        let crate::vtab::VTabInstanceState::Available(vt) = &entry.state else { return VtabConnect::Unsupported };
        let has_scalar_overloads = match crate::vtab::catch_callback_panic("vtab xFindFunction capability", || {
            Ok(vt.has_scalar_overloads())
        }) {
            Ok(supported) => supported,
            Err(error) => return VtabConnect::Err(error.extended_code, error.message),
        };
        // pModule->xRename!=0
        let has_rename = vt.has_rename();
        // An address names the instance (C lists `vtab:%p`): the one of the registry entry (a
        // module's table object can have size zero)
        let id = entry.p4_id;
        let mut ids = self.vtabs.borrow_mut();
        if !ids.iter().any(|(i, _, _)| *i == id) {
            ids.push((id, entry.db_name.clone(), entry.table_name.clone()));
        }
        let d = &entry.declared;
        VtabConnect::Ok {
            vtab: VTable {
                id,
                module_name: entry.module_name.clone(),
                b_constraint: d.constraint_support,
                b_all_schemas: d.uses_all_schemas,
                // (the engine's module-level risk flags stand in for sqlite3_vtab_config() calls
                // a module would make in xConnect: the same flags the engine's own checks use)
                e_vtab_risk: match entry.effective_risk_flags() {
                    VTabRiskFlags::Innocuous => sqliters_codegen::sqliteint::SQLITE_VTABRISK_Low,
                    VTabRiskFlags::DirectOnly => sqliters_codegen::sqliteint::SQLITE_VTABRISK_High,
                    _ => sqliters_codegen::sqliteint::SQLITE_VTABRISK_Normal,
                },
                has_find_function: d.find_function || has_scalar_overloads,
                has_update: !entry.is_read_only && !entry.is_eponymous_only,
                has_rename,
            },
            declare: Some(d.declare_sql.clone()).filter(|s| !s.is_empty()),
        }
    }

    fn vtab_best_index(&self, vtab_id: u64, info: &mut IndexInfo, hidden: &mut dyn IndexInfoHidden) -> (i32, Option<String>) {
        let found = self.vtabs.borrow().iter().find(|(i, _, _)| *i == vtab_id).map(|(_, d, t)| (d.clone(), t.clone()));
        let Some((db, tab)) = found else { return (1, None) };
        let reg = self.db_set.vtab_registry();
        let Some(entry) = reg.get_connected(&db, &tab) else { return (1, None) };
        let crate::vtab::VTabInstanceState::Available(vt) = &entry.state else { return (1, None) };
        let mut v = VTabIndexInfo::new(
            info.a_constraint
                .iter()
                .enumerate()
                .map(|(i, c)| VTabConstraint {
                    i_column: c.i_column,
                    op: vtab_op_from_c(c.op),
                    usable: c.usable,
                    in_values: hidden.vtab_in(i as i32, -1),
                })
                .collect(),
            info.a_order_by.iter().map(|o| VTabOrderBy { i_column: o.i_column, desc: o.desc }).collect(),
        );
        // the inputs C's whereLoopAddVirtualOne() initialized
        v.idx_num = info.idx_num;
        v.idx_str = info.idx_str.clone();
        v.order_by_consumed = info.order_by_consumed;
        v.estimated_cost = info.estimated_cost;
        v.estimated_rows = info.estimated_rows;
        v.idx_flags = info.idx_flags as u32;
        v.col_used = info.col_used;
        if DRY_BEST_INDEX.with(std::cell::Cell::get) {
            // (the plan of a program that never runs: the input as it is)
            return (0, None);
        }
        let capture_input = self.vtab_index_capture.map(|capture| (capture, v.clone()));
        let memo_key = BEST_INDEX_MEMO.with(|m| m.borrow().is_some()).then(|| {
            let rhs: Vec<Option<Value>> = (0..info.a_constraint.len()).map(|i| hidden.rhs_value(i as i32).1).collect();
            (v.clone(), rhs, hidden.distinct())
        });
        // (a later pass of the same prepare: the answer the module gave to the same question)
        let replay = memo_key.as_ref().and_then(|(input, rhs, distinct)| {
            BEST_INDEX_MEMO.with(|m| {
                let mut m = m.borrow_mut();
                let memo = m.as_mut()?;
                let e = memo.entries.get(memo.cursor)?;
                if e.db == db && e.tab == tab && e.input == *input && e.rhs == *rhs && e.distinct == *distinct {
                    memo.cursor += 1;
                    Some((e.output.clone(), e.rc.clone(), e.in_requests.clone()))
                } else {
                    None
                }
            })
        });
        let r = if let Some((output, rc, in_requests)) = replay {
            v = output;
            for (i, b) in in_requests {
                hidden.vtab_in(i as i32, b);
            }
            match rc {
                (0, _) => Ok(()),
                (19, _) => Err(SqliteError::new(ErrorCode::Constraint, String::new())),
                (code, msg) => Err(SqliteError::with_extended(code, msg.unwrap_or_default())),
            }
        } else {
            let mut calls = CallsAdapter { h: hidden, in_requests: Vec::new() };
            let r = vt.best_index_calls(&mut v, &mut calls);
            let in_requests = calls.in_requests;
            if let Some((input, rhs, distinct)) = memo_key {
                let rc = match &r {
                    Ok(()) => (0, None),
                    Err(e) if e.code == ErrorCode::Constraint => (19, None),
                    Err(e) => (e.code as i32, Some(e.message.clone())),
                };
                BEST_INDEX_MEMO.with(|m| {
                    if let Some(memo) = m.borrow_mut().as_mut() {
                        memo.entries.truncate(memo.cursor);
                        memo.entries.push(BestIndexMemoEntry {
                            db: db.clone(), tab: tab.clone(), input, rhs, distinct,
                            output: v.clone(), rc, in_requests,
                        });
                        memo.cursor += 1;
                    }
                });
            }
            r
        };
        if let Some((capture, input)) = capture_input {
            let rhs = input.constraints.iter().enumerate().map(|(index, constraint)| {
                if matches!(constraint.op, VTabConstraintOp::Ge | VTabConstraintOp::Lt) {
                    hidden.rhs_value(index as i32).1
                } else {
                    None
                }
            }).collect();
            capture.borrow_mut().push(
                CapturedVtabIndex {
                    db_name: db,
                    table_name: tab,
                    input,
                    output: v.clone(),
                    rhs,
                },
            );
        }
        for (u, cu) in info.a_constraint_usage.iter_mut().zip(v.constraint_usage.iter()) {
            u.argv_index = cu.argv_index as i32;
            u.omit = cu.omit;
        }
        info.idx_num = v.idx_num;
        info.need_to_free_idx_str = v.need_to_free_idx_str;
        info.idx_str = v.idx_str;
        info.order_by_consumed = v.order_by_consumed;
        info.estimated_cost = v.estimated_cost;
        info.estimated_rows = v.estimated_rows;
        info.idx_flags = v.idx_flags as i32;
        match r {
            Ok(()) => (0, None),
            Err(e) if e.code == ErrorCode::Constraint => (19, None),
            Err(e) => (e.code as i32, Some(e.message)),
        }
    }

    fn vtab_find_scalar(
        &self,
        vtab_id: u64,
        n_arg: i32,
        name: &str,
    ) -> sqliters_types::Result<(i32, Option<VTabScalarFunction>)> {
        let found = self.vtabs.borrow().iter().find(|(i, _, _)| *i == vtab_id).map(|(_, d, t)| (d.clone(), t.clone()));
        let Some((db, tab)) = found else { return Ok((0, None)) };
        let reg = self.db_set.vtab_registry();
        let Some(entry) = reg.get_connected(&db, &tab) else { return Ok((0, None)) };
        if let crate::vtab::VTabInstanceState::Available(table) = &entry.state
            && let Ok(arity) = usize::try_from(n_arg)
            && let Some(callback) = table.find_function(name, arity)
            && callback.result_code() != 0
        {
            return Ok((callback.result_code(), Some(callback)));
        }
        // fts5FindFunctionMethod(): the auxiliary functions of FTS5 (fts5FindAuxiliary())
        if entry.declared.find_function
            && entry.module_name.eq_ignore_ascii_case("fts5")
            && reg.fts5_aux_registry().has_auxiliary(name)
        {
            Ok((1, None))
        } else {
            Ok((0, None))
        }
    }

    fn table_unsupported(&self, _i_db: usize, _name: &str) -> Option<&'static str> {
        // (the generator's schema objects keep the statistics C keeps: SchemaCache)
        None
    }
}

thread_local! {
    static C_PRAGMA_EFFECTS: std::cell::RefCell<Vec<sqliters_codegen::pragma::PrepareEffect>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Set when a prepare of the generator found that C's `sqlite3OpenTempDatabase()` opened the
    /// temp database (see [`take_c_temp_opened`]).
    static C_TEMP_OPENED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn take_c_pragma_effects() -> Vec<sqliters_codegen::pragma::PrepareEffect> {
    C_PRAGMA_EFFECTS.with(|effects| std::mem::take(&mut *effects.borrow_mut()))
}

/// True (once) if a generator prepare since the last call opened C's temp database: the caller
/// opens the engine's temp database too (C's `db->aDb[1].pBt` is set from then on).
pub(crate) fn take_c_temp_opened() -> bool {
    C_TEMP_OPENED.with(|c| c.replace(false))
}

thread_local! {
    /// [`without_authorizer`] is running
    static C_NO_AUTHORIZER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with generator runs that do not call the connection's authorizer (a measurement
/// that is not a statement of the application).
pub(crate) fn without_authorizer<T>(f: impl FnOnce() -> T) -> T {
    let prev = C_NO_AUTHORIZER.with(|c| c.replace(true));
    let r = f();
    C_NO_AUTHORIZER.with(|c| c.set(prev));
    r
}

thread_local! {
    /// Tables whose row estimate a generator prepare found C's CREATE INDEX raising (see
    /// [`take_c_rowest_clamped`]).
    static C_ROWEST: std::cell::RefCell<Vec<(usize, String)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The (database, table) pairs whose `nRowLogEst` C's `sqlite3CreateIndex()` raised during the
/// generator prepares since the last call: the caller records them (`DbSlot::c_rowest_tables`).
pub(crate) fn take_c_rowest_clamped() -> Vec<(usize, String)> {
    C_ROWEST.with(|c| std::mem::take(&mut *c.borrow_mut()))
}

thread_local! {
    /// [`c_prepare_quiet`] is running: no verification dumps.
    static C_QUIET: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The prepare is the one whose program runs: sqlite3Pragma's file control
    /// (SQLITE_FCNTL_PRAGMA) belongs to it.
    static C_FILE_CONTROL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// [`c_prepare`] for a side effect of C's prepare only (the program is not used): the
/// verification dumps of the planner are not written.
pub(crate) fn c_prepare_quiet(inner: &ConnectionInner, sql: &str) -> (PrepareResult, usize, bool) {
    C_QUIET.with(|c| c.set(true));
    let r = c_prepare(inner, sql);
    C_QUIET.with(|c| c.set(false));
    r
}

/// [`c_prepare_quiet`] for the prepare whose program the machine runs: sqlite3Pragma first
/// offers the pragma to the VFS (SQLITE_FCNTL_PRAGMA), as C does.
pub(crate) fn c_prepare_with_file_control(inner: &ConnectionInner, sql: &str) -> (PrepareResult, usize, bool) {
    C_FILE_CONTROL.with(|c| c.set(true));
    let r = c_prepare_quiet(inner, sql);
    C_FILE_CONTROL.with(|c| c.set(false));
    r
}

/// Run C's parser and code generator over one statement (`sqlite3Prepare`).
/// The third value: C's `sqlite3Init()` loaded the schemas during this prepare.
pub(crate) fn c_prepare(inner: &ConnectionInner, sql: &str) -> (PrepareResult, usize, bool) {
    c_prepare_impl(inner, sql, false, PrepareBindings::Unbound, None, false, None, &inner.functions, None, None)
}

/// Prepare a single virtual-table read and retain its actual xBestIndex result for Engine.
pub(crate) fn c_prepare_vtab_pattern(
    inner: &ConnectionInner, sql: &str, values: Option<&[Value]>,
) -> (PrepareResult, Option<CapturedVtabIndex>) {
    let capture = std::cell::RefCell::new(Vec::new());
    let bindings = values.map_or(PrepareBindings::Unbound, PrepareBindings::Read);
    let quiet = C_QUIET.with(|c| c.replace(true));
    let (result, _, _) = c_prepare_impl(
        inner, sql, false, bindings, None, false, None, &inner.functions, None, Some(&capture),
    );
    C_QUIET.with(|c| c.set(quiet));
    let mut plans = capture.into_inner();
    let selected = if plans.len() == 1 { plans.pop() } else { None };
    (result, selected)
}

/// Compile only after the engine's direct PRAGMA authorization returned its decision.
pub(crate) fn c_prepare_authorized_function_list(
    inner: &ConnectionInner, sql: &str, authorization: FunctionListAuthorization,
) -> PrepareResult {
    let quiet = C_QUIET.with(|c| c.replace(true));
    let result = c_prepare_impl(
        inner, sql, false, PrepareBindings::Unbound, None, false, None, &inner.functions,
        Some(authorization), None,
    ).0;
    C_QUIET.with(|c| c.set(quiet));
    result
}

/// Recompile with the old statement's parameter values (pParse->pReprepare).
pub(crate) fn c_prepare_bound(inner: &ConnectionInner, sql: &str, values: &[Value]) -> (PrepareResult, usize, bool) {
    c_prepare_impl(inner, sql, false, PrepareBindings::Read(values), None, false, None, &inner.functions, None, None)
}

pub(crate) fn c_prepare_bound_partial_index(
    inner: &ConnectionInner,
    sql: &str,
    root: u32,
    binding: PartialIndexBinding<'_>,
) -> (PrepareResult, usize, bool) {
    c_prepare_impl(inner, sql, false, PrepareBindings::PartialIndex { root, binding }, None, false, None, &inner.functions, None, None)
}

pub(crate) fn c_prepare_table_scan(
    inner: &ConnectionInner, sql: &str, values: Option<&[Value]>, root: u32,
) -> PrepareResult {
    let bindings = values.map_or(PrepareBindings::Unbound, PrepareBindings::Read);
    c_prepare_impl(inner, sql, false, bindings, None, false, Some(root), &inner.functions, None, None).0
}

pub(crate) fn c_explain_bound(inner: &ConnectionInner, sql: &str, values: &[Value]) -> CExplain {
    match c_prepare_bound(inner, sql, values).0 {
        PrepareResult::Program(p) => CExplain::Program(Arc::new(*p)),
        PrepareResult::Error { code, message, offset } => CExplain::Error { code, message, offset },
        PrepareResult::Unsupported(_) => CExplain::Unsupported,
    }
}

/// SELECT decisions made by C's compiler with the schema cache assumed unloaded.
/// A false `reads_schema` proves this prepare does not need a schema load even
/// after RESET. A returned program also describes execution's Btree use.
pub(crate) struct SelectSchemaUse {
    pub reads_schema: bool,
    pub btree_mask: Option<u32>,
    pub is_reader: Option<bool>,
    pub has_like: bool,
    pub has_text_register_read: bool,
    pub sorter_owns_rows: bool,
    pub smimask: u32,
}

pub(crate) fn program_has_like(p: &sqliters_vdbe::vdbeaux::Program) -> bool {
    p.references_like || p.a_op.iter().any(|op| match &op.p4 {
        sqliters_vdbe::vdbeaux::P4::FuncDef(f) => f.name.eq_ignore_ascii_case("like"),
        sqliters_vdbe::vdbeaux::P4::FuncCtx(c) => c.p_func.name.eq_ignore_ascii_case("like"),
        _ => false,
    })
}

fn is_text_register_observer(name: &str) -> bool {
    ["hex", "length", "octet_length", "unicode", "quote", "unistr_quote"].iter()
        .any(|builtin| name.eq_ignore_ascii_case(builtin))
}

/// The initial schema probe can run before the table catalog is loaded.
pub(crate) fn has_table_text_register_projection(stmt: Option<&sqliters_syntax::Stmt>) -> bool {
    use sqliters_syntax::{Expr, ResultColumn, SelectCore, Stmt};
    let Some(Stmt::Select(select)) = stmt else { return false; };
    let SelectCore::Select { projection, from: Some(_), .. } = &select.body.head else { return false; };
    projection.iter().any(|column| matches!(column,
        ResultColumn::Expr { expr: Expr::FunctionCall { name, .. }, .. }
            if is_text_register_observer(name.as_str())))
}

/// A scalar program that can retain the bytes of SQLite text registers.
#[allow(non_upper_case_globals)]
pub(crate) fn text_register_read(program: &sqliters_vdbe::vdbeaux::Program) -> bool {
    use sqliters_codegen::consts::SQLITE_FUNC_BUILTIN;
    use sqliters_vdbe::{opcodes::*, vdbeaux::P4};

    if !matches!(program.btree_mask, 0 | 1) || program.explain != 0 || !program.read_only
        || !program.p_program.is_empty()
    {
        return false;
    }
    let table_read = program.btree_mask == 1;
    let mut table_cursor = None;
    let mut has_text_producer = false;
    let mut has_text_observer = false;
    let mut has_bound_byte_observer = false;
    for op in &program.a_op {
        match op.opcode {
            OP_Function | OP_PureFunc => {
                let P4::FuncCtx(ctx) = &op.p4 else { return false; };
                let func = &ctx.p_func;
                if func.func_flags & SQLITE_FUNC_BUILTIN == 0 {
                    return false;
                }
                if is_text_register_observer(&func.name) {
                    has_text_observer = true;
                    if !table_read && ctx.argc == 1
                        && (func.name.eq_ignore_ascii_case("hex") || func.name.eq_ignore_ascii_case("octet_length"))
                        && program.a_op.iter().any(|source| source.opcode == OP_Variable && source.p2 == op.p2)
                    {
                        has_bound_byte_observer = true;
                    }
                } else if func.name.eq_ignore_ascii_case("unistr") || func.name.eq_ignore_ascii_case("char") {
                    has_text_producer = true;
                } else if !["substr", "substring", "replace", "concat", "concat_ws", "trim", "ltrim", "rtrim", "lower", "upper"].iter()
                    .any(|name| func.name.eq_ignore_ascii_case(name))
                {
                    return false;
                }
            }
            OP_Init | OP_Goto | OP_Halt | OP_Once | OP_ResultRow | OP_String8 | OP_String
            | OP_Blob | OP_Integer | OP_Int64 | OP_Real | OP_Null | OP_Variable | OP_Copy
            | OP_SCopy | OP_Move | OP_Concat => {}
            OP_OpenRead if table_read && op.p2 > 1 && op.p3 == 0
                && matches!(&op.p4, P4::Int32(_)) && table_cursor.is_none() => {
                table_cursor = Some(op.p1);
            }
            OP_Transaction if table_read && op.p1 == 0 && op.p2 == 0 => {}
            OP_Column | OP_Rowid | OP_SeekRowid | OP_NotExists | OP_Rewind | OP_Last | OP_Next | OP_Prev
                if table_cursor == Some(op.p1) => {}
            OP_Close | OP_RealAffinity | OP_Noop if table_read => {}
            _ => return false,
        }
    }
    if table_read {
        table_cursor.is_some() && has_text_observer
    } else {
        has_text_producer || has_bound_byte_observer
    }
}

pub(crate) fn select_schema_use(inner: &ConnectionInner, sql: &str) -> Option<SelectSchemaUse> {
    let (result, reads_schema) = select_schema_probe(inner, sql);
    match result {
        PrepareResult::Program(p) => Some(SelectSchemaUse {
            reads_schema,
            btree_mask: Some(p.btree_mask),
            is_reader: Some(p.b_is_reader),
            has_like: program_has_like(&p),
            has_text_register_read: text_register_read(&p),
            smimask: p.smimask,
            sorter_owns_rows: p.group_sorter_owns_rows && p.explain == 0
                && !inner.authorizer.is_some()
                && inner.collations.get_custom("BINARY").is_none()
                && !inner.functions.has_aggregate_name("count")
                && !inner.functions.has_scalar_name("count"),
        }),
        PrepareResult::Error { .. } => Some(SelectSchemaUse {
            reads_schema,
            btree_mask: None,
            is_reader: None,
            has_like: false,
            has_text_register_read: false,
            sorter_owns_rows: false,
            smimask: 0,
        }),
        PrepareResult::Unsupported(_) => None,
    }
}

pub(crate) fn select_schema_probe(inner: &ConnectionInner, sql: &str) -> (PrepareResult, bool) {
    select_schema_probe_with_functions(inner, sql, &inner.functions)
}

pub(crate) fn select_schema_probe_with_functions(
    inner: &ConnectionInner, sql: &str, functions: &FunctionRegistry,
) -> (PrepareResult, bool) {
    c_prepare_probe(inner, sql, true, None, functions)
}

/// Resolve the parser's interrupt check. A true result defers to one real xConnect.
pub(crate) fn c_prepare_while_interrupted(inner: &ConnectionInner, sql: &str) -> sqliters_types::Result<bool> {
    let deferred_vtab_connect = std::cell::Cell::new(false);
    let result = c_prepare_probe(inner, sql, false, Some(&deferred_vtab_connect), &inner.functions).0;
    if deferred_vtab_connect.get() {
        return Ok(true);
    }
    match result {
        PrepareResult::Program(_) => Ok(false),
        PrepareResult::Error { code, message, offset } => Err(
            SqliteError::with_extended(code, message)
                .with_offset(usize::try_from(offset).unwrap_or(SqliteError::NO_OFFSET)),
        ),
        PrepareResult::Unsupported(_) => Err(
            SqliteError::new(ErrorCode::Interrupt, "interrupted")
                .with_offset(usize::try_from(inner.c_error_byte_offset).unwrap_or(SqliteError::NO_OFFSET)),
        ),
    }
}

/// Probe the current schema without running optimizer callbacks or publishing prepare effects.
pub(crate) fn c_prepare_diagnostic(inner: &ConnectionInner, sql: &str) -> PrepareResult {
    c_prepare_probe(inner, sql, false, None, &inner.functions).0
}

/// Like [`c_prepare_diagnostic`], but ignores `inner.authorizer` so `Engine` fallback paths can
/// inspect C's opcode layout when an authorizer is installed.
pub(crate) fn c_prepare_no_auth_quiet(inner: &ConnectionInner, sql: &str) -> PrepareResult {
    let effects = take_c_pragma_effects();
    let temp = take_c_temp_opened();
    let rowest = take_c_rowest_clamped();
    let quiet = C_QUIET.with(|c| c.replace(true));
    let host = EngineHost {
        bindings: PrepareBindings::Unbound,
        function_list_authorization: None,
        authorizer: None,
        auth_seq: std::cell::Cell::new(0),
        functions: &inner.functions,
        collations: &inner.collations,
        db_set: &inner.db_set,
        busy_timeout: match inner.busy_policy {
            crate::engine::BusyPolicy::TimeoutMs(ms, _) => i32::try_from(ms).ok().map(i64::from),
            _ => Some(0),
        },
        wal_autocheckpoint: inner.wal_autocheckpoint_threshold,
        default_locking_mode: i64::from(
            inner.default_locking_mode == sqliters_pager::LockingMode::Exclusive,
        ),
        explain_file_control: false,
        schema_loaded: std::cell::Cell::new(false),
        suppress_vtab_callbacks: true,
        deferred_vtab_connect: None,
        vtab_misses: None,
        vtabs: std::cell::RefCell::new(Vec::new()),
        vtab_index_capture: None,
        imposters: std::cell::OnceCell::new(),
    };
    let mut db = make_db(inner, &host);
    db.x_auth = false;
    db.schema_not_loaded = false;
    let (result, _) = sqliters_codegen::prepare_tail(db, sql);
    C_QUIET.with(|c| c.set(quiet));
    C_PRAGMA_EFFECTS.with(|c| *c.borrow_mut() = effects);
    C_TEMP_OPENED.with(|c| c.set(temp));
    C_ROWEST.with(|c| *c.borrow_mut() = rowest);
    result
}

/// `sqlite3_prepare()` of a statement that a running statement runs on the same connection
/// (`OP_SqlExec` -> `sqlite3_exec()`): the statement at the start of `sql`, and the offset of
/// the rest. `no_auth`: P1 & 0x0001 (no authorizer); `analysis_limit`: P1 & 0x0002.
/// The connection state C's generator reads when [`prepare_nested`] codes a module statement,
/// as one number: a program kept for the same SQL text (C: a statement the module prepared
/// once and keeps) is the one the generator would code again while the number is unchanged.
/// C prepares such a statement again when it expires (sqlite3ExpirePreparedStatements: flag
/// pragmas, function and collation changes) or the schema changes (SQLITE_SCHEMA).
pub(crate) fn nested_prepare_key(
    st: &DbState<'_>,
    functions: &FunctionRegistry,
    collations: &CollationRegistry,
    schema_generation: u64,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let host = EngineHost {
        bindings: PrepareBindings::Unbound,
        function_list_authorization: None,
        authorizer: None,
        auth_seq: std::cell::Cell::new(0),
        functions,
        collations,
        db_set: st.db_set,
        busy_timeout: None,
        wal_autocheckpoint: 0,
        default_locking_mode: 0,
        explain_file_control: false,
        schema_loaded: std::cell::Cell::new(false),
        suppress_vtab_callbacks: false,
        deferred_vtab_connect: None,
        vtab_misses: None,
        vtabs: std::cell::RefCell::new(Vec::new()),
        vtab_index_capture: None,
        imposters: std::cell::OnceCell::new(),
    };
    let db = make_db_from(st, &host);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    schema_generation.hash(&mut h);
    st.db_set.c_expire_seq().hash(&mut h);
    functions.function_generation().hash(&mut h);
    (db.flags, db.m_db_flags, db.db_opt_flags, db.enc, db.a_limit, db.auto_commit, db.n_sql_exec).hash(&mut h);
    for d in &db.a_db {
        (&d.z_db_s_name, d.has_bt, d.read_only, d.schema_cookie, d.i_generation).hash(&mut h);
    }
    h.finish()
}

pub(crate) fn prepare_nested(
    st: &DbState<'_>,
    functions: &FunctionRegistry,
    collations: &CollationRegistry,
    sql: &str,
    no_auth: bool,
    analysis_limit: Option<i32>,
) -> (PrepareResult, usize) {
    let effects = take_c_pragma_effects();
    let temp = take_c_temp_opened();
    let rowest = take_c_rowest_clamped();
    let quiet = C_QUIET.with(|c| c.replace(true));
    let host = EngineHost {
        bindings: PrepareBindings::Unbound,
        function_list_authorization: None,
        authorizer: st.authorizer.map(|a| (a, None)),
        auth_seq: std::cell::Cell::new(0),
        functions,
        collations,
        db_set: st.db_set,
        busy_timeout: None,
        wal_autocheckpoint: 0,
        default_locking_mode: 0,
        explain_file_control: false,
        schema_loaded: std::cell::Cell::new(false),
        suppress_vtab_callbacks: false,
        deferred_vtab_connect: None,
        vtab_misses: None,
        vtabs: std::cell::RefCell::new(Vec::new()),
        vtab_index_capture: None,
        imposters: std::cell::OnceCell::new(),
    };
    let mut db = make_db_from(st, &host);
    // (a statement prepared while the calling statement is inside sqlite3_step())
    db.n_vdbe_exec = 1;
    if no_auth {
        db.x_auth = false;
    }
    if let Some(n) = analysis_limit {
        db.n_analysis_limit = n;
    }
    db.schema_not_loaded = false;
    let r = sqliters_codegen::prepare_tail(db, sql);
    C_QUIET.with(|c| c.set(quiet));
    C_PRAGMA_EFFECTS.with(|c| *c.borrow_mut() = effects);
    C_TEMP_OPENED.with(|c| c.set(temp));
    C_ROWEST.with(|c| *c.borrow_mut() = rowest);
    r
}

/// Run one of alter.c's SQL functions ([`sqliters_vdbe::alter_c`]) on the connection state `st`:
/// the code generator's port (`sqliters_codegen::rename`) parses the schema SQL against the
/// current schema (C: `sqlite3_context_db_handle(context)`).
pub(crate) fn run_alter_function(
    st: &DbState<'_>,
    functions: &FunctionRegistry,
    collations: &CollationRegistry,
    deferred_fk_pending: bool,
    name: &str,
    args: &[sqliters_vdbe::vdbemem::Mem],
    vtab_misses: &std::cell::RefCell<Vec<(usize, String)>>,
) -> (sqliters_types::Result<sqliters_vdbe::vdbemem::Mem>, Vec<(usize, String)>) {
    use sqliters_codegen::rename::{FuncArg, FuncOutcome};
    use sqliters_vdbe::vdbemem::Mem;
    let host = EngineHost {
        bindings: PrepareBindings::Unbound,
        function_list_authorization: None,
        authorizer: st.authorizer.map(|a| (a, None)),
        auth_seq: std::cell::Cell::new(0),
        functions,
        collations,
        db_set: st.db_set,
        busy_timeout: None,
        wal_autocheckpoint: 0,
        default_locking_mode: 0,
        explain_file_control: false,
        schema_loaded: std::cell::Cell::new(false),
        suppress_vtab_callbacks: false,
        deferred_vtab_connect: None,
        vtab_misses: Some(vtab_misses),
        vtabs: std::cell::RefCell::new(Vec::new()),
        vtab_index_capture: None,
        imposters: std::cell::OnceCell::new(),
    };
    let mut db = make_db_from(st, &host);
    // (the function runs inside the statement's sqlite3_step())
    db.n_vdbe_exec = 1;
    // (the rename parses of CREATE INDEX change C's live tables: sqlite3DefaultRowEst() in
    // sqlite3CreateIndex(); the caller records them)
    let saved_rowest = take_c_rowest_clamped();
    // sqlite3_value_text(argv[i]) and sqlite3_value_int(argv[i])
    let argv: Vec<FuncArg> = args
        .iter()
        .map(|m| FuncArg {
            text: sqliters_vdbe::attach_c::value_text(m),
            int: i64::from(m.int_value() as i32),
            value_type: match m.to_value() {
                Value::Null => 5,
                Value::Integer(_) => 1,
                Value::Real(_) => 2,
                Value::Text(_) => 3,
                Value::Blob(_) => 4,
            },
        })
        .collect();
    let outcome = run_alter_function_on(db, deferred_fk_pending, name, &argv);
    let rowest = take_c_rowest_clamped();
    C_ROWEST.with(|c| *c.borrow_mut() = saved_rowest);
    let mem = match outcome {
        FuncOutcome::Null => Ok(Mem::null()),
        FuncOutcome::Text(t) => Ok(Mem::from_value(&Value::Text(t))),
        FuncOutcome::Int(i) => Ok(Mem::from_value(&Value::Integer(i))),
        FuncOutcome::Arg(i) => Ok(args[i].clone()),
        // sqlite3_result_error(context, zErr, -1)
        FuncOutcome::Error(message) => Err(SqliteError::new(ErrorCode::Error, message)),
        // sqlite3_result_error_code(context, rc): the message is sqlite3ErrStr(rc)
        FuncOutcome::ErrorCode(rc) => {
            Err(SqliteError::with_extended(rc, ErrorCode::from_raw_primary(rc).as_str()))
        }
        FuncOutcome::ErrorWith(rc, message) => Err(SqliteError::with_extended(rc, message)),
        FuncOutcome::Unsupported(why) => Err(SqliteError::new(
            ErrorCode::Internal,
            format!("{name}(): the port does not do this yet ({why})"),
        )),
    };
    (mem, rowest)
}

/// The dispatch of [`run_alter_function`]: alter.c's function `name` on `argv`.
fn run_alter_function_on(
    db: Db<'_>,
    deferred_fk_pending: bool,
    name: &str,
    argv: &[sqliters_codegen::rename::FuncArg],
) -> sqliters_codegen::rename::FuncOutcome {
    use sqliters_codegen::alter_cons;
    use sqliters_codegen::rename::FuncOutcome;
    if name.eq_ignore_ascii_case("sqlite_fail") {
        alter_cons::sqlite_fail(argv)
    } else if name.eq_ignore_ascii_case("sqlite_drop_constraint") {
        alter_cons::sqlite_drop_constraint(argv, deferred_fk_pending)
    } else if name.eq_ignore_ascii_case("sqlite_add_constraint") {
        alter_cons::sqlite_add_constraint(argv)
    } else if name.eq_ignore_ascii_case("sqlite_find_constraint") {
        alter_cons::sqlite_find_constraint(argv)
    } else if name.eq_ignore_ascii_case("sqlite_check_type") {
        // checkTypeFunc prepares and steps "SELECT typeof(..) FROM .. LIMIT 1" on the same
        // connection (C-01)
        FuncOutcome::Unsupported("sqlite_check_type() runs a statement of its own (C-01)")
    } else if name.eq_ignore_ascii_case("sqlite_rename_column") {
        sqliters_codegen::rename::sqlite_rename_column(db, argv)
    } else if name.eq_ignore_ascii_case("sqlite_rename_table") {
        sqliters_codegen::rename::sqlite_rename_table(db, argv)
    } else if name.eq_ignore_ascii_case("sqlite_rename_test") {
        sqliters_codegen::rename::sqlite_rename_test(db, argv)
    } else if name.eq_ignore_ascii_case("sqlite_drop_column") {
        sqliters_codegen::rename::sqlite_drop_column(db, argv)
    } else {
        sqliters_codegen::rename::sqlite_rename_quotefix(db, argv)
    }
}

/// `sqlite3InitOne(db, iDb, &zErrMsg, mInitFlags)` of an `OP_ParseSchema` full reload: check
/// `rows`, the new rows of the schema table of database `i_db`, as C's load parses them
/// (`sqliters_codegen::build_tab::sqlite3_init_check`). Returns C's (rc, message) of a failed
/// load.
pub(crate) fn run_init_check(
    st: &DbState<'_>,
    functions: &FunctionRegistry,
    collations: &CollationRegistry,
    i_db: usize,
    rows: Vec<SchemaRow>,
    m_init_flags: u16,
    mx_page: u32,
) -> Option<(i32, Option<String>)> {
    let host = EngineHost {
        bindings: PrepareBindings::Unbound,
        function_list_authorization: None,
        authorizer: st.authorizer.map(|a| (a, None)),
        auth_seq: std::cell::Cell::new(0),
        functions,
        collations,
        db_set: st.db_set,
        busy_timeout: None,
        wal_autocheckpoint: 0,
        default_locking_mode: 0,
        explain_file_control: false,
        schema_loaded: std::cell::Cell::new(false),
        suppress_vtab_callbacks: true,
        deferred_vtab_connect: None,
        vtab_misses: None,
        vtabs: std::cell::RefCell::new(Vec::new()),
        vtab_index_capture: None,
        imposters: std::cell::OnceCell::new(),
    };
    let mut db = make_db_from(st, &host);
    db.x_auth = false;
    let saved_rowest = take_c_rowest_clamped();
    let r = sqliters_codegen::build_tab::sqlite3_init_check(db, i_db, rows, m_init_flags, mx_page);
    C_ROWEST.with(|c| *c.borrow_mut() = saved_rowest);
    r
}

/// Resolve the stored CREATE INDEX in C's rename parse mode using the current schema.
pub(crate) fn reparse_rename_index(
    ctx: &crate::engine::ExecContext<'_>,
    owner: sqliters_types::DatabaseId,
    sql: &str,
) -> Option<sqliters_types::Result<()>> {
    let host = EngineHost {
        bindings: PrepareBindings::Unbound,
        function_list_authorization: None,
        authorizer: None,
        auth_seq: std::cell::Cell::new(0),
        functions: ctx.functions,
        collations: ctx.collations,
        db_set: ctx.db_set,
        busy_timeout: None,
        wal_autocheckpoint: *ctx.wal_autocheckpoint_threshold,
        default_locking_mode: i64::from(*ctx.default_locking_mode == sqliters_pager::LockingMode::Exclusive),
        explain_file_control: false,
        schema_loaded: std::cell::Cell::new(false),
        suppress_vtab_callbacks: true,
        deferred_vtab_connect: None,
        vtab_misses: None,
        vtabs: std::cell::RefCell::new(Vec::new()),
        vtab_index_capture: None,
        imposters: std::cell::OnceCell::new(),
    };
    let mut db = Db::new(&host);
    db.a_db = database_infos(ctx.db_set);
    db.flags ^= ctx.db_set.c_flags_toggled();
    db.flags |= sqliters_codegen::consts::SQLITE_Comments;
    if ctx.db_set.trusted_schema() {
        db.flags |= SQLITE_TrustedSchema;
    } else {
        db.flags &= !SQLITE_TrustedSchema;
    }
    db.enc = match ctx.encoding() {
        TextEncoding::Utf8 => 1,
        TextEncoding::Utf16Le => 2,
        TextEncoding::Utf16Be => 3,
    };
    let mut parse = sqliters_codegen::Parse::new(db, sql);
    sqliters_codegen::schema::sqlite3_read_schema(&mut parse);
    parse.init_i_db = owner.index();
    parse.e_parse_mode = sqliters_codegen::consts::PARSE_MODE_RENAME as u8;
    sqliters_codegen::tokenize::sqlite3_run_parser(&mut parse);
    if parse.unsupported.is_some() {
        return None;
    }
    Some(match parse.z_err_msg {
        Some(message) => Err(SqliteError::with_extended(parse.rc, message)
            .with_offset(usize::try_from(parse.err_byte_offset).unwrap_or(SqliteError::NO_OFFSET))),
        None => Ok(()),
    })
}

fn c_prepare_probe(
    inner: &ConnectionInner,
    sql: &str,
    schema_probe: bool,
    deferred_vtab_connect: Option<&std::cell::Cell<bool>>,
    functions: &FunctionRegistry,
) -> (PrepareResult, bool) {
    let effects = take_c_pragma_effects();
    let temp = take_c_temp_opened();
    let rowest = take_c_rowest_clamped();
    let quiet = C_QUIET.with(|c| c.replace(true));
    let (result, _, reads_schema) = c_prepare_impl(
        inner, sql, schema_probe, PrepareBindings::Unbound, deferred_vtab_connect, true, None, functions, None, None,
    );
    C_QUIET.with(|c| c.set(quiet));
    C_PRAGMA_EFFECTS.with(|c| *c.borrow_mut() = effects);
    C_TEMP_OPENED.with(|c| c.set(temp));
    C_ROWEST.with(|c| *c.borrow_mut() = rowest);
    (result, reads_schema)
}

fn c_prepare_impl(
    inner: &ConnectionInner,
    sql: &str,
    schema_probe: bool,
    bindings: PrepareBindings<'_>,
    deferred_vtab_connect: Option<&std::cell::Cell<bool>>,
    suppress_vtab_callbacks: bool,
    table_scan_root: Option<u32>,
    functions: &FunctionRegistry,
    function_list_authorization: Option<FunctionListAuthorization>,
    vtab_index_capture: Option<&std::cell::RefCell<Vec<CapturedVtabIndex>>>,
) -> (PrepareResult, usize, bool) {
    #[cfg(feature = "test-diagnostics")]
    sqliters_types::test_diagnostics::new_codegen_log_pass();
    best_index_memo_new_pass();
    let interrupted = deferred_vtab_connect.is_some();
    let host = EngineHost {
        bindings,
        function_list_authorization,
        authorizer: (!C_NO_AUTHORIZER.with(std::cell::Cell::get))
            .then(|| (&inner.authorizer, Some(Arc::clone(&inner.c_auth_memo)))),
        auth_seq: std::cell::Cell::new(0),
        functions,
        collations: &inner.collations,
        db_set: &inner.db_set,
        busy_timeout: match inner.busy_policy { crate::engine::BusyPolicy::TimeoutMs(ms, _) => i32::try_from(ms).ok().map(i64::from), _ => Some(0) },
        wal_autocheckpoint: inner.wal_autocheckpoint_threshold,
        default_locking_mode: i64::from(inner.default_locking_mode == sqliters_pager::LockingMode::Exclusive),
        explain_file_control: (is_explain(sql) && !C_QUIET.with(std::cell::Cell::get))
            || C_FILE_CONTROL.with(std::cell::Cell::get),
        schema_loaded: std::cell::Cell::new(false),
        suppress_vtab_callbacks,
        deferred_vtab_connect,
        vtab_misses: None,
        vtabs: std::cell::RefCell::new(Vec::new()),
        vtab_index_capture,
        imposters: std::cell::OnceCell::new(),
    };
    if schema_dump_on() && !C_QUIET.with(std::cell::Cell::get) && sql.contains("/*#schemadump*/") {
        // Verification aid: the schema objects as the generator loads them, on stderr.
        for l in sqliters_codegen::schema_dump(make_db(inner, &host)) {
            eprintln!("sd: {l}");
        }
    }
    let mut db = make_db(inner, &host);
    db.table_scan_root = table_scan_root;
    if interrupted {
        db.schema_not_loaded = inner.db_set.c_any_schema_unloaded();
    }
    if schema_probe {
        // Counterfactual cache state only; EncodingFixed remains the real
        // connection's bit (parse.y:523). No connection metadata is changed.
        db.schema_not_loaded = true;
        for d in &mut db.a_db {
            d.schema_loaded = false;
        }
        db.m_db_flags &= !(sqliters_codegen::consts::DBFLAG_SchemaKnownOk as u32);
    }
    if where_dump_on() && !C_QUIET.with(std::cell::Cell::get) {
        // Verification aid: the planner's term / loop / path dump on stderr, before the
        // `cg:` trace line of the statement.
        let (r, tail, dump) = sqliters_codegen::prepare_with_where_dump(db, sql);
        for l in dump {
            eprintln!("wd: {l}");
        }
        return (r, tail, host.schema_loaded.get());
    }
    let (mut r, tail) = sqliters_codegen::prepare_tail(db, sql);
    // (a panicking authorizer: the prepare fails with the panic, not "authorizer malfunction")
    if let Some((slot, _)) = &host.authorizer
        && let Some(e) = slot.panic_error()
    {
        r = PrepareResult::Error { code: e.extended_code, message: e.message, offset: -1 };
    }
    // (the generator decided the statement with the authorizer's answers: the engine does not
    // ask the authorizer again)
    if let Some((_, Some(memo))) = &host.authorizer
        && matches!(r, PrepareResult::Program(_) | PrepareResult::Error { .. })
    {
        memo.decided.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    (r, tail, host.schema_loaded.get())
}

/// Compile a nested statement over an ordinary shadow table. For writes the
/// caller has also verified the storage shape, triggers, and foreign keys.
pub(crate) fn prepare_shadow_program(ctx: &crate::engine::ExecContext<'_>, sql: &str) -> Option<Arc<Program>> {
    let host = EngineHost {
        bindings: PrepareBindings::Unbound,
        function_list_authorization: None,
        authorizer: None,
        auth_seq: std::cell::Cell::new(0),
        functions: ctx.current_functions,
        collations: ctx.collations,
        db_set: ctx.db_set,
        busy_timeout: None,
        wal_autocheckpoint: *ctx.wal_autocheckpoint_threshold,
        default_locking_mode: i64::from(*ctx.default_locking_mode == sqliters_pager::LockingMode::Exclusive),
        explain_file_control: false,
        schema_loaded: std::cell::Cell::new(false),
        suppress_vtab_callbacks: true,
        deferred_vtab_connect: None,
        vtab_misses: None,
        vtabs: std::cell::RefCell::new(Vec::new()),
        vtab_index_capture: None,
        imposters: std::cell::OnceCell::new(),
    };
    let mut db = Db::new(&host);
    db.enc = ctx.encoding() as u8;
    db.flags ^= ctx.db_set.c_flags_toggled();
    db.a_db = database_infos(ctx.db_set);
    let PrepareResult::Program(program) = sqliters_codegen::prepare(db, sql) else { return None; };
    let unsupported = if program.read_only {
        sqliters_vdbe::vdbe::unsupported_reason(&program)
    } else {
        sqliters_vdbe::vdbe::unsupported_reason_write(&program)
    };
    (!program.uses_stmt_journal && unsupported.is_none()).then(|| Arc::new(*program))
}

/// The program C builds for the PRAGMA `sql` of a nested statement (pragmaVtabFilter prepares
/// "PRAGMA ..." against the connection).
pub(crate) fn prepare_nested_pragma_program(ctx: &crate::engine::ExecContext<'_>, sql: &str) -> Option<Box<Program>> {
    prepare_nested_pragma_program_with(ctx, sql, false)
}

/// [`prepare_nested_pragma_program`]; `connect_vtabs`: the generator may connect the virtual
/// tables it names (sqlite3ViewGetColumnNames), as the caller has already.
pub(crate) fn prepare_nested_pragma_program_with(
    ctx: &crate::engine::ExecContext<'_>, sql: &str, connect_vtabs: bool,
) -> Option<Box<Program>> {
    let host = EngineHost {
        bindings: PrepareBindings::Unbound,
        function_list_authorization: None,
        authorizer: None,
        auth_seq: std::cell::Cell::new(0),
        functions: ctx.current_functions,
        collations: ctx.collations,
        db_set: ctx.db_set,
        busy_timeout: match *ctx.busy_policy {
            crate::engine::BusyPolicy::TimeoutMs(ms, _) => i32::try_from(ms).ok().map(i64::from),
            _ => Some(0),
        },
        wal_autocheckpoint: *ctx.wal_autocheckpoint_threshold,
        default_locking_mode: i64::from(*ctx.default_locking_mode == sqliters_pager::LockingMode::Exclusive),
        explain_file_control: false,
        schema_loaded: std::cell::Cell::new(false),
        suppress_vtab_callbacks: !connect_vtabs,
        deferred_vtab_connect: None,
        vtab_misses: None,
        vtabs: std::cell::RefCell::new(Vec::new()),
        vtab_index_capture: None,
        imposters: std::cell::OnceCell::new(),
    };
    let mut db = Db::new(&host);
    db.enc = ctx.encoding() as u8;
    db.flags ^= ctx.db_set.c_flags_toggled();
    // (the connection state `make_db` gives the generator, from the execution context)
    {
        use sqliters_codegen::consts::{
            SQLITE_CacheSpill, SQLITE_CellSizeCk, SQLITE_CountRows, SQLITE_Defensive,
            SQLITE_ForeignKeys, SQLITE_LegacyAlter, SQLITE_NoSchemaError, SQLITE_RecTriggers,
            SQLITE_TrustedSchema, SQLITE_WriteSchema,
        };
        let set = |flags: &mut u64, bit: u64, on: bool| {
            if on { *flags |= bit } else { *flags &= !bit }
        };
        set(&mut db.flags, SQLITE_ForeignKeys, *ctx.foreign_keys);
        set(&mut db.flags, SQLITE_RecTriggers, *ctx.recursive_triggers);
        set(&mut db.flags, SQLITE_CountRows, *ctx.count_changes);
        set(&mut db.flags, SQLITE_LegacyAlter, *ctx.legacy_alter_table);
        set(&mut db.flags, SQLITE_TrustedSchema, ctx.db_set.trusted_schema());
        set(&mut db.flags, SQLITE_Defensive, ctx.db_set.defensive());
        set(&mut db.flags, SQLITE_CellSizeCk, ctx.db_set.cell_size_check());
        set(&mut db.flags, SQLITE_CacheSpill, ctx.db_set.cache_spill);
        let ws = ctx.db_set.writable_schema_flag();
        set(&mut db.flags, SQLITE_WriteSchema | SQLITE_NoSchemaError, ws);
    }
    db.auto_commit = !(*ctx.explicit_tx || *ctx.implicit_savepoint_tx);
    db.n_analysis_limit = ctx.db_set.analysis_limit();
    {
        use sqliters_codegen::consts::{
            SQLITE_EnableTrigger, SQLITE_EnableView, SQLITE_LIMIT_COLUMN,
            SQLITE_LIMIT_EXPR_DEPTH, SQLITE_LIMIT_FUNCTION_ARG, SQLITE_LIMIT_TRIGGER_DEPTH,
            SQLITE_LIMIT_TRIGGER_STEPS, SQLITE_LIMIT_WORKER_THREADS,
        };
        if ctx.db_set.enable_view() { db.flags |= SQLITE_EnableView } else { db.flags &= !SQLITE_EnableView }
        if ctx.db_set.enable_trigger() { db.flags |= SQLITE_EnableTrigger } else { db.flags &= !SQLITE_EnableTrigger }
        let clamp = |n: usize| i32::try_from(n).unwrap_or(i32::MAX);
        db.a_limit[SQLITE_LIMIT_COLUMN as usize] = clamp(ctx.db_set.column_limit());
        db.a_limit[SQLITE_LIMIT_EXPR_DEPTH as usize] = clamp(ctx.db_set.expr_depth_limit());
        db.a_limit[SQLITE_LIMIT_FUNCTION_ARG as usize] = clamp(ctx.db_set.function_arg_limit());
        db.a_limit[SQLITE_LIMIT_TRIGGER_DEPTH as usize] = clamp(ctx.db_set.trigger_depth_limit());
        db.a_limit[SQLITE_LIMIT_TRIGGER_STEPS as usize] = clamp(ctx.db_set.trigger_steps_limit());
        db.a_limit[SQLITE_LIMIT_WORKER_THREADS as usize] = ctx.db_set.worker_threads_limit;
        fill_c_limits(&mut db, &ctx.db_set, ctx.runtime.effective_length_limit());
    }
    db.x_auth = ctx.authorizer.is_some();
    db.case_sensitive_like = ctx.db_set.c_case_sensitive_like();
    db.encoding_fixed = ctx.db_set.c_encoding_fixed();
    db.a_db = database_infos(ctx.db_set);
    let result = sqliters_codegen::prepare(db, sql);
    // (a nested prepare leaves no PRAGMA effect behind)
    let _ = take_c_pragma_effects();
    match result {
        PrepareResult::Program(program) => Some(program),
        _ => None,
    }
}

/// The authorizer calls (`db->xAuth`) the generator made while one statement was prepared.
/// C prepares a statement once; the port runs the generator for it more than once (error
/// probes, pragma helpers, the program the machine runs - also at the first step). Each run
/// counts its calls; a call that repeats the call made at the same position before gets the
/// recorded answer, so the application sees each of C's calls once.
#[derive(Default)]
pub(crate) struct AuthMemo {
    #[allow(clippy::type_complexity)]
    calls: std::sync::Mutex<Vec<(i32, [Option<String>; 4], i32)>>,
    /// A run of the generator for this statement ended with a program or a C error: the
    /// engine's own authorizer walk does not run.
    pub(crate) decided: std::sync::atomic::AtomicBool,
}

impl AuthMemo {
    /// `db->xAuth(...)` through the memo: call number `k` of the current generator run.
    fn call(
        &self,
        slot: &crate::driver::AuthorizerSlot,
        k: usize,
        code: i32,
        args: [Option<&str>; 4],
    ) -> i32 {
        let key: [Option<String>; 4] = args.map(|a| a.map(str::to_owned));
        let mut calls = self.calls.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((c, a, rc)) = calls.get(k)
            && *c == code
            && *a == key
        {
            return *rc;
        }

        let rc = slot.call(code, args[0], args[1], args[2], args[3]);
        calls.truncate(k);
        calls.push((code, key, rc));
        rc
    }
}

/// The connection state the generator reads (`sqlite3 *db`).
/// The connection state a code generator `Db` is built from (`make_db`): read from the
/// connection, or from the execution context of a running statement.
pub(crate) struct DbState<'s> {
    pub db_set: &'s crate::db_set::DatabaseSet,
    pub opt_mask: u64,
    pub err_byte_offset: i32,
    pub auto_commit: bool,
    pub encoding: TextEncoding,
    pub foreign_keys: bool,
    pub recursive_triggers: bool,
    pub count_changes: bool,
    pub legacy_alter_table: bool,
    pub has_authorizer: bool,
    /// `db->xAuth` itself
    pub authorizer: Option<&'s crate::driver::AuthorizerSlot>,
    pub length_limit: i32,
    /// `db->nSqlExec`
    pub n_sql_exec: u8,
}

impl<'s> DbState<'s> {
    pub(crate) fn of_inner(inner: &'s ConnectionInner) -> Self {
        DbState {
            db_set: &inner.db_set,
            opt_mask: inner.c_test_optimization_disable_mask,
            err_byte_offset: inner.c_error_byte_offset,
            auto_commit: !(inner.explicit_tx || inner.implicit_savepoint_tx),
            encoding: inner.effective_encoding(),
            foreign_keys: inner.foreign_keys,
            recursive_triggers: inner.recursive_triggers,
            count_changes: inner.count_changes,
            legacy_alter_table: inner.legacy_alter_table,
            has_authorizer: inner.authorizer.is_some(),
            authorizer: Some(&inner.authorizer),
            length_limit: inner.runtime.effective_length_limit(),
            n_sql_exec: 0,
        }
    }

    pub(crate) fn of_ctx(ctx: &'s crate::engine::ExecContext<'_>) -> Self {
        DbState {
            db_set: ctx.db_set,
            opt_mask: 0,
            err_byte_offset: -1,
            auto_commit: !(*ctx.explicit_tx || *ctx.implicit_savepoint_tx),
            encoding: ctx.encoding(),
            foreign_keys: *ctx.foreign_keys,
            recursive_triggers: *ctx.recursive_triggers,
            count_changes: *ctx.count_changes,
            legacy_alter_table: *ctx.legacy_alter_table,
            has_authorizer: ctx.authorizer.is_some(),
            authorizer: Some(&*ctx.authorizer),
            length_limit: ctx.runtime.effective_length_limit(),
            n_sql_exec: ctx.stmt_tx.n_sql_exec,
        }
    }
}

fn make_db<'a>(inner: &ConnectionInner, host: &'a EngineHost<'a>) -> Db<'a> {
    make_db_from(&DbState::of_inner(inner), host)
}

fn make_db_from<'a>(st: &DbState<'_>, host: &'a EngineHost<'a>) -> Db<'a> {
    let mut db = Db::new(host);
    if host.functions.test_internal_functions {
        db.m_db_flags |= sqliters_codegen::consts::DBFLAG_InternalFunc as u32;
    }
    db.db_opt_flags = st.opt_mask;
    db.err_byte_offset = st.err_byte_offset;
    db.auto_commit = st.auto_commit;
    db.n_sql_exec = st.n_sql_exec;
    // SQLITE_TESTCTRL_IMPOSTER: "db->init.busy = db->init.imposterTable = onOff" (u8)
    db.imposter = st.db_set.imposter.map(|(db_id, on, tnum)| (db_id.index(), tnum, on as u8));
    db.enc = match st.encoding {
        TextEncoding::Utf8 => 1,
        TextEncoding::Utf16Le => 2,
        TextEncoding::Utf16Be => 3,
    };
    if !st.db_set.dqs_dml() {
        db.flags &= !SQLITE_DqsDML;
    }
    if !st.db_set.dqs_ddl() {
        db.flags &= !sqliters_codegen::consts::SQLITE_DqsDDL;
    }
    // The flag pragmas (automatic_index, reverse_unordered_selects, short_column_names,
    // full_column_names): the bits that differ from C's default.
    db.flags ^= st.db_set.c_flags_toggled();
    // This flag also has a db_config API: the engine holds its absolute value.
    if st.db_set.trusted_schema() {
        db.flags |= SQLITE_TrustedSchema;
    } else {
        db.flags &= !SQLITE_TrustedSchema;
    }
    // The connection flags of DML code generation (PRAGMA foreign_keys, recursive_triggers,
    // count_changes, writable_schema) and the authorizer (`db->xAuth`).
    {
        use sqliters_codegen::consts::{SQLITE_CountRows, SQLITE_ForeignKeys, SQLITE_RecTriggers, SQLITE_WriteSchema, SQLITE_NoSchemaError};
        // These bits also have connection APIs. Their absolute values override the
        // pragma mirror, including when db_config clears a previously enabled flag.
        db.flags &= !(SQLITE_CountRows | SQLITE_ForeignKeys | SQLITE_RecTriggers | SQLITE_WriteSchema | SQLITE_NoSchemaError | SQLITE_LegacyFileFmt);
        if st.foreign_keys {
            db.flags |= SQLITE_ForeignKeys;
        }
        if st.db_set.legacy_file_format() {
            db.flags |= SQLITE_LegacyFileFmt;
        }
        if st.recursive_triggers {
            db.flags |= SQLITE_RecTriggers;
        }
        if st.count_changes {
            db.flags |= SQLITE_CountRows;
        }
        if st.db_set.writable_schema_flag() {
            // main.c:1014: DBCONFIG_WRITABLE_SCHEMA controls the same two bits as
            // PRAGMA writable_schema. They must also be cleared together.
            db.flags |= SQLITE_WriteSchema | SQLITE_NoSchemaError;
        }
    }
    if st.legacy_alter_table { db.flags |= sqliters_codegen::consts::SQLITE_LegacyAlter; }
    if st.db_set.cell_size_check() { db.flags |= sqliters_codegen::consts::SQLITE_CellSizeCk; }
    if !st.db_set.cache_spill { db.flags &= !sqliters_codegen::consts::SQLITE_CacheSpill; }
    // sqlite3_db_config(SQLITE_DBCONFIG_ENABLE_VIEW / _ENABLE_TRIGGER / _DEFENSIVE)
    {
        use sqliters_codegen::consts::{SQLITE_Defensive, SQLITE_EnableTrigger, SQLITE_EnableView};
        if st.db_set.enable_view() {
            db.flags |= SQLITE_EnableView;
        } else {
            db.flags &= !SQLITE_EnableView;
        }
        if st.db_set.enable_trigger() {
            db.flags |= SQLITE_EnableTrigger;
        } else {
            db.flags &= !SQLITE_EnableTrigger;
        }
        if st.db_set.defensive() {
            db.flags |= SQLITE_Defensive;
        } else {
            db.flags &= !SQLITE_Defensive;
        }
    }
    // sqlite3_limit(): the limits the engine keeps per connection
    {
        use sqliters_codegen::consts::{
            SQLITE_LIMIT_COLUMN, SQLITE_LIMIT_EXPR_DEPTH, SQLITE_LIMIT_FUNCTION_ARG,
            SQLITE_LIMIT_TRIGGER_DEPTH, SQLITE_LIMIT_TRIGGER_STEPS,
        };
        let clamp = |n: usize| i32::try_from(n).unwrap_or(i32::MAX);
        db.a_limit[SQLITE_LIMIT_COLUMN as usize] = clamp(st.db_set.column_limit());
        db.a_limit[SQLITE_LIMIT_EXPR_DEPTH as usize] = clamp(st.db_set.expr_depth_limit());
        db.a_limit[SQLITE_LIMIT_FUNCTION_ARG as usize] = clamp(st.db_set.function_arg_limit());
        db.a_limit[SQLITE_LIMIT_TRIGGER_DEPTH as usize] = clamp(st.db_set.trigger_depth_limit());
        db.a_limit[SQLITE_LIMIT_TRIGGER_STEPS as usize] = clamp(st.db_set.trigger_steps_limit());
        fill_c_limits(&mut db, st.db_set, st.length_limit);
    }
    db.x_auth = st.has_authorizer;
    db.n_analysis_limit = st.db_set.analysis_limit();
    db.a_limit[sqliters_codegen::consts::SQLITE_LIMIT_WORKER_THREADS as usize] = st.db_set.worker_threads_limit;
    db.case_sensitive_like = st.db_set.c_case_sensitive_like();
    db.schema_not_loaded = st.db_set.c_prepare_unloaded();
    db.encoding_fixed = st.db_set.c_encoding_fixed();
    db.a_db = database_infos(st.db_set);
    db
}

pub(crate) fn database_infos(db_set: &crate::db_set::DatabaseSet) -> Vec<DbInfo> {
    let ahead = db_set.c_cookie_ahead();
    db_set
        .slots()
        .iter()
        .enumerate()
        .map(|(i, s)| DbInfo {
            z_db_s_name: s.name.clone(),
            has_bt: s.btree.is_some(),
            sharable: false,
            read_only: s.btree.as_ref().is_some_and(|bt| bt.pager().is_readonly()),
            schema_cookie: s.schema.schema_cookie as i32 + i32::from(ahead == Some(i)),
            i_generation: s.c_generation,
            file_format: s.btree.as_ref().map_or(4, |bt| (bt.pager().header().schema_format as u8).max(1)),
            schema_loaded: s.c_loaded,
        })
        .collect()
}

/// True if the `SQLITERS_CG_SCHEMADUMP` environment variable is set.
fn schema_dump_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SQLITERS_CG_SCHEMADUMP").is_some())
}

/// Keep the regular codegen path when a prepare diagnostic dump was requested.
pub(crate) fn prepare_dump_requested(sql: &str) -> bool {
    where_dump_on() || (schema_dump_on() && sql.contains("/*#schemadump*/"))
}

/// True if the `SQLITERS_CG_WHEREDUMP` environment variable is set.
fn where_dump_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SQLITERS_CG_WHEREDUMP").is_some())
}

/// True if the `SQLITERS_CG_TRACE` environment variable is set: `EXPLAIN` then reports on
/// stderr whether C's code generator handled the statement (used by the differential tools).
fn trace_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SQLITERS_CG_TRACE").is_some())
}

/// The outcome of [`c_explain`].
pub(crate) enum CExplain {
    /// C's program for the statement: `EXPLAIN` lists it.
    Program(Arc<Program>),
    /// The statement does not compile in C: Parse.rc, error message and byte offset.
    Error { code: i32, message: String, offset: i32 },
    /// The generator does not support the statement yet: the engine's old output is kept.
    Unsupported,
}

/// `EXPLAIN <stmt>`: C's program, C's compile error, or "not supported yet".
pub(crate) fn c_explain(inner: &ConnectionInner, sql: &str) -> CExplain {
    c_explain_tail(inner, sql).0
}

/// [`c_explain`], also returning the byte offset of the first character past the statement.
/// The third value: C's `sqlite3Init()` loaded the schemas during this prepare.
pub(crate) fn c_explain_tail(inner: &ConnectionInner, sql: &str) -> (CExplain, usize, bool) {
    let (r, tail, loaded) = c_prepare(inner, sql);
    if trace_on() {
        let first: String = sql.chars().take(200).map(|c| if c == '\n' { ' ' } else { c }).collect();
        match &r {
            PrepareResult::Program(_) => eprintln!("cg: supported :: {first}"),
            PrepareResult::Error { message, .. } => eprintln!("cg: error: {message} :: {first}"),
            PrepareResult::Unsupported(why) => eprintln!("cg: unsupported: {why} :: {first}"),
        }
    }
    let r = match r {
        PrepareResult::Program(p) => CExplain::Program(Arc::new(*p)),
        PrepareResult::Error { code, message, offset } => CExplain::Error { code, message, offset },
        PrepareResult::Unsupported(_) => CExplain::Unsupported,
    };
    (r, tail, loaded)
}

/// CREATE [TEMP] TABLE can load the schema in the name reduction, before the
/// tokenizer yields a later syntax error in the column list.
pub(crate) fn starts_create_table(sql: &str) -> bool {
    use sqliters_codegen::tk::{TK_COMMENT, TK_CREATE, TK_SEMI, TK_SPACE, TK_TABLE, TK_TEMP};
    use sqliters_codegen::tokenize::sqlite3_get_token;

    let mut rest = sql.as_bytes();
    let mut tokens = std::iter::from_fn(|| {
        let (n, token) = sqlite3_get_token(rest);
        if n == 0 {
            return None;
        }
        rest = &rest[n..];
        Some(token)
    })
    .filter(|token| !matches!(*token, TK_COMMENT | TK_SPACE))
    .skip_while(|token| *token == TK_SEMI);
    if tokens.next() != Some(TK_CREATE) {
        return false;
    }
    match tokens.next() {
        Some(TK_TABLE) => true,
        Some(TK_TEMP) => tokens.next() == Some(TK_TABLE),
        _ => false,
    }
}

/// True if the statement text starts with `EXPLAIN` (also `EXPLAIN QUERY PLAN`).
pub(crate) fn is_explain(sql: &str) -> bool {
    use sqliters_codegen::tk::{TK_COMMENT, TK_EXPLAIN, TK_SPACE};
    use sqliters_codegen::tokenize::sqlite3_get_token;
    let z = sql.as_bytes();
    let mut pos = 0;
    let mut next = || loop {
        let (n, t) = sqlite3_get_token(&z[pos.min(z.len())..]);
        if n == 0 {
            return 0;
        }
        pos += n;
        if t != TK_SPACE && t != TK_COMMENT {
            return t;
        }
    };
    next() == TK_EXPLAIN
}

/// The `db->aLimit[]` entries the connection keeps in `DatabaseSet::c_limits`, and
/// SQLITE_LIMIT_LENGTH.
fn fill_c_limits(db: &mut Db<'_>, db_set: &crate::db_set::DatabaseSet, length_limit: i32) {
    use sqliters_codegen::consts::{
        SQLITE_LIMIT_COMPOUND_SELECT, SQLITE_LIMIT_CTES, SQLITE_LIMIT_LENGTH, SQLITE_LIMIT_LIKE_PATTERN_LENGTH,
        SQLITE_LIMIT_PARSER_DEPTH, SQLITE_LIMIT_SCHEMA, SQLITE_LIMIT_SQL_LENGTH,
        SQLITE_LIMIT_VARIABLE_NUMBER, SQLITE_LIMIT_VDBE_OP,
    };
    for id in [
        SQLITE_LIMIT_SQL_LENGTH,
        SQLITE_LIMIT_COMPOUND_SELECT,
        SQLITE_LIMIT_VDBE_OP,
        SQLITE_LIMIT_LIKE_PATTERN_LENGTH,
        SQLITE_LIMIT_VARIABLE_NUMBER,
        SQLITE_LIMIT_PARSER_DEPTH,
        SQLITE_LIMIT_SCHEMA,
        SQLITE_LIMIT_CTES,
    ] {
        db.a_limit[id as usize] = db_set.c_limits[id as usize];
    }
    db.a_limit[SQLITE_LIMIT_LENGTH as usize] = length_limit;
}
