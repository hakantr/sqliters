//! Adapter between the core and the port of C's code generator (`sqliters-codegen`).
//!
//! Step V1 uses the code generator for one thing only: `EXPLAIN <stmt>` prints C's listing
//! when the generator supports the whole statement. Statements are still executed by the
//! engine's executor. This module is the single place where connection state (flags, text
//! encoding, attached databases, application functions and collations) is handed to the
//! generator; later steps add the schema objects (C's `Table` / `Column` / `Index`) here.

use std::sync::Arc;

use sqliters_codegen::builtin_funcs::BuiltinFunc;
use sqliters_codegen::builtin_gate::{enabled_builtin_funcs, enabled_connection_funcs};
use sqliters_codegen::build_tab::SchemaRow;
use sqliters_codegen::consts::{SQLITE_DqsDML, SQLITE_LegacyFileFmt, SQLITE_TrustedSchema};
use sqliters_codegen::sqliteint::{VTable, VtabConnect, VtabModule};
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
}

/// What the generator's host reads the connection through. A prepare that owns the connection
/// (`Lent`) can lend it to the callbacks C runs while it prepares - the authorizer
/// (auth.c:228), xBestIndex (where.c:1775), xConnect (vtab.c:559) - because it holds it as
/// `&mut` and no borrow of its parts is outstanding while the callback runs: every read goes
/// through the cell, one `Host` call at a time. A prepare nested in a running statement only
/// reads (`Refs`).
enum Source<'a> {
    Refs {
        /// `db->xAuth`: the connection's authorizer
        authorizer: Option<&'a crate::driver::AuthorizerSlot>,
        /// `db->xProgress`, `db->nProgressOps`
        progress: Option<&'a crate::execution_context::ProgressTracker>,
        functions: &'a FunctionRegistry,
        collations: &'a CollationRegistry,
        db_set: &'a crate::db_set::DatabaseSet,
    },
    Lent {
        inner: std::cell::RefCell<&'a mut ConnectionInner>,
        /// the authorizer is asked ([`C_NO_AUTHORIZER`] is not set)
        use_auth: bool,
    },
}

/// The connection a prepare lends to xBestIndex (where.c:1775): taken from the prepare's cell
/// only while a statement of the module runs, so that the module's calls back into the
/// generator (`sqlite3_vtab_collation()` etc.) between its statements find the host free.
struct LazyLent<'c, 'a> {
    cell: &'c std::cell::RefCell<&'a mut ConnectionInner>,
    shared: Arc<crate::ConnectionShared>,
}

impl LazyLent<'_, '_> {
    /// Runs `f` on the connection while a statement of the module runs.
    fn session<R>(&mut self, f: impl FnOnce(&mut crate::ScopedScalarSession<'_>) -> R) -> R {
        let mut guard = self.cell.borrow_mut();
        let inner: &mut ConnectionInner = &mut guard;
        inner.publish(&self.shared);
        f(&mut crate::ScopedScalarSession { shared: &self.shared, inner })
    }
}

impl sqliters_types::LentSql for LazyLent<'_, '_> {
    #[allow(clippy::type_complexity)]
    fn execute_one(
        &mut self,
        sql: &str,
        first_row_only: bool,
        binding: &mut dyn FnMut(&str) -> Option<Value>,
    ) -> sqliters_types::Result<(usize, Vec<String>, Vec<Vec<Value>>)> {
        self.session(|s| sqliters_types::LentSql::execute_one(s, sql, first_row_only, binding))
    }

    fn prepare_stmt(&mut self, sql: &str, v2: bool, flags: u32) -> sqliters_types::Result<Box<dyn std::any::Any + Send>> {
        self.session(|s| sqliters_types::LentSql::prepare_stmt(s, sql, v2, flags))
    }

    fn finalize_stmt(&mut self, stmt: Box<dyn std::any::Any + Send>) -> sqliters_types::Result<()> {
        self.session(|s| sqliters_types::LentSql::finalize_stmt(s, stmt))
    }

    fn step_stmt(&mut self, stmt: &mut dyn std::any::Any) -> sqliters_types::Result<Option<Vec<Value>>> {
        self.session(|s| sqliters_types::LentSql::step_stmt(s, stmt))
    }

    fn reset_stmt(&mut self, stmt: &mut dyn std::any::Any) -> sqliters_types::Result<()> {
        self.session(|s| sqliters_types::LentSql::reset_stmt(s, stmt))
    }
}

/// A borrow of a part of the connection the generator reads: plain, or through the cell of a
/// lent prepare.
enum Bor<'b, T: ?Sized> {
    Plain(&'b T),
    Cell(std::cell::Ref<'b, T>),
}

impl<T: ?Sized> std::ops::Deref for Bor<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        match self {
            Bor::Plain(r) => r,
            Bor::Cell(r) => r,
        }
    }
}

struct CgenHost<'a> {
    bindings: PrepareBindings<'a>,
    src: Source<'a>,
    busy_timeout: Option<i64>,
    wal_autocheckpoint: i32,
    default_locking_mode: i64,
    explain_file_control: bool,
    /// set by [`Host::note_schema_loaded`]
    schema_loaded: std::cell::Cell<bool>,
    /// set by [`Host::note_schema_read`]: `sqlite3ReadSchema()` was called by this prepare
    schema_read: std::cell::Cell<bool>,
    /// set when [`Host::schema_rows`] had no rows read from the schema table to give
    /// `sqlite3InitCallback()` ran in this prepare (`db->mDbFlags |= DBFLAG_EncodingFixed`, prepare.c:104).
    callback_ran: std::cell::Cell<bool>,
    /// Inspect preparation without invoking application virtual-table callbacks.
    suppress_vtab_callbacks: bool,
    /// The virtual tables the generator needed but the registry has no connection for (an
    /// alter.c function after OP_ParseSchema cleared the schema): the caller connects them
    /// (C: `sqlite3VtabCallConnect()`) and runs the function again
    vtab_misses: Option<&'a std::cell::RefCell<Vec<(usize, String)>>>,
    /// The virtual-table instances handed to the generator: id -> (database, table)
    vtabs: std::cell::RefCell<Vec<(u64, String, String)>>,
    /// The imposter tables of every database (lower case) and their `imposterTable`, computed
    /// on first use: the generator asks for each table of a schema it loads.
    imposters: std::cell::OnceCell<Vec<(usize, String, u8)>>,
    /// The collating sequence entries the schema loads of this prepare made (callback.c:262).
    coll_entries: std::cell::RefCell<Vec<String>>,
}

/// `SQLITE_INDEX_CONSTRAINT_*` -> the core's operator.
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
}

impl VTabIndexInfoCalls for CallsAdapter<'_> {
    fn vtab_in(&mut self, i_cons: usize, b_handle: i32) -> bool {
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

/// `sqlite3CreateFunc()`: the `funcFlags` of an application-defined function.
pub(crate) fn func_flags(flags: FunctionFlags) -> u32 {
    let extra = flags.0
        & (FunctionFlags::DETERMINISTIC.0
            | FunctionFlags::DIRECTONLY.0
            | FunctionFlags::SUBTYPE.0
            | FunctionFlags::INNOCUOUS.0
            | FunctionFlags::RESULT_SUBTYPE.0
            | FunctionFlags::SELF_ORDER1.0);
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
        || enabled_connection_funcs().any(exact_utf8)
    {
        return true;
    }
    // A compatible connection-local overload takes precedence even if a
    // built-in with the requested arity would otherwise be a better match.
    if scalar.is_some()
        || aggregates.iter().any(|&(registered_arity, _, _)| registered_arity.is_none())
        || enabled_connection_funcs().any(|&(candidate, registered_arity, _, _, _, _)| {
            candidate.eq_ignore_ascii_case(name) && registered_arity == -1
        })
    {
        return false;
    }
    enabled_builtin_funcs().any(exact_utf8)
}

/// The function catalog used when the legacy compiler needs C's function flags.
pub(crate) struct FunctionHost<'a>(pub &'a FunctionRegistry, pub sqliters_codegen::sqliteint::LentSchemaSlot);

impl Host for FunctionHost<'_> {
    fn lend_schema_cache(&self, cache: Box<sqliters_codegen::sqliteint::SchemaCache>) {
        self.1.lend(cache);
    }

    fn take_lent_schema_cache(&self) -> Option<Box<sqliters_codegen::sqliteint::SchemaCache>> {
        self.1.take()
    }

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
            && enabled_connection_funcs().any(|f| f.0.eq_ignore_ascii_case(name))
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

impl<'a> CgenHost<'a> {
    fn db_set(&self) -> Bor<'_, crate::db_set::DatabaseSet> {
        match &self.src {
            Source::Refs { db_set, .. } => Bor::Plain(db_set),
            Source::Lent { inner, .. } => Bor::Cell(std::cell::Ref::map(inner.borrow(), |i| &i.db_set)),
        }
    }

    fn functions(&self) -> Bor<'_, FunctionRegistry> {
        match &self.src {
            Source::Refs { functions, .. } => Bor::Plain(functions),
            Source::Lent { inner, .. } => Bor::Cell(std::cell::Ref::map(inner.borrow(), |i| &i.functions)),
        }
    }

    fn collations(&self) -> Bor<'_, CollationRegistry> {
        match &self.src {
            Source::Refs { collations, .. } => Bor::Plain(collations),
            Source::Lent { inner, .. } => Bor::Cell(std::cell::Ref::map(inner.borrow(), |i| &i.collations)),
        }
    }

    /// The panic of an authorizer that ran in this prepare (see `AuthorizerSlot::panic_error`).
    fn authorizer_panic(&self) -> Option<SqliteError> {
        match &self.src {
            Source::Refs { authorizer, .. } => authorizer.and_then(|slot| slot.panic_error()),
            Source::Lent { inner, use_auth } => {
                if *use_auth { inner.borrow().authorizer.panic_error() } else { None }
            }
        }
    }

    /// Runs `f` on the instance of the connected virtual table (`db`, `tab`) with the connection
    /// lent for its callbacks that run SQL (xBestIndex, where.c:1775; xFindFunction,
    /// vtab.c:1241). The instance is checked out of the registry meanwhile, as it is for a
    /// running statement. `None` where this prepare only reads the connection (or the instance
    /// is not there): the caller uses the registry's instance directly.
    fn with_lent_instance<R>(
        &self,
        db: &str,
        tab: &str,
        f: impl FnOnce(&dyn sqliters_types::VirtualTable, &mut LazyLent<'_, '_>) -> R,
    ) -> Option<R> {
        let Source::Lent { inner, .. } = &self.src else { return None };
        let taken = {
            let mut guard = inner.borrow_mut();
            let reg = guard.db_set.vtab_registry_mut();
            let (caps, reentrant_err) = match reg.get_connected(db, tab).map(|e| &e.state) {
                Some(crate::vtab::VTabInstanceState::Available(vt)) => (
                    Some((vt.has_scalar_overloads(), vt.has_rename())),
                    vt.reentrant_best_index_error(),
                ),
                _ => (None, None),
            };
            let taken = reg.checkout_vtab_instance(db, tab);
            if taken.is_ok()
                && let Some(entry) = reg.get_connected_mut(db, tab)
            {
                entry.busy_caps = caps;
                entry.busy_best_index_err = reentrant_err;
            }
            taken
        };
        let vt = taken.ok()?;
        let shared = inner.borrow().shared_weak.upgrade();
        let out = shared.map(|shared| f(&*vt, &mut LazyLent { cell: inner, shared }));
        {
            let mut guard = inner.borrow_mut();
            let reg = guard.db_set.vtab_registry_mut();
            reg.restore_vtab(db, tab, vt);
            if let Some(entry) = reg.get_connected_mut(db, tab) {
                entry.busy_caps = None;
                entry.busy_best_index_err = None;
            }
        }
        out
    }

    /// `pModule->xBestIndex` (where.c:1775), see [`Self::with_lent_instance`].
    fn call_best_index(
        &self,
        db: &str,
        tab: &str,
        v: &mut VTabIndexInfo,
        calls: &mut CallsAdapter<'_>,
    ) -> sqliters_types::Result<()> {
        if let Some(out) = self.with_lent_instance(db, tab, |vt, lent| vt.best_index_lent(v, calls, lent)) {
            return out;
        }
        let ds = self.db_set();
        let reg = ds.vtab_registry();
        let Some(entry) = reg.get_connected(db, tab) else { return Err(SqliteError::new(ErrorCode::Error, "no such table")) };
        let crate::vtab::VTabInstanceState::Available(vt) = &entry.state else {
            if let Some(msg) = entry.busy_best_index_err {
                return Err(SqliteError::new(ErrorCode::Error, msg));
            }
            return Err(SqliteError::new(ErrorCode::Locked, "virtual table is locked"));
        };
        vt.best_index_calls(v, calls)
    }

    /// Runs `f` with the connection lent to a callback of this prepare: no part of it is
    /// borrowed while `f` runs. `None` where the prepare only reads the connection.
    fn with_lent<R>(&self, f: impl FnOnce(&mut ConnectionInner, &Arc<crate::ConnectionShared>) -> R) -> Option<R> {
        let Source::Lent { inner, .. } = &self.src else { return None };
        let shared = inner.borrow().shared_weak.upgrade()?;
        let mut guard = inner.borrow_mut();
        let inner: &mut ConnectionInner = &mut guard;
        inner.publish(&shared);
        Some(f(inner, &shared))
    }
}

impl CgenHost<'_> {
    /// [`Host::vtab_connect`]; `may_connect`: the table may be connected now (once).
    fn vtab_connect_once(
        &self, i_db: usize, table: &str, _module: &str, _args: &[String], eponymous: bool, may_connect: bool,
    ) -> VtabConnect {
            if self.suppress_vtab_callbacks { return VtabConnect::Unsupported; }
        // sqlite3VtabCallConnect() (vtab.c:698; build.c:3237 sqlite3ViewGetColumnNames): a virtual table
        // the statement names that is not connected is connected - xConnect runs - as the
        // statement is coded, and the coding goes on. (A prepare that owns the connection can;
        // the constructor may run SQL on it, the lent connection.)
        if may_connect && matches!(self.src, Source::Lent { .. }) {
            let missing = {
                let ds = self.db_set();
                let reg = ds.vtab_registry();
                ds.slots().get(i_db).is_some_and(|slot| {
                    reg.get_connected(&slot.name, table).is_none()
                        && !(eponymous && reg.get_connected_eponymous(table).is_some())
                })
            };
            if missing && vtab_connect_error(i_db, table).is_none() {
                let name = table.to_owned();
                let connected = self.with_lent(|inner, shared| {
                    crate::connect_vtab_misses(shared, inner, vec![(i_db, name.clone())], &mut Vec::new())
                });
                if connected == Some(true) {
                    return self.vtab_connect_once(i_db, table, _module, _args, eponymous, false);
                }
            }
        }
        let ds = self.db_set();
        let Some(slot) = ds.slots().get(i_db) else { return VtabConnect::Unsupported };
        let ds = self.db_set();
        let reg = ds.vtab_registry();
        // (the core connects the virtual tables a statement names before the generator runs,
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
        // (an instance a prepare has lent to its xBestIndex is still the table to a statement
        // that module runs and that names it: C's VTable stays where it is)
        let (has_scalar_overloads, has_rename) = match &entry.state {
            crate::vtab::VTabInstanceState::Available(vt) => {
                let overloads = match crate::vtab::catch_callback_panic("vtab xFindFunction capability", || {
                    Ok(vt.has_scalar_overloads())
                }) {
                    Ok(supported) => supported,
                    Err(error) => return VtabConnect::Err(error.extended_code, error.message),
                };
                // pModule->xRename!=0
                (overloads, vt.has_rename())
            }
            crate::vtab::VTabInstanceState::Busy => match entry.busy_caps {
                Some(caps) => caps,
                None => return VtabConnect::Unsupported,
            },
        };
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
                // (the core's module-level risk flags stand in for sqlite3_vtab_config() calls
                // a module would make in xConnect: the same flags the core's own checks use)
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
}

impl Host for CgenHost<'_> {
    fn prepare_interrupt_pending(&self) -> bool {
        // tokenize.c:616: "if( AtomicLoad(&db->u1.isInterrupted) )" at each token of the statement
        match &self.src {
            Source::Lent { inner, .. } => {
                let inner = inner.borrow();
                inner.shared_weak.upgrade().is_some_and(|shared| inner.default_interrupt_pending(&shared))
            }
            Source::Refs { .. } => false,
        }
    }

    fn progress_ops(&self) -> u64 {
        match &self.src {
            Source::Refs { progress, .. } => progress.map_or(0, |p| p.interval()),
            Source::Lent { inner, .. } => inner.borrow().progress.interval(),
        }
    }

    fn progress_invoke(&self) -> bool {
        // "db->xProgress(db->pProgressArg)" (util.c:230): a handler that panics asks for an
        // interrupt as the machine does (the error ends the statement)
        match &self.src {
            Source::Refs { progress, .. } => {
                let Some(cb) = progress.and_then(|p| p.callback()) else { return false };
                crate::execution_context::catch_infallible_callback_panic("progress_handler", || {
                    cb(&mut crate::hook_call::NoScopedSql)
                })
                .unwrap_or(true)
            }
            Source::Lent { .. } => self
                .with_lent(|inner, shared| inner.call_progress_handler(Some(shared)).unwrap_or(true))
                .unwrap_or(false),
        }
    }

    fn bound_value(&self, i_var: usize) -> Option<Value> {
        let PrepareBindings::Read(values) = self.bindings else { return None };
        values.get(i_var.checked_sub(1)?)
            .filter(|v| !matches!(v, Value::Null)).cloned()
    }

    #[cfg(feature = "stat4")]
    fn stat4_bound_value(&self, i_var: usize) -> Option<Value> {
        let PrepareBindings::Read(values) = self.bindings else { return None };
        Some(values.get(i_var.checked_sub(1)?).cloned().unwrap_or(Value::Null))
    }

    #[cfg(feature = "stat4")]
    fn stat4_eval_function(
        &self,
        name: &str,
        args: &[Value],
    ) -> Result<Option<Value>, (i32, String)> {
        let enc = self
            .db_set()
            .main_slot()
            .btree
            .as_ref()
            .map_or(TextEncoding::Utf8, |b| b.encoding());
        let len_limit = self.db_set().c_limits[0];
        let rt_args: Vec<sqliters_types::RuntimeValue> =
            args.iter().cloned().map(sqliters_types::RuntimeValue::from).collect();
        let runtime_ctx = sqliters_vdbe::VmRuntimeContext {
            text_encoding: enc,
            length_limit: Some(len_limit),
            ..sqliters_vdbe::VmRuntimeContext::default()
        };
        match self.functions().call_scalar(name, &rt_args, &runtime_ctx, false) {
            Ok(rv) => Ok(Some(rv.value)),
            Err(e) => Err((e.code as i32, e.message)),
        }
    }

    #[cfg(feature = "stat4")]
    fn stat4_compare_coll(&self, coll_name: &str, a: &[u8], b: &[u8]) -> i32 {
        let enc = self
            .db_set()
            .main_slot()
            .btree
            .as_ref()
            .map_or(TextEncoding::Utf8, |b| b.encoding());
        let ord = match (std::str::from_utf8(a), std::str::from_utf8(b)) {
            (Ok(sa), Ok(sb)) => self
                .collations()
                .compare(coll_name, sa, sb, enc)
                .unwrap_or_else(|_| a.cmp(b)),
            _ => a.cmp(b),
        };
        match ord {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        }
    }

    fn pragma_collations(&self) -> Option<Vec<String>> {
        Some(self.collations().all_collation_names())
    }
    fn pragma_module_names(&self) -> Option<Vec<String>> {
        Some(self.db_set().vtab_registry().module_names_in_hash_order())
    }
    fn authorize(
        &self,
        code: i32,
        z_arg1: Option<&str>,
        z_arg2: Option<&str>,
        z_arg3: Option<&str>,
        z_auth_context: Option<&str>,
    ) -> i32 {
        match &self.src {
            Source::Refs { authorizer: Some(slot), .. } => slot.call(None, code, z_arg1, z_arg2, z_arg3, z_auth_context),
            Source::Refs { .. } => 0,
            Source::Lent { use_auth: false, .. } => 0,
            Source::Lent { inner, .. } => {
                // (sqlite3AuthCheck, auth.c:228: xAuth runs under the recursive db->mutex and
                // may prepare and step statements of its own on the connection; `db->pParse`
                // is set, so they can not change the schema)
                let scoped = inner.borrow().authorizer.scoped();
                match scoped {
                    // (a plain authorizer has no connection to use)
                    None => inner.borrow().authorizer.call(None, code, z_arg1, z_arg2, z_arg3, z_auth_context),
                    Some(cb) => self
                        .with_lent(|inner, shared| {
                            let mut session = crate::ScopedScalarSession { shared, inner: &mut *inner };
                            let outcome = crate::driver::run_scoped_authorizer(
                                &cb, &mut session, code, z_arg1, z_arg2, z_arg3, z_auth_context,
                            );
                            inner.authorizer.answer(outcome)
                        })
                        .unwrap_or(0),
                }
            }
        }
    }

    fn pragma_function_list(&self) -> Option<Vec<Vec<Value>>> {
        Some(crate::stmt_class::pragma_function_list(&self.functions()).rows)
    }
    fn pragma_file_control(&self, i_db: usize, name: &str, value: Option<&str>)
        -> sqliters_types::Result<Option<String>> {
        if !self.explain_file_control {
            return Ok(None);
        }
        let result = self.db_set().pragma_file_control(sqliters_types::DatabaseId(i_db), name, value);
        if let Ok(Some(answer)) = &result {
            C_FILE_CONTROL_ANSWER.with(|c| *c.borrow_mut() = Some(answer.clone()));
        }
        result
    }
    fn pragma_temp_directory(&self) -> Option<String> {
        sqliters_vfs::temporary_directory()
    }
    fn pragma_mmap_size(&self, i_db: usize, request: Option<i64>) -> Option<sqliters_types::Result<Option<i64>>> {
        let ds = self.db_set();
        let slot = ds.slots().get(i_db)?;
        if i_db == 1 && slot.btree.is_none() { return Some(Ok(None)); }
        Some(slot.btree.as_ref()?.pager().predict_mmap_size(request))
    }
    fn pragma_text(&self, i_db: usize, name: &str) -> Option<String> {
        if name == "lock_status" {
            // PRAGMA lock_status: sqlite3_file_control(SQLITE_FCNTL_LOCKSTATE) of the database
            // file; "closed" without a pager, None ("unknown") when no file answers (a TEMP
            // database still in the page cache has no file yet)
            let ds = self.db_set();
            let slot = ds.slots().get(i_db)?;
            let Some(bt) = slot.btree.as_ref() else { return Some("closed".to_owned()) };
            if i_db == 1
                && self.db_set().temp_store() == crate::db_set::TempStoreMode::Default
                && bt.pager().page_count() <= bt.pager().cache_size().unsigned_abs()
            {
                return None;
            }
            return bt.pager().lock_state_for_diagnostics().ok().flatten().map(|l| l.as_diagnostic_str().to_owned());
        }
        if name != "filename" { return None; }
        let ds = self.db_set();
        let slot = ds.slots().get(i_db)?;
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
        if name == "temp_store" { return Some(self.db_set().temp_store().as_int()); }
        if name == "temp_transaction" {
            return Some(i64::from(self.db_set().slots().get(1)?.btree.as_ref()
                .is_some_and(|bt| bt.transaction_state() != sqliters_pager::TransactionState::Open)));
        }
        if name == "default_locking_mode" { return Some(self.default_locking_mode); }
        if name == "busy_timeout" { return self.busy_timeout; }
        if name == "wal_autocheckpoint" { return Some(i64::from(self.wal_autocheckpoint)); }
        if i_db == 1 && name == "cache_size" {
            return Some(i64::from(self.db_set().temp_schema_cache_size()));
        }
        let ds = self.db_set();
        let slot = ds.slots().get(i_db)?;
        if i_db == 1 && slot.btree.is_none() {
            if name == "locking_mode" { return Some(1); }
            if name == "locking_mode_settable" { return Some(0); }
        }
        if i_db == 1 && slot.btree.is_none() && name == "cache_spill" {
            let size = u32::try_from(self.db_set().next_page_size).ok()
                .filter(|n| sqliters_pager::DatabaseHeader::is_valid_page_size(*n))
                .unwrap_or(self.db_set().attach_page_size());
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

    fn note_schema_read(&self) {
        self.schema_read.set(true);
    }

    fn load_text_encoding(&self, i_db: usize) -> Option<u8> {
        let Source::Lent { inner, .. } = &self.src else { return None };
        let mut inner = inner.borrow_mut();
        // prepare.c:331-345: until the encoding is fixed the main database's recorded one is ENC(db)
        if i_db != 0 || inner.db_set.c_encoding_fixed() {
            return None;
        }
        let first = !inner.db_set.slots()[0].schema.loaded;
        let bt = inner.db_set.main_btree();
        if bt.pager().page_count() == 0 || bt.pager().header().text_encoding_unset {
            return None;
        }
        let enc = bt.encoding();
        inner.connection_encoding = enc;
        if first {
            // (callback.c:181-188: initializing the recorded encoding expires the statements)
            inner.restore_main_schema_encoding();
        }
        Some(inner.effective_encoding() as u8)
    }

    fn load_schema_cookie(&self, i_db: usize) -> Option<i32> {
        // (a prepare that is lent the connection reads the rows itself, from the file; one that
        // only sees it takes the cookie of the catalog)
        let Source::Lent { inner, .. } = &self.src else { return None };
        let mut inner = inner.borrow_mut();
        // (the schema is read again: the in-memory cookie is the file's, C has no cookie ahead of it)
        inner.db_set.c_drop_cookie_ahead(i_db);
        let bt = inner.db_set.slots().get(i_db)?.btree.as_ref()?;
        Some(bt.pager().header().schema_cookie as i32)
    }

    fn file_text_encoding(&self, i_db: usize) -> Option<u8> {
        let ds = self.db_set();
        let bt = ds.slots().get(i_db)?.btree.as_ref()?;
        let hdr = bt.pager().header();
        if bt.pager().page_count() == 0 || hdr.text_encoding_unset {
            return None;
        }
        // (the raw two bits: an encoding field of 4 is 0, not UTF-8)
        let raw = if hdr.text_encoding_stored != 0 { hdr.text_encoding_stored & 3 } else { hdr.text_encoding };
        Some(raw as u8)
    }

    fn load_file_format(&self, i_db: usize) -> Option<u8> {
        let Source::Lent { inner, .. } = &self.src else { return None };
        let inner = inner.borrow();
        let bt = inner.db_set.slots().get(i_db)?.btree.as_ref()?;
        Some(bt.pager().header().schema_format as u8)
    }

    fn note_init_callback(&self) {
        self.callback_ran.set(true);
    }

    fn note_temp_opened(&self) -> i32 {
        C_TEMP_OPENED.with(|c| c.set(true));
        // (sqlite3OpenTempDatabase() opens the Btree at once: what the generator reads of TEMP
        // after it sees it. A prepare that only sees the connection leaves it to the caller.)
        if let Source::Lent { inner, .. } = &self.src
            && !C_PREVIEW.with(std::cell::Cell::get)
        {
            let mut inner = inner.borrow_mut();
            if !inner.db_set.is_temp_open() {
                let (encoding, writable_schema) = (inner.effective_encoding(), inner.writable_schema);
                if let Err(e) = inner.db_set.ensure_temp_open(encoding, writable_schema) {
                    C_TEMP_OPENED.with(|c| c.set(false));
                    return e.extended_code;
                }
            }
        }
        0
    }

    fn deleted_user_arities(&self, name: &str) -> Vec<i16> {
        FunctionHost(&self.functions(), Default::default()).deleted_user_arities(name)
    }

    fn user_functions(&self, name: &str) -> Vec<Arc<FuncDef>> {
        FunctionHost(&self.functions(), Default::default()).user_functions(name)
    }

    fn find_collation(&self, name: &str) -> Option<String> {
        self.collations().registered_name(name)
    }

    fn has_collation_entry(&self, name: &str) -> bool {
        self.collations().has_entry(name)
            || self.coll_entries.borrow().iter().any(|n| n.eq_ignore_ascii_case(name))
    }

    fn note_collation_entry(&self, name: &str) {
        if self.has_collation_entry(name) {
            return;
        }
        // (the entry stays in db->aCollSeq: the connection's registry keeps it)
        if let Source::Lent { inner, .. } = &self.src
            && let Ok(mut inner) = inner.try_borrow_mut()
        {
            inner.collations.note_entry(name);
            return;
        }
        self.coll_entries.borrow_mut().push(name.to_owned());
    }

    fn table_imposter(&self, i_db: usize, name: &str) -> u8 {
        let imposters = self.imposters.get_or_init(|| {
            self.db_set()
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
        self.db_set().slots().get(1).is_some_and(|temp| {
            temp.schema.triggers.iter().any(|tr| tr.detached_to_temp && tr.name.eq_ignore_ascii_case(name))
        })
    }

    fn schema_rows(&self, i_db: usize) -> Result<Vec<SchemaRow>, sqliters_codegen::build_tab::SchemaReadError> {
        // prepare.c:392-415: sqlite3InitOne() runs sqlite3_exec("SELECT*FROM ... ORDER BY rowid"),
        // which consumes one recursion level in sqlite3LockAndPrepare() (trunk 0fe0bc3).
        // Count this only when C's schema is actually being loaded (!slot.c_loaded), not when
        // codegen repopulates its in-memory SchemaCache for an already-loaded schema.
        let is_unloaded = self.db_set().slots().get(i_db).is_some_and(|s| s.btree.is_some() && !s.c_loaded);
        if is_unloaded {
            if self.db_set().recursion.enter_prepare().is_err() {
                let err = SqliteError::new(ErrorCode::Error, "SQL logic error");
                if let Source::Lent { inner, .. } = &self.src {
                    inner.borrow_mut().c_schema_read_err.get_or_insert(err.clone());
                }
                return Err(sqliters_codegen::build_tab::SchemaReadError {
                    code: err.extended_code,
                    message: err.message,
                });
            }
            self.db_set().recursion.leave_prepare();
        }
        // prepare.c:392-404: "SELECT*FROM\"%w\".%s ORDER BY rowid" run with sqlite3_exec() on the
        // connection: a prepare that is lent the connection reads the schema table itself; one
        // that only sees it takes the rows read at the point where C loads the schema
        // (`ConnectionInner::c_prefetch_schema_rows`, `c_read_pending_schema_rows`).
        // (the rows stay kept until the prepare ends: a module's connect inside this prepare
        // loads the schema it sees from the same read, `Statement::prepare_program_in_session`)
        let kept = self.db_set().slots().get(i_db).and_then(|s| match &self.src {
            Source::Lent { .. } => s.c_peek_schema_rows_for_load().or_else(|| s.shared_schema_rows()),
            Source::Refs { .. } => s.c_peek_schema_rows().or_else(|| s.shared_schema_rows()),
        });
        let read = match &self.src {
            Source::Lent { inner, .. } => match kept {
                Some(k) => Some(k),
                // (prepare.c:392-410: the failing read is the load's result)
                None => {
                    let res = inner.borrow_mut().c_read_schema_rows(i_db, true);
                    let read = res.map_err(|e| {
                        // (the statement fails with it: the load is not tried again by the caller)
                        inner.borrow_mut().c_schema_read_err.get_or_insert(e.clone());
                        sqliters_codegen::build_tab::SchemaReadError { code: e.extended_code, message: e.message }
                    })?;
                    // (the one read of this load: the core's catalog is built from the same rows,
                    // and they are not kept past the prepare)
                    if let Some(rows) = &read
                        && let Some(slot) = inner.borrow_mut().db_set.slots_mut().get_mut(i_db)
                    {
                        slot.c_store_schema_rows(rows.clone());
                        slot.c_schema_rows_used.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    read
                }
            },
            Source::Refs { .. } => kept,
        };
        // (a prepare that only sees the connection finds the rows its caller read at the point where
        // C loads the schema, `c_read_pending_schema_rows`: no rows is a load that failed)
        let load = match read {
            Some(load) => load,
            // (prepare.c:331-345, 392: a database without a Btree - TEMP before sqlite3OpenTempDatabase()
            // - has no schema table to read)
            None if self.db_set().slots().get(i_db).is_none_or(|s| s.btree.is_none()) => {
                crate::db_set::LoadRows::default()
            }
            None => {
                return Err(sqliters_codegen::build_tab::SchemaReadError {
                    code: sqliters_codegen::sqliteint::SQLITE_NOMEM,
                    message: "out of memory".to_owned(),
                });
            }
        };
        // (sqlite3AnalysisLoad() follows the schema rows of the same load: Host::stat1_rows)
        if let Some(slot) = self.db_set().slots().get(i_db) {
            *slot.c_stat_load.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(load.stat);
            #[cfg(feature = "stat4")]
            {
                *slot.c_stat4_load.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(load.stat4);
            }
        }
        Ok(load.rows)
    }

    fn stat1_rows(&self, i_db: usize) -> Vec<(String, Option<String>, String)> {
        // analysisLoader() sees the rows in the order its "SELECT tbl,idx,stat FROM
        // sqlite_stat1" scan returned them: reversed under PRAGMA reverse_unordered_selects
        self.db_set().slots().get(i_db).map_or_else(Vec::new, |s| {
            // analyze.c:1850: the rows the load's own read of sqlite_stat1 returned
            let mut rows = s.c_stat_load.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take().unwrap_or_default();
            if s.c_stat_reverse {
                rows.reverse();
            }
            rows
        })
    }

    #[cfg(feature = "stat4")]
    fn stat4_rows(&self, i_db: usize) -> Vec<sqliters_codegen::sqliteint::Stat4Row> {
        self.db_set().slots().get(i_db).map_or_else(Vec::new, |s| {
            let mut rows = s.c_stat4_load.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take().unwrap_or_default();
            if s.c_stat_reverse {
                rows.reverse();
            }
            rows
        })
    }

    fn rowest_clamped_tables(&self, i_db: usize) -> Vec<String> {
        self.db_set()
            .slots()
            .get(i_db)
            .map_or_else(Vec::new, |s| s.c_rowest_tables.iter().cloned().collect())
    }

    fn note_rowest_clamped(&self, i_db: usize, table: &str) {
        C_ROWEST.with(|c| c.borrow_mut().push((i_db, table.to_ascii_lowercase())));
    }

    fn maybe_reanalyze_tables(&self, i_db: usize) -> Vec<String> {
        self.db_set().slots().get(i_db).map_or_else(Vec::new, |s| {
            s.c_maybe_reanalyze
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .cloned()
                .collect()
        })
    }

    fn note_maybe_reanalyze(&self, i_db: usize, table: &str) {
        if let Some(s) = self.db_set().slots().get(i_db) {
            s.c_maybe_reanalyze
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(table.to_ascii_lowercase());
        }
    }

    fn rowest_clamped(&self, i_db: usize) -> bool {
        self.db_set()
            .slots()
            .get(i_db)
            .is_some_and(|s| s.c_rowest_clamped)
    }

    fn tbl_hash_log(&self, i_db: usize) -> Option<(Vec<String>, Vec<(bool, String)>)> {
        self.db_set()
            .slots()
            .get(i_db)
            .and_then(|s| s.c_tbl_hash.clone())
    }

    fn take_schema_cache(&self) -> Option<Box<sqliters_codegen::sqliteint::SchemaCache>> {
        self.db_set().c_schema_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    }


    fn keep_schema_cache(&self, cache: Box<sqliters_codegen::sqliteint::SchemaCache>) {
        *self.db_set().c_schema_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cache);
    }

    fn lend_schema_cache(&self, cache: Box<sqliters_codegen::sqliteint::SchemaCache>) {
        *self.db_set().c_schema_lent.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cache);
    }

    fn take_lent_schema_cache(&self) -> Option<Box<sqliters_codegen::sqliteint::SchemaCache>> {
        self.db_set().c_schema_lent.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    }

    fn schema_log_position(&self, i_db: usize) -> Option<sqliters_codegen::sqliteint::SchemaPos> {
        let ds = self.db_set();
        let slot = ds.slots().get(i_db)?;
        Some(sqliters_codegen::sqliteint::SchemaPos {
            database: slot.schema_instance_id.0,
            generation: slot.c_clear_seq,
        })
    }

    fn schema_position_valid(&self, i_db: usize, at: sqliters_codegen::sqliteint::SchemaPos) -> bool {
        self.db_set().slots().get(i_db).is_some_and(|slot| slot.c_position_valid(at))
    }

    fn created_since_load(&self, i_db: usize, name: &str) -> bool {
        self.db_set().slots().get(i_db).is_some_and(|s| s.c_incremental.contains(name))
    }

    fn vtab_module(&self, name: &str, lazy: bool) -> Option<VtabModule> {
        if self.suppress_vtab_callbacks { return None; }
        let ds = self.db_set();
        let reg = ds.vtab_registry();
        let (module, reg_name) = match reg.get_module(name) {
            Some(m) => (m, reg.registered_module_name(name).unwrap_or(name).to_owned()),
            None if lazy => {
                let (reg_name, m) = crate::vtab::VTabRegistry::lazy_module(name)?;
                (m, reg_name)
            }
            None => return None,
        };
        let has_integrity = ["fts3", "fts4", "fts5", "rtree", "rtree_i32", "vtablog", "vec1"]
            .iter()
            .any(|m| reg_name.eq_ignore_ascii_case(m));
        Some(VtabModule {
            name: reg_name,
            eponymous: module.is_eponymous(),
            shadow_names: module.shadow_table_suffixes().iter().map(|s| (*s).to_owned()).collect(),
            // the built-in modules whose C sqlite3_module (iVersion 4) has an xIntegrity (geopolyModule
            // is iVersion 3: pragma.c:2236 skips it)
            has_integrity,
        })
    }

    fn vtab_connect(&self, i_db: usize, table: &str, module: &str, args: &[String], eponymous: bool) -> VtabConnect {
        self.vtab_connect_once(i_db, table, module, args, eponymous, true)
    }

    fn vtab_best_index(&self, vtab_id: u64, info: &mut IndexInfo, hidden: &mut dyn IndexInfoHidden) -> (i32, Option<String>) {
        let found = self
            .vtabs
            .borrow()
            .iter()
            .find(|(i, _, _)| *i == vtab_id)
            .map(|(_, d, t)| (d.clone(), t.clone()))
            .or_else(|| self.db_set().vtab_registry().find_name_by_p4_id(vtab_id));
        let Some((db, tab)) = found else { return (1, None) };
        let mut busy_best_index_fn = None;
        {
            let ds = self.db_set();
            let reg = ds.vtab_registry();
            let Some(entry) = reg.get_connected(&db, &tab) else { return (1, None) };
            if !matches!(entry.state, crate::vtab::VTabInstanceState::Available(_)) {
                // vdbe.c:8732 (trunk f600b79): if a SQLITE_PREPARE_NO_VTAB statement is
                // running while this virtual table is checked out (e.g. FTS5 shadow-table
                // trigger re-entering the same table), let planning finish so OP_VOpen
                // rejects it at step time with "unsafe use of a virtual table".
                if ds.n_no_vtab_exec > 0 {
                    return (0, None);
                }
                if let Some(f) = entry.busy_best_index_fn {
                    busy_best_index_fn = Some(f);
                } else if let Some(ref err) = entry.busy_reentrant_err {
                    let rc = if ds.c_extended_result_codes && err.extended_code != 0 {
                        err.extended_code
                    } else {
                        err.code as i32
                    };
                    return (rc, Some(err.message.clone()));
                } else if let Some(msg) = entry.busy_best_index_err {
                    return (1, Some(msg.to_owned()));
                } else {
                    return (1, None);
                }
            }
        }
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
        let mut calls = CallsAdapter { h: hidden };
        let r = if let Some(f) = busy_best_index_fn {
            f(&mut v, &mut calls)
        } else {
            self.call_best_index(&db, &tab, &mut v, &mut calls)
        };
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
        let found = self
            .vtabs
            .borrow()
            .iter()
            .find(|(i, _, _)| *i == vtab_id)
            .map(|(_, d, t)| (d.clone(), t.clone()))
            .or_else(|| self.db_set().vtab_registry().find_name_by_p4_id(vtab_id));
        let Some((db, tab)) = found else { return Ok((0, None)) };
        // (the module's xFindFunction, vtab.c:1241: it may run SQL on the connection)
        if let Ok(arity) = usize::try_from(n_arg) {
            let lent = self.with_lent_instance(&db, &tab, |vt, lent| vt.find_function_lent(name, arity, lent));
            let found = match lent {
                Some(found) => found,
                None => {
                    let ds = self.db_set();
                    let reg = ds.vtab_registry();
                    match reg.get_connected(&db, &tab).map(|e| &e.state) {
                        Some(crate::vtab::VTabInstanceState::Available(table)) => table.find_function(name, arity),
                        _ => None,
                    }
                }
            };
            if let Some(callback) = found
                && callback.result_code() != 0
            {
                return Ok((callback.result_code(), Some(callback)));
            }
        }
        let ds = self.db_set();
        let reg = ds.vtab_registry();
        let Some(entry) = reg.get_connected(&db, &tab) else { return Ok((0, None)) };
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
/// opens the core's temp database too (C's `db->aDb[1].pBt` is set from then on).
pub(crate) fn take_c_temp_opened() -> bool {
    C_TEMP_OPENED.with(|c| c.replace(false))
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
    /// A preview of the generator's program (`Connection::c_generated_program`): no effect of the
    /// prepare reaches the connection, TEMP is not opened.
    static C_PREVIEW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static C_QUIET: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The prepare is the one whose program runs: sqlite3Pragma's file control
    /// (SQLITE_FCNTL_PRAGMA) belongs to it.
    static C_FILE_CONTROL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The answer of the VFS to the PRAGMA file control of the prepare that finished last
    /// (pragma.c:484-504, `sqlite3_file_control(SQLITE_FCNTL_PRAGMA)`): the statement's result row.
    static C_FILE_CONTROL_ANSWER: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    /// `prepFlags` of the sqlite3Prepare() in progress (`SQLITE_PREPARE_*`, with SAVESQL for
    /// the v2/v3 interfaces): `make_db_from` hands them to the generator's `Db`.
    static C_PREP_FLAGS: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

thread_local! {
    /// `SQLITE_PREPARE_*` flags a virtual table module prepares its statements with
    /// (`sqlite3_prepare_v3`), while one of its statements runs; 0: none given.
    static C_MODULE_PREP_FLAGS: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

/// While alive, the module statements run on this thread are prepared with `flags`.
pub(crate) struct ModulePrepFlagsScope(u8);

impl ModulePrepFlagsScope {
    pub(crate) fn enter(flags: u32) -> Self {
        let f = (flags & SQLITE_PREPARE_MASK_U32) as u8;
        ModulePrepFlagsScope(C_MODULE_PREP_FLAGS.with(|c| c.replace(f)))
    }
}

impl Drop for ModulePrepFlagsScope {
    fn drop(&mut self) {
        C_MODULE_PREP_FLAGS.with(|c| c.set(self.0));
    }
}

const SQLITE_PREPARE_MASK_U32: u32 = sqliters_codegen::consts::SQLITE_PREPARE_MASK as u32;

/// The `prepFlags` a module statement is prepared with: `SQLITE_PREPARE_SAVESQL` (v3) and the
/// module's flags; 0 when the module gave none (the flags of the surrounding prepare apply).
pub(crate) fn module_prep_flags() -> u8 {
    match C_MODULE_PREP_FLAGS.with(std::cell::Cell::get) {
        0 => 0,
        f => f | sqliters_codegen::consts::SQLITE_PREPARE_SAVESQL as u8,
    }
}

/// The `prepFlags` of the statement being prepared (or prepared again) on this thread.
pub(crate) fn prep_flags() -> u8 {
    C_PREP_FLAGS.with(std::cell::Cell::get)
}

/// While alive, every prepare on this thread runs with these `prepFlags` (prepare.c:757
/// `sParse.prepFlags = prepFlags & 0xff`); restores the previous value.
pub(crate) struct PrepFlagsScope(u8);

impl PrepFlagsScope {
    pub(crate) fn enter(flags: u8) -> Self {
        PrepFlagsScope(C_PREP_FLAGS.with(|c| c.replace(flags)))
    }
}

impl Drop for PrepFlagsScope {
    fn drop(&mut self) {
        C_PREP_FLAGS.with(|c| c.set(self.0));
    }
}

/// While alive, a prepare does not open TEMP (see `C_PREVIEW`).
pub(crate) struct PreviewScope(bool);
impl PreviewScope {
    pub(crate) fn enter() -> Self { PreviewScope(C_PREVIEW.with(|c| c.replace(true))) }
}
impl Drop for PreviewScope {
    fn drop(&mut self) { C_PREVIEW.with(|c| c.set(self.0)); }
}

/// Run C's parser and code generator over one statement (`sqlite3Prepare`).
/// The third value: C's `sqlite3Init()` loaded the schemas during this prepare.
pub(crate) fn c_prepare(inner: &mut ConnectionInner, sql: &str) -> (PrepareResult, usize, bool) {
    let (r, tail, loaded, _) = c_prepare_impl(PrepInner::Lent(inner), sql, PrepareBindings::Unbound, false);
    (r, tail, loaded)
}

/// [`c_prepare`] / [`c_prepare_bound`] that also says whether the prepare called
/// `sqlite3ReadSchema()` (prepare.c:504-520): the statement reads the schema, loaded already
/// or not. The fourth value.
pub(crate) fn c_prepare_read(
    inner: &mut ConnectionInner, sql: &str, bound: Option<&[Value]>,
) -> (PrepareResult, usize, bool, bool) {
    let bindings = bound.map_or(PrepareBindings::Unbound, PrepareBindings::Read);
    c_prepare_impl(PrepInner::Lent(inner), sql, bindings, false)
}

/// Recompile with the old statement's parameter values (pParse->pReprepare).
pub(crate) fn c_prepare_bound(inner: &mut ConnectionInner, sql: &str, values: &[Value]) -> (PrepareResult, usize, bool) {
    let (r, tail, loaded, _) = c_prepare_impl(PrepInner::Lent(inner), sql, PrepareBindings::Read(values), false);
    (r, tail, loaded)
}

pub(crate) fn c_explain_bound(inner: &mut ConnectionInner, sql: &str, values: &[Value]) -> CExplain {
    match c_prepare_bound(inner, sql, values).0 {
        PrepareResult::Program(p) => CExplain::Program(Arc::new(*p)),
        PrepareResult::Error { code, message, offset } => CExplain::Error { code, message, offset },
        PrepareResult::Unsupported(why) => CExplain::Unsupported(why),
    }
}

/// SELECT decisions made by C's compiler with the schema cache assumed unloaded.
/// A false `reads_schema` proves this prepare does not need a schema load even
/// after RESET. A returned program also describes execution's Btree use.
pub(crate) struct SelectSchemaUse {
    pub reads_schema: bool,
    pub btree_mask: Option<u32>,
    pub is_reader: Option<bool>,
    pub var_rep: Vec<u8>,
    /// The result of C's prepare of the statement, when the decisions above come from it (the
    /// statement is prepared once: the program is the statement's).
    pub prepared: std::cell::RefCell<Option<PrepareResult>>,
    /// Byte offset where C's parser stopped (`pzTail`).
    pub tail_ofs: usize,
    /// C's `sqlite3Init()` ran in that prepare.
    pub schema_loaded: bool,
    /// What the VFS answered to the PRAGMA's file control in that prepare.
    pub file_control: Option<String>,
    /// The statement was prepared by [`select_prepare`] (not by a probe).
    pub prepared_first: bool,
}

/// C's prepare of a plain SELECT, the first thing a prepare does (sqlite3Prepare ->
/// sqlite3RunParser, prepare.c:741-840): the schema is read where `sqlite3ReadSchema()` is
/// called (`reads_schema`), the program and its Btree use are the statement's.
pub(crate) fn select_prepare(
    inner: &mut ConnectionInner, sql: &str, bound: Option<&[Value]>, file_control: bool,
) -> SelectSchemaUse {
    C_FILE_CONTROL_ANSWER.with(|c| c.borrow_mut().take());
    C_FILE_CONTROL.with(|c| c.set(file_control));
    let (result, tail_ofs, schema_loaded, reads_schema) = c_prepare_read(inner, sql, bound);
    C_FILE_CONTROL.with(|c| c.set(false));
    let file_control = C_FILE_CONTROL_ANSWER.with(|c| c.borrow_mut().take());
    let mut usage = prepared_use(result, tail_ofs, reads_schema, schema_loaded);
    usage.file_control = file_control;
    usage
}

/// The decisions of C's prepare `result`, which stays in the value as the statement's program.
pub(crate) fn prepared_use(result: PrepareResult, tail_ofs: usize, reads_schema: bool, schema_loaded: bool) -> SelectSchemaUse {
    let (btree_mask, is_reader, var_rep) = match &result {
        PrepareResult::Program(p) => (Some(p.btree_mask), Some(p.b_is_reader), p.var_rep.clone()),
        _ => (None, None, Vec::new()),
    };
    SelectSchemaUse {
        reads_schema, btree_mask, is_reader, var_rep, prepared: std::cell::RefCell::new(Some(result)), tail_ofs, schema_loaded,
        file_control: None, prepared_first: true,
    }
}

/// `sqlite3_prepare()` of a statement that a running statement runs on the same connection
/// (`OP_SqlExec` -> `sqlite3_exec()`): the statement at the start of `sql`, and the offset of
/// the rest. `no_auth`: P1 & 0x0001 (no authorizer); `analysis_limit`: P1 & 0x0002.
/// The connection state C's generator reads when [`prepare_nested`] codes a module statement,
/// as one number: a program kept for the same SQL text (C: a statement the module prepared
/// once and keeps) is the one the generator would code again while the number is unchanged.
/// C prepares such a statement again when it expires (sqlite3ExpirePreparedStatements: flag
/// pragmas, function and collation changes) or the schema changes (SQLITE_SCHEMA).
/// A cheap word-at-a-time hasher for [`nested_prepare_key`] (the key is compared, not stored
/// as a secret; SipHash costs more than the rest of the lookup).
struct KeyHasher(u64);

impl std::hash::Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut w = [0u8; 8];
            w[..chunk.len()].copy_from_slice(chunk);
            self.write_u64(u64::from_le_bytes(w));
        }
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x517C_C1B7_2722_0A95);
    }
    fn write_u8(&mut self, n: u8) {
        self.write_u64(u64::from(n));
    }
    fn write_u32(&mut self, n: u32) {
        self.write_u64(u64::from(n));
    }
    fn write_i32(&mut self, n: i32) {
        self.write_u64(n as u32 as u64);
    }
    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
}

pub(crate) fn nested_prepare_key(
    st: &DbState<'_>,
    functions: &FunctionRegistry,
    _collations: &CollationRegistry,
    schema_generation: u64,
) -> u64 {
    use std::hash::{Hash, Hasher};
    // (what `make_db_from` copies into `Db` and the generator reads, hashed where it is kept:
    // a module statement is looked up once per call, the key must not build a `Db`)
    let ds = st.db_set;
    let mut h = KeyHasher(0);
    schema_generation.hash(&mut h);
    module_prep_flags().hash(&mut h);
    prep_flags().hash(&mut h);
    ds.c_expire_seq().hash(&mut h);
    functions.function_generation().hash(&mut h);
    functions.test_internal_functions.hash(&mut h);
    (st.opt_mask, st.err_byte_offset, st.auto_commit, st.n_sql_exec, st.length_limit).hash(&mut h);
    (st.encoding as u8, st.foreign_keys, st.recursive_triggers, st.count_changes, st.legacy_alter_table).hash(&mut h);
    (st.has_authorizer, st.has_preupdate).hash(&mut h);
    ds.imposter.map(|(db_id, on, tnum)| (db_id.index(), tnum, on)).hash(&mut h);
    (ds.dqs_dml(), ds.dqs_ddl(), ds.c_flags_toggled(), ds.trusted_schema(), ds.legacy_file_format()).hash(&mut h);
    (ds.writable_schema_flag(), ds.cell_size_check(), ds.cache_spill, ds.enable_view()).hash(&mut h);
    (ds.enable_trigger(), ds.defensive(), ds.column_limit(), ds.expr_depth_limit()).hash(&mut h);
    (ds.function_arg_limit(), ds.trigger_depth_limit(), ds.trigger_steps_limit()).hash(&mut h);
    (ds.analysis_limit(), ds.worker_threads_limit, ds.c_case_sensitive_like(), ds.c_prepare_unloaded()).hash(&mut h);
    ds.c_encoding_fixed().hash(&mut h);
    ds.vacuum.hash(&mut h);
    ds.c_limits.hash(&mut h);
    let ahead = ds.c_cookie_ahead();
    for (i, s) in ds.slots().iter().enumerate() {
        s.name.hash(&mut h);
        (
            s.btree.is_some(),
            s.btree.as_ref().is_some_and(|bt| bt.holds_mutex() && bt.pager().is_readonly()),
            s.schema.schema_cookie as i32 + i32::from(ahead == Some(i)),
            s.c_generation,
            s.btree.as_ref().map_or(4, |bt| {
                if bt.holds_mutex() {
                    (bt.pager().header().schema_format as u8).max(1)
                } else {
                    4
                }
            }),
            s.c_loaded,
        )
            .hash(&mut h);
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
    let host = CgenHost {
        bindings: PrepareBindings::Unbound,
        src: Source::Refs { authorizer: st.authorizer, progress: st.progress, functions, collations, db_set: st.db_set },
        busy_timeout: None,
        wal_autocheckpoint: 0,
        default_locking_mode: 0,
        explain_file_control: false,
        schema_loaded: std::cell::Cell::new(false),
        schema_read: std::cell::Cell::new(false),
        callback_ran: std::cell::Cell::new(false),
        suppress_vtab_callbacks: false,
        vtab_misses: None,
        vtabs: std::cell::RefCell::new(Vec::new()),
        imposters: std::cell::OnceCell::new(),
        coll_entries: std::cell::RefCell::new(Vec::new()),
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
    // (a nested prepare has a Parse of its own: its checkSchema is not the outer statement's)
    let pending_check = sqliters_codegen::take_check_schema();
    let r = sqliters_codegen::prepare_tail(db, sql);
    let _ = sqliters_codegen::take_check_schema();
    sqliters_codegen::set_check_schema(pending_check);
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
    let host = CgenHost {
        bindings: PrepareBindings::Unbound,
        src: Source::Refs { authorizer: st.authorizer, progress: st.progress, functions, collations, db_set: st.db_set },
        busy_timeout: None,
        wal_autocheckpoint: 0,
        default_locking_mode: 0,
        explain_file_control: false,
        schema_loaded: std::cell::Cell::new(false),
        schema_read: std::cell::Cell::new(false),
        callback_ran: std::cell::Cell::new(false),
        suppress_vtab_callbacks: false,
        vtab_misses: Some(vtab_misses),
        vtabs: std::cell::RefCell::new(Vec::new()),
        imposters: std::cell::OnceCell::new(),
        coll_entries: std::cell::RefCell::new(Vec::new()),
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
                Value::Text(_) | Value::RawText(_) => 3,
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
        alter_cons::sqlite_drop_constraint(argv, deferred_fk_pending, usize::try_from(db.a_limit[sqliters_codegen::consts::SQLITE_LIMIT_LENGTH as usize]).unwrap_or(0))
    } else if name.eq_ignore_ascii_case("sqlite_add_constraint") {
        alter_cons::sqlite_add_constraint(argv, usize::try_from(db.a_limit[sqliters_codegen::consts::SQLITE_LIMIT_LENGTH as usize]).unwrap_or(0))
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
    let host = CgenHost {
        bindings: PrepareBindings::Unbound,
        src: Source::Refs { authorizer: st.authorizer, progress: st.progress, functions, collations, db_set: st.db_set },
        busy_timeout: None,
        wal_autocheckpoint: 0,
        default_locking_mode: 0,
        explain_file_control: false,
        schema_loaded: std::cell::Cell::new(false),
        schema_read: std::cell::Cell::new(false),
        callback_ran: std::cell::Cell::new(false),
        suppress_vtab_callbacks: true,
        vtab_misses: None,
        vtabs: std::cell::RefCell::new(Vec::new()),
        imposters: std::cell::OnceCell::new(),
        coll_entries: std::cell::RefCell::new(Vec::new()),
    };
    let mut db = make_db_from(st, &host);
    db.x_auth = false;
    let saved_rowest = take_c_rowest_clamped();
    let r = sqliters_codegen::build_tab::sqlite3_init_check(db, i_db, rows, m_init_flags, mx_page);
    C_ROWEST.with(|c| *c.borrow_mut() = saved_rowest);
    r
}

/// `sqlite3InitCallback()`, `sqlite3UnlinkAndDelete*()`, `sqlite3AnalysisLoad()` or
/// `sqlite3RootPageMoved()` of the running statement `ctx` on C's loaded schema of database
/// `i_db` ([`sqliters_codegen::build_tab::apply_schema_event`]). When there are no kept objects
/// to change but C's schema of the database is loaded (a generator run holds them), the schema
/// is dropped so that the next prepare reads the change from the schema table.
pub(crate) fn c_apply_schema_event(
    ctx: &mut crate::exec_ctx::ExecContext<'_>,
    i_db: usize,
    ev: sqliters_codegen::sqliteint::SchemaEvent,
) {
    let applied = {
        let ctx: &crate::exec_ctx::ExecContext<'_> = ctx;
        let host = CgenHost {
            bindings: PrepareBindings::Unbound,
            src: Source::Refs {
                authorizer: Some(&ctx.inner.authorizer),
                progress: Some(&ctx.inner.progress),
                functions: crate::exec_ctx::ctx_functions!(ctx),
                collations: &ctx.inner.collations,
                db_set: &ctx.inner.db_set,
            },
            busy_timeout: None,
            wal_autocheckpoint: 0,
            default_locking_mode: 0,
            explain_file_control: false,
            schema_loaded: std::cell::Cell::new(false),
            schema_read: std::cell::Cell::new(false),
        callback_ran: std::cell::Cell::new(false),
            suppress_vtab_callbacks: false,
            vtab_misses: None,
            vtabs: std::cell::RefCell::new(Vec::new()),
            imposters: std::cell::OnceCell::new(),
        coll_entries: std::cell::RefCell::new(Vec::new()),
        };
        let mut db = make_db_from(&DbState::of_ctx(ctx), &host);
        db.x_auth = false;
        let saved_rowest = take_c_rowest_clamped();
        let applied = sqliters_codegen::build_tab::apply_schema_event(db, i_db, ev);
        C_ROWEST.with(|c| *c.borrow_mut() = saved_rowest);
        applied
    };
    if !applied && let Some(slot) = ctx.inner.db_set.slot_mut(sqliters_types::DatabaseId(i_db)) && slot.c_loaded {
        slot.note_c_schema_reset();
    }
}

/// The connection a prepare runs on: read only, or owned (`&mut`) so that the callbacks of the
/// prepare can be lent it.
enum PrepInner<'x> {
    Lent(&'x mut ConnectionInner),
}

/// Prepares a module's validation query (`sqlite3_prepare_v3` + `sqlite3_finalize`, e.g.
/// `fts3ContentColumns` `5f02040` / `fts5VocabOpenMethod` `7e4e637` / `rtreeInit` `b44d57e`)
/// with `Source::Lent` so missing virtual tables connect and `xBestIndex` callbacks run on the
/// connection, while mirroring `prepare_nested` (`db.n_vdbe_exec = 1`, `db.x_auth = false`,
/// preserved outer `check_schema` and pragma-effect state).
pub(crate) fn c_prepare_module_check(inner: &mut ConnectionInner, sql: &str) -> PrepareResult {
    let effects = take_c_pragma_effects();
    let temp = take_c_temp_opened();
    let rowest = take_c_rowest_clamped();
    let quiet = C_QUIET.with(|c| c.replace(true));
    let pending_check = sqliters_codegen::take_check_schema();
    let r = c_generator_scope(inner, |mut db| {
        db.n_vdbe_exec = 1;
        db.x_auth = false;
        db.schema_not_loaded = false;
        sqliters_codegen::prepare_tail(db, sql).0
    });
    let _ = sqliters_codegen::take_check_schema();
    sqliters_codegen::set_check_schema(pending_check);
    C_QUIET.with(|c| c.set(quiet));
    C_PRAGMA_EFFECTS.with(|c| *c.borrow_mut() = effects);
    C_TEMP_OPENED.with(|c| c.set(temp));
    C_ROWEST.with(|c| *c.borrow_mut() = rowest);
    r
}

fn c_prepare_impl(
    inner: PrepInner<'_>,
    sql: &str,
    bindings: PrepareBindings<'_>,
    suppress_vtab_callbacks: bool,
) -> (PrepareResult, usize, bool, bool) {
    #[cfg(feature = "test-diagnostics")]
    sqliters_types::test_diagnostics::new_codegen_log_pass();
    let interrupted = matches!(&inner, PrepInner::Lent(i) if i.shared_weak.upgrade().is_some_and(|shared| i.default_interrupt_pending(&shared)));
    let use_auth = true;
    let (busy_timeout, wal_autocheckpoint, default_locking_mode) = {
        let i: &ConnectionInner = match &inner {
            PrepInner::Lent(i) => i,
        };
        (
            match i.busy_policy { crate::busy::BusyPolicy::TimeoutMs(ms, _) => i32::try_from(ms).ok().map(i64::from), _ => Some(0) },
            i.wal_autocheckpoint_threshold,
            i64::from(i.default_locking_mode == sqliters_pager::LockingMode::Exclusive),
        )
    };
    let (src, read_only) = match inner {
        PrepInner::Lent(inner) => (Source::Lent { inner: std::cell::RefCell::new(inner), use_auth }, None),
    };
    let host = CgenHost {
        bindings,
        src,
        busy_timeout,
        wal_autocheckpoint,
        default_locking_mode,
        explain_file_control: (is_explain(sql) && !C_QUIET.with(std::cell::Cell::get))
            || C_FILE_CONTROL.with(std::cell::Cell::get),
        schema_loaded: std::cell::Cell::new(false),
        schema_read: std::cell::Cell::new(false),
        callback_ran: std::cell::Cell::new(false),
        suppress_vtab_callbacks,
        vtab_misses: None,
        vtabs: std::cell::RefCell::new(Vec::new()),
        imposters: std::cell::OnceCell::new(),
        coll_entries: std::cell::RefCell::new(Vec::new()),
    };
    // (the generator's `sqlite3 *db`: read once; the lent connection is not borrowed after)
    let build = || match (&host.src, read_only) {
        (Source::Lent { inner, .. }, _) => make_db(&inner.borrow(), &host),
        (_, Some(inner)) => make_db(inner, &host),
        _ => unreachable!("a read-only prepare names its connection"),
    };
    if schema_dump_on() && !C_QUIET.with(std::cell::Cell::get) && sql.contains("/*#schemadump*/") {
        // Verification aid: the schema objects as the generator loads them, on stderr.
        for l in sqliters_codegen::schema_dump(build()) {
            eprintln!("sd: {l}");
        }
    }
    let mut db = build();
    if interrupted {
        db.schema_not_loaded = host.db_set().c_any_schema_unloaded();
    }
    if where_dump_on() && !C_QUIET.with(std::cell::Cell::get) {
        // Verification aid: the planner's term / loop / path dump on stderr, before the
        // `cg:` trace line of the statement.
        let (r, tail, dump) = sqliters_codegen::prepare_with_where_dump(db, sql);
        for l in dump {
            eprintln!("wd: {l}");
        }
        return (r, tail, host.schema_loaded.get(), host.schema_read.get());
    }
    // prepare.c:772-795: another connection's write lock on the schema table of a shared
    // cache (READ_UNCOMMITTED does not override it)
    for slot in host.db_set().slots() {
        if let Some(bt) = slot.btree.as_ref()
            && let Err(e) = bt.schema_locked()
        {
            let r = PrepareResult::Error {
                code: e.extended_code,
                message: format!("database schema is locked: {}", slot.name),
                offset: -1,
            };
            return (r, 0, host.schema_loaded.get(), host.schema_read.get());
        }
    }
    if sqliters_types::debug_enabled()
        && (host.db_set().c_flags_toggled() & sqliters_codegen::consts::SQLITE_ParserTrace) != 0
    {
        println!("Parser: {sql}");
    }
    let (mut r, tail) = match current_raw_sql_bytes_for(sql) {
        Some(raw) => sqliters_codegen::prepare_tail_bytes(db, &raw),
        None => sqliters_codegen::prepare_tail(db, sql),
    };
    // prepare.c:104 "db->mDbFlags |= DBFLAG_EncodingFixed", the first thing the callback of the
    // first schema row does, a load that fails later included (a read-only prepare reports
    // nothing: the real prepare of the statement runs the load again)
    if host.callback_ran.get()
        && let Source::Lent { inner, .. } = &host.src
    {
        inner.borrow_mut().db_set.c_set_encoding_fixed();
    }
    // (a panicking authorizer: the prepare fails with the panic, not "authorizer malfunction")
    if let Some(e) = host.authorizer_panic() {
        r = PrepareResult::Error { code: e.extended_code, message: e.message, offset: -1 };
    }
    (r, tail, host.schema_loaded.get(), host.schema_read.get())
}


thread_local! {
    /// Raw SQL bytes for the current `prepare_bytes` call when the SQL contains invalid UTF-8.
    /// `sql` passed alongside it is the 1:1 byte-aligned UTF-8 mirror (`align_utf8_bytes`).
    static RAW_SQL_BYTES: std::cell::RefCell<Option<Vec<u8>>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn with_raw_sql_bytes<R>(raw: &[u8], f: impl FnOnce() -> R) -> R {
    struct Reset(Option<Vec<u8>>);
    impl Drop for Reset {
        fn drop(&mut self) {
            RAW_SQL_BYTES.with(|cell| *cell.borrow_mut() = self.0.take());
        }
    }
    let prev = RAW_SQL_BYTES.with(|cell| cell.borrow_mut().replace(raw.to_vec()));
    let _reset = Reset(prev);
    f()
}

pub(crate) fn current_raw_sql_bytes_for(sql: &str) -> Option<Vec<u8>> {
    RAW_SQL_BYTES.with(|cell| {
        let guard = cell.borrow();
        guard.as_ref().filter(|b| b.len() == sql.len()).cloned()
    })
}

/// Runs `f` on the code generator's view of the connection (C's `sqlite3 *db` with its
/// `Parse`-less callers: `sqlite3_blob_open()` builds a `Parse` of its own, vdbeblob.c:156).
/// The connection is lent, so a load the generator does (`sqlite3ReadSchema()`) or the TEMP
/// database it opens (`sqlite3OpenTempDatabase()`) are the connection's own.
pub(crate) fn c_generator_scope<R>(inner: &mut ConnectionInner, f: impl for<'a> FnOnce(Db<'a>) -> R) -> R {
    let (busy_timeout, wal_autocheckpoint, default_locking_mode) = (
        match inner.busy_policy { crate::busy::BusyPolicy::TimeoutMs(ms, _) => i32::try_from(ms).ok().map(i64::from), _ => Some(0) },
        inner.wal_autocheckpoint_threshold,
        i64::from(inner.default_locking_mode == sqliters_pager::LockingMode::Exclusive),
    );
    let host = CgenHost {
        bindings: PrepareBindings::Unbound,
        src: Source::Lent { inner: std::cell::RefCell::new(inner), use_auth: false },
        busy_timeout,
        wal_autocheckpoint,
        default_locking_mode,
        explain_file_control: false,
        schema_loaded: std::cell::Cell::new(false),
        schema_read: std::cell::Cell::new(false),
        callback_ran: std::cell::Cell::new(false),
        suppress_vtab_callbacks: false,
        vtab_misses: None,
        vtabs: std::cell::RefCell::new(Vec::new()),
        imposters: std::cell::OnceCell::new(),
        coll_entries: std::cell::RefCell::new(Vec::new()),
    };
    let db = match &host.src {
        Source::Lent { inner, .. } => make_db(&inner.borrow(), &host),
        _ => unreachable!(),
    };
    let r = f(db);
    // prepare.c:104: the first schema row a load read fixes the connection's encoding
    if host.callback_ran.get()
        && let Source::Lent { inner, .. } = &host.src
    {
        inner.borrow_mut().db_set.c_set_encoding_fixed();
    }
    r
}

/// The table, view or virtual table `name` of database `i_db` in the generator's schema
/// objects (`sqlite3FindTable()`, build.c:370), `None` if the database has no such object.
pub(crate) fn c_find_table(
    inner: &mut ConnectionInner, i_db: sqliters_types::DatabaseId, name: &str,
) -> Option<sqliters_codegen::mainapi::SchemaTableInfo> {
    let db_name = inner.db_set.slot(i_db)?.name.clone();
    c_generator_scope(inner, |db| sqliters_codegen::mainapi::sqlite3_find_table_info(db, Some(&db_name), name))
        .filter(|t| t.i_db == i_db.index())
}

/// The program C builds for the PRAGMA `sql` of a nested statement (pragmaVtabFilter prepares
/// "PRAGMA ..." against the connection).
pub(crate) fn prepare_nested_pragma_program(ctx: &crate::exec_ctx::ExecContext<'_>, sql: &str) -> Option<Box<Program>> {
    prepare_nested_pragma_program_with(ctx, sql, false)
}

/// [`prepare_nested_pragma_program`]; `connect_vtabs`: the generator may connect the virtual
/// tables it names (sqlite3ViewGetColumnNames), as the caller has already.
pub(crate) fn prepare_nested_pragma_program_with(
    ctx: &crate::exec_ctx::ExecContext<'_>, sql: &str, connect_vtabs: bool,
) -> Option<Box<Program>> {
    let host = CgenHost {
        bindings: PrepareBindings::Unbound,
        src: Source::Refs {
            authorizer: None,
            progress: Some(&ctx.inner.progress),
            functions: &ctx.inner.functions,
            collations: &ctx.inner.collations,
            db_set: &ctx.inner.db_set,
        },
        busy_timeout: match ctx.inner.busy_policy {
            crate::busy::BusyPolicy::TimeoutMs(ms, _) => i32::try_from(ms).ok().map(i64::from),
            _ => Some(0),
        },
        wal_autocheckpoint: ctx.inner.wal_autocheckpoint_threshold,
        default_locking_mode: i64::from(ctx.inner.default_locking_mode == sqliters_pager::LockingMode::Exclusive),
        explain_file_control: false,
        schema_loaded: std::cell::Cell::new(false),
        schema_read: std::cell::Cell::new(false),
        callback_ran: std::cell::Cell::new(false),
        suppress_vtab_callbacks: !connect_vtabs,
        vtab_misses: None,
        vtabs: std::cell::RefCell::new(Vec::new()),
        imposters: std::cell::OnceCell::new(),
        coll_entries: std::cell::RefCell::new(Vec::new()),
    };
    let mut db = Db::new(&host);
    db.enc = ctx.encoding() as u8;
    db.flags ^= ctx.inner.db_set.c_flags_toggled();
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
        set(&mut db.flags, SQLITE_ForeignKeys, ctx.inner.foreign_keys);
        set(&mut db.flags, SQLITE_RecTriggers, ctx.inner.recursive_triggers);
        set(&mut db.flags, SQLITE_CountRows, ctx.inner.count_changes);
        set(&mut db.flags, SQLITE_LegacyAlter, ctx.inner.legacy_alter_table);
        set(&mut db.flags, SQLITE_TrustedSchema, ctx.inner.db_set.trusted_schema());
        set(&mut db.flags, SQLITE_Defensive, ctx.inner.db_set.defensive());
        set(&mut db.flags, SQLITE_CellSizeCk, ctx.inner.db_set.cell_size_check());
        set(&mut db.flags, SQLITE_CacheSpill, ctx.inner.db_set.cache_spill);
        let ws = ctx.inner.db_set.writable_schema_flag();
        set(&mut db.flags, SQLITE_WriteSchema | SQLITE_NoSchemaError, ws);
    }
    db.auto_commit = !(ctx.inner.explicit_tx || ctx.inner.implicit_savepoint_tx);
    db.n_analysis_limit = ctx.inner.db_set.analysis_limit();
    {
        use sqliters_codegen::consts::{
            SQLITE_EnableTrigger, SQLITE_EnableView, SQLITE_LIMIT_COLUMN,
            SQLITE_LIMIT_EXPR_DEPTH, SQLITE_LIMIT_FUNCTION_ARG, SQLITE_LIMIT_TRIGGER_DEPTH,
            SQLITE_LIMIT_TRIGGER_STEPS, SQLITE_LIMIT_WORKER_THREADS,
        };
        if ctx.inner.db_set.enable_view() { db.flags |= SQLITE_EnableView } else { db.flags &= !SQLITE_EnableView }
        if ctx.inner.db_set.enable_trigger() { db.flags |= SQLITE_EnableTrigger } else { db.flags &= !SQLITE_EnableTrigger }
        let clamp = |n: usize| i32::try_from(n).unwrap_or(i32::MAX);
        db.a_limit[SQLITE_LIMIT_COLUMN as usize] = clamp(ctx.inner.db_set.column_limit());
        db.a_limit[SQLITE_LIMIT_EXPR_DEPTH as usize] = clamp(ctx.inner.db_set.expr_depth_limit());
        db.a_limit[SQLITE_LIMIT_FUNCTION_ARG as usize] = clamp(ctx.inner.db_set.function_arg_limit());
        db.a_limit[SQLITE_LIMIT_TRIGGER_DEPTH as usize] = clamp(ctx.inner.db_set.trigger_depth_limit());
        db.a_limit[SQLITE_LIMIT_TRIGGER_STEPS as usize] = clamp(ctx.inner.db_set.trigger_steps_limit());
        db.a_limit[SQLITE_LIMIT_WORKER_THREADS as usize] = ctx.inner.db_set.worker_threads_limit;
        fill_c_limits(&mut db, &ctx.inner.db_set, ctx.inner.runtime.effective_length_limit());
    }
    db.x_auth = ctx.inner.authorizer.is_some();
    db.x_preupdate_callback = ctx.inner.mutation_pipeline.has_preupdate_hook();
    db.case_sensitive_like = ctx.inner.db_set.c_case_sensitive_like();
    db.encoding_fixed = ctx.inner.db_set.c_encoding_fixed();
    db.n_vdbe_active = ctx.inner.activity.leases.len() as u32;
    db.a_db = database_infos(&ctx.inner.db_set);
    let pending_check = sqliters_codegen::take_check_schema();
    let result = sqliters_codegen::prepare(db, sql);
    let _ = sqliters_codegen::take_check_schema();
    sqliters_codegen::set_check_schema(pending_check);
    // (a nested prepare leaves no PRAGMA effect behind)
    let _ = take_c_pragma_effects();
    match result {
        PrepareResult::Program(program) => Some(program),
        _ => None,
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
    /// `db->xPreUpdateCallback!=0`
    pub has_preupdate: bool,
    /// `db->xAuth` itself
    pub authorizer: Option<&'s crate::driver::AuthorizerSlot>,
    pub length_limit: i32,
    /// `db->nSqlExec`
    pub n_sql_exec: u8,
    /// `db->nVdbeActive`
    pub n_vdbe_active: u32,
    /// `db->xProgress`, `db->nProgressOps`
    pub progress: Option<&'s crate::execution_context::ProgressTracker>,
    /// Phase 8 opt-in `x-*` runtime flags (`sqliters_types::xflags`).
    pub x_flags: u32,
    #[cfg(feature = "x-resource-governor")]
    pub x_max_vm_steps: u64,
    #[cfg(feature = "x-resource-governor")]
    pub x_query_timeout_ms: u64,
    #[cfg(feature = "x-resource-governor")]
    pub x_max_result_rows: u64,
    #[cfg(feature = "x-reader-timeout")]
    pub x_reader_timeout_ms: u64,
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
            has_preupdate: inner.has_preupdate_or_cdc(),
            authorizer: Some(&inner.authorizer),
            length_limit: inner.runtime.effective_length_limit(),
            n_sql_exec: 0,
            n_vdbe_active: inner.activity.leases.len() as u32,
            progress: Some(&inner.progress),
            x_flags: inner.x_flags,
            #[cfg(feature = "x-resource-governor")]
            x_max_vm_steps: inner.query_limits.and_then(|l| l.max_vm_steps).unwrap_or(0),
            #[cfg(feature = "x-resource-governor")]
            x_query_timeout_ms: inner
                .query_limits
                .and_then(|l| l.max_elapsed)
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            #[cfg(feature = "x-resource-governor")]
            x_max_result_rows: inner.query_limits.and_then(|l| l.max_result_rows).unwrap_or(0),
            #[cfg(feature = "x-reader-timeout")]
            x_reader_timeout_ms: inner
                .reader_timeout
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        }
    }

    pub(crate) fn of_ctx(ctx: &'s crate::exec_ctx::ExecContext<'_>) -> Self {
        DbState {
            db_set: &ctx.inner.db_set,
            opt_mask: 0,
            err_byte_offset: -1,
            auto_commit: !(ctx.inner.explicit_tx || ctx.inner.implicit_savepoint_tx),
            encoding: ctx.encoding(),
            foreign_keys: ctx.inner.foreign_keys,
            recursive_triggers: ctx.inner.recursive_triggers,
            count_changes: ctx.inner.count_changes,
            legacy_alter_table: ctx.inner.legacy_alter_table,
            has_authorizer: ctx.inner.authorizer.is_some(),
            has_preupdate: ctx.inner.has_preupdate_or_cdc(),
            authorizer: Some(&ctx.inner.authorizer),
            length_limit: ctx.inner.runtime.effective_length_limit(),
            n_sql_exec: ctx.stmt_tx.n_sql_exec,
            n_vdbe_active: ctx.inner.activity.leases.len() as u32,
            progress: Some(&ctx.inner.progress),
            x_flags: ctx.inner.x_flags,
            #[cfg(feature = "x-resource-governor")]
            x_max_vm_steps: ctx.inner.query_limits.and_then(|l| l.max_vm_steps).unwrap_or(0),
            #[cfg(feature = "x-resource-governor")]
            x_query_timeout_ms: ctx
                .inner
                .query_limits
                .and_then(|l| l.max_elapsed)
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            #[cfg(feature = "x-resource-governor")]
            x_max_result_rows: ctx
                .inner
                .query_limits
                .and_then(|l| l.max_result_rows)
                .unwrap_or(0),
            #[cfg(feature = "x-reader-timeout")]
            x_reader_timeout_ms: ctx
                .inner
                .reader_timeout
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        }
    }
}

fn make_db<'a>(inner: &ConnectionInner, host: &'a CgenHost<'_>) -> Db<'a> {
    make_db_from(&DbState::of_inner(inner), host)
}

fn make_db_from<'a>(st: &DbState<'_>, host: &'a CgenHost<'_>) -> Db<'a> {
    let mut db = Db::new_with_dbs(host, database_infos(st.db_set));
    db.x_flags = st.x_flags;
    #[cfg(feature = "x-resource-governor")]
    {
        db.x_max_vm_steps = st.x_max_vm_steps;
        db.x_query_timeout_ms = st.x_query_timeout_ms;
        db.x_max_result_rows = st.x_max_result_rows;
    }
    #[cfg(feature = "x-reader-timeout")]
    {
        db.x_reader_timeout_ms = st.x_reader_timeout_ms;
    }
    db.prep_flags = prep_flags();
    if host.functions().test_internal_functions {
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
    // This flag also has a db_config API: the core holds its absolute value.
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
    // sqlite3_limit(): the limits the core keeps per connection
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
    // sqlite3RunVacuum: the flags, mDbFlags and init.iDb of its nested statements
    if let Some(v) = st.db_set.vacuum {
        db.flags |= v.flags_set;
        db.flags &= !v.flags_clear;
        db.m_db_flags |= v.m_db_flags;
        db.init_i_db = v.init_i_db;
    }
    db.x_auth = st.has_authorizer;
    db.x_preupdate_callback = st.has_preupdate;
    db.n_analysis_limit = st.db_set.analysis_limit();
    db.a_limit[sqliters_codegen::consts::SQLITE_LIMIT_WORKER_THREADS as usize] = st.db_set.worker_threads_limit;
    db.case_sensitive_like = st.db_set.c_case_sensitive_like();
    db.schema_not_loaded = st.db_set.c_prepare_unloaded();
    db.encoding_fixed = st.db_set.c_encoding_fixed();
    db.n_vdbe_active = st.n_vdbe_active;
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
            // btree.c:2634, 2684-2691 (`sqlite3BtreeOpen`):
            // `if( isTempDb==0 && (isMemdb==0 || (vfsFlags&SQLITE_OPEN_URI)!=0) )`
            // marks `p->sharable = 1` for shared-cache handles, and also in `SQLITE_DEBUG` builds.
            sharable: s.btree.as_ref().is_some_and(|bt| {
                bt.sharable()
                    || (sqliters_types::debug_enabled()
                        && i != 1
                        && !matches!(bt.pager().db_kind(), sqliters_types::DatabaseKind::PrivateTemporary)
                        && (!matches!(bt.pager().db_kind(), sqliters_types::DatabaseKind::Memory)
                            || s.opened_with_uri))
            }),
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
    /// The generator does not support the statement yet (the text names the first missing
    /// piece): the statement fails with "not ported: EXPLAIN ...".
    Unsupported(&'static str),
}

/// `EXPLAIN <stmt>`: C's program, C's compile error, or "not supported yet".
pub(crate) fn c_explain(inner: &mut ConnectionInner, sql: &str) -> CExplain {
    c_explain_tail(inner, sql).0
}

/// [`c_explain`], also returning the byte offset of the first character past the statement.
/// The third value: C's `sqlite3Init()` loaded the schemas during this prepare.
pub(crate) fn c_explain_tail(inner: &mut ConnectionInner, sql: &str) -> (CExplain, usize, bool) {
    let (r, tail, loaded) = c_prepare(inner, sql);
    (explain_of_result(r, sql), tail, loaded)
}

/// The outcome of C's prepare of an `EXPLAIN` statement as [`CExplain`].
pub(crate) fn explain_of_result(r: PrepareResult, sql: &str) -> CExplain {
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
        PrepareResult::Unsupported(why) => CExplain::Unsupported(why),
    };
    r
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
        SQLITE_LIMIT_PARSER_DEPTH, SQLITE_LIMIT_RECURSION, SQLITE_LIMIT_SCHEMA, SQLITE_LIMIT_SQL_LENGTH,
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
    db.a_limit[SQLITE_LIMIT_RECURSION as usize] = db_set.recursion.limit();
}

