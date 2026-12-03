#![forbid(unsafe_code)]

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

use sqliters_syntax::ConflictAction;
use sqliters_types::{
    AggregateStepId, Collation, CustomCollation, DatabaseId, ErrorCode, ExecutionServices,
    FunctionFlags, KeySortOrder, Result, RowMutationOp, RuntimeValue, SqliteError, TextEncoding,
    Value, enforce_result_subtype_contract, extended,
};
use sqliters_vdbe::functions::is_datetime_current_value;
use sqliters_vdbe::{
    AggregateAccumulator, AggregateKind, VmRuntimeContext, eval_scalar_function_rt_with_strict,
    validate_function_call,
};

pub use sqliters_types::error::{catch_callback_panic, panic_payload_message};

/// Invokes an infallible user callback inside `std::panic::catch_unwind`, converting any panic
/// into `Err(SqliteError::new(ErrorCode::Error, ...))`.
#[inline]
pub fn catch_infallible_callback_panic<T, F>(label: &str, f: F) -> Result<T>
where
    F: FnOnce() -> T,
{
    catch_callback_panic(label, || Ok(f()))
}

/// Thread-safe callback type for registered scalar SQL functions.
pub type ScalarFunctionCallback =
    Arc<dyn Fn(&[RuntimeValue]) -> Result<RuntimeValue> + Send + Sync>;

pub(crate) type ScopedScalarCallback = Arc<
    dyn Fn(&[RuntimeValue], Option<&mut dyn crate::ScopedScalarSql>) -> Result<RuntimeValue>
        + Send
        + Sync,
>;

pub(crate) type ScalarAuxiliaryCallback =
    fn(&[RuntimeValue], &mut sqliters_vdbe::function_aux::FunctionAuxData<'_>) -> Result<RuntimeValue>;

/// Per-instance stateful accumulator trait for registered aggregate and window SQL functions
/// (`xStep`, `xFinal`, optional `xValue`, and optional `xInverse` in `sqlite/src/vdbeapi.c`).
pub trait WindowAggregateInstance: Send {
    /// Feeds one row of arguments into this accumulator (`xStep`).
    fn step(&mut self, args: &[RuntimeValue]) -> Result<()>;

    /// Reads the current window value without consuming accumulator state (`xValue`).
    fn value(&self) -> Result<RuntimeValue> {
        Err(SqliteError::misuse("aggregate does not implement xValue"))
    }

    /// Removes a departing window-frame row from this accumulator (`xInverse`).
    fn inverse(&mut self, _args: &[RuntimeValue]) -> Result<()> {
        Err(SqliteError::misuse("aggregate does not implement xInverse"))
    }

    /// Finalizes and consumes this accumulator (`xFinal`).
    fn finalize(&mut self) -> Result<RuntimeValue>;
}

/// Thread-safe factory producing fresh [`WindowAggregateInstance`] states.
pub type WindowAggregateFactory = Arc<dyn Fn() -> Box<dyn WindowAggregateInstance> + Send + Sync>;

/// Metadata and factory for a registered aggregate or window SQL function (`sqlite3_create_window_function`).
#[derive(Clone)]
pub struct WindowFunctionDef {
    /// Original registration name (used in diagnostic messages such as `SQLITE_STRICT_SUBTYPE`).
    pub name: String,
    /// Exact argument count (`Some(n)`), or `None` for variadic (`nArg = -1` in SQLite).
    pub arity: Option<usize>,
    /// Function property flags (`DETERMINISTIC`, `SUBTYPE`, `RESULT_SUBTYPE`, etc.).
    pub flags: FunctionFlags,
    /// True if `xValue` is provided (permitted in `OVER (...)` window invocations).
    pub supports_window: bool,
    /// True if `xInverse` is provided (supports O(1) sliding window frames).
    pub supports_inverse: bool,
    /// Factory creating fresh accumulator state per group/partition.
    pub factory: WindowAggregateFactory,
}

impl std::fmt::Debug for WindowFunctionDef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowFunctionDef")
            .field("name", &self.name)
            .field("arity", &self.arity)
            .field("flags", &self.flags)
            .field("supports_window", &self.supports_window)
            .field("supports_inverse", &self.supports_inverse)
            .finish()
    }
}

/// Metadata and implementation for a registered scalar SQL function.
#[derive(Clone)]
pub struct ScalarFunctionDef {
    /// Original registration name (used in diagnostic messages such as `SQLITE_STRICT_SUBTYPE`).
    pub name: String,
    /// Exact argument count (`Some(n)`), or `None` for variadic (`nArg = -1` in SQLite).
    pub arity: Option<usize>,
    /// Function property flags (`DETERMINISTIC`, `SUBTYPE`, `RESULT_SUBTYPE`, etc.).
    pub flags: FunctionFlags,
    /// Scalar callback implementation.
    pub callback: ScalarFunctionCallback,
}

impl std::fmt::Debug for ScalarFunctionDef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScalarFunctionDef")
            .field("name", &self.name)
            .field("arity", &self.arity)
            .field("flags", &self.flags)
            .finish()
    }
}

#[inline]
fn with_ascii_upper_key<R>(name: &str, f: impl for<'k> FnOnce(&'k str) -> R) -> R {
    let bytes = name.as_bytes();
    if bytes.iter().all(|b| !b.is_ascii_lowercase()) {
        return f(name);
    }
    if bytes.len() <= 64 {
        let mut buf = [0u8; 64];
        for (dst, &src) in buf[..bytes.len()].iter_mut().zip(bytes) {
            *dst = src.to_ascii_uppercase();
        }
        let s = std::str::from_utf8(&buf[..bytes.len()]).unwrap_or(name);
        return f(s);
    }
    let owned = name.to_ascii_uppercase();
    f(&owned)
}

#[derive(Clone)]
struct RegisteredScalar {
    definition: ScalarFunctionDef,
    // Invocation can preserve a copied value's subtype independently of planner metadata.
    runtime_flags: FunctionFlags,
    auxiliary_callback: Option<ScalarAuxiliaryCallback>,
    scoped_callback: Option<ScopedScalarCallback>,
    introduced_at: u64,
}

impl std::fmt::Debug for RegisteredScalar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisteredScalar")
            .field("definition", &self.definition)
            .field("introduced_at", &self.introduced_at)
            .finish_non_exhaustive()
    }
}

pub(crate) struct ScopedScalarInvocation {
    name: String,
    flags: FunctionFlags,
    callback: ScopedScalarCallback,
}

impl ScopedScalarInvocation {
    pub(crate) fn call(
        self,
        args: &[RuntimeValue],
        strict_subtype: bool,
        scope: &mut dyn crate::ScopedScalarSql,
    ) -> Result<RuntimeValue> {
        // (a scalar function sees the subtypes of its arguments whatever its flags: SQLITE_SUBTYPE
        // matters only to window functions and ordered aggregates)
        let result = catch_callback_panic(&self.name, || (self.callback)(args, Some(scope)))?;
        enforce_result_subtype_contract(&self.name, self.flags, strict_subtype, result)
    }
}

#[derive(Debug, Clone)]
struct RegisteredAggregate {
    definition: WindowFunctionDef,
    introduced_at: u64,
}

/// Connection-level registry for custom and extension scalar, aggregate, and window SQL functions.
#[derive(Debug, Default, Clone)]
pub struct FunctionRegistry {
    scalars: BTreeMap<String, Vec<RegisteredScalar>>,
    function_generation: u64,
    deleted_scalar_arities: BTreeMap<String, Vec<Option<usize>>>,
    aggregates: BTreeMap<String, Vec<RegisteredAggregate>>,
    c_function_hash: sqliters_codegen::trigger::CHash<()>,
    c_function_arities: BTreeMap<String, Vec<i64>>,
    user_modified: bool,
    c_like_flags: BTreeMap<Option<usize>, u32>,
    c_like_modes: BTreeMap<Option<usize>, bool>,
    pub(crate) test_internal_functions: bool,
    /// Aggregates registered as built-in functions of the build (SQLITE_ENABLE_PERCENTILE):
    /// sqlite3FindFunction consults the built-ins only when no application function of the
    /// name matches, so an application registration of the name replaces them.
    builtin_tier: BTreeSet<String>,
}

impl FunctionRegistry {
    /// Creates an empty function registry.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn uses_test_affinity(&self, name: &str) -> bool {
        self.test_internal_functions && name.eq_ignore_ascii_case("affinity")
            && self.find_scalar(name, 1).is_none() && self.find_aggregate(name, 1).is_none()
    }

    /// Marks the aggregates of `name` as built-ins of the build (see `builtin_tier`).
    pub(crate) fn mark_builtin_tier(&mut self, name: &str) {
        self.builtin_tier.insert(name.to_ascii_uppercase());
    }

    /// Marks built-in extension function registration complete so fast paths can check
    /// [`Self::has_user_functions`] in O(1).
    #[inline]
    pub fn mark_builtin_init_complete(&mut self) {
        self.user_modified = false;
    }

    /// Returns `true` if any user-defined scalar, aggregate, or window function has been
    /// registered or unregistered after built-in extension initialization.
    #[inline]
    pub fn has_user_functions(&self) -> bool {
        self.user_modified
    }

    /// [`Self::register_scalar`] for a callback that is already shared. Not generic: a
    /// registration through it adds no instantiation of `register_scalar` to the binary
    /// (three more of those moved hot code of unrelated workloads — W01 / W08 +3 % cycles
    /// at identical instruction counts; measured in step H7b).
    pub(crate) fn register_scalar_shared(
        &mut self,
        name: &str,
        arity: Option<usize>,
        flags: FunctionFlags,
        callback: ScalarFunctionCallback,
    ) {
        self.register_scalar_with_runtime_flags(name, arity, flags, flags, callback, None);
    }

    pub(crate) fn register_scalar_with_runtime_flags(
        &mut self,
        name: &str,
        arity: Option<usize>,
        flags: FunctionFlags,
        runtime_flags: FunctionFlags,
        callback: ScalarFunctionCallback,
        auxiliary_callback: Option<ScalarAuxiliaryCallback>,
    ) {
        self.user_modified = true;
        let key = name.to_ascii_uppercase();
        let registered_name = if key == "LIKE" { "like".to_owned() } else { name.to_owned() };
        self.note_c_function_definition(&key, arity);
        self.clear_c_like_metadata(&key, arity);
        self.clear_scalar_mask(&key, arity);
        self.remove_aggregate_overload(&key, arity);
        let def = ScalarFunctionDef {
            name: registered_name,
            arity,
            flags,
            callback,
        };
        let overloads = self.scalars.entry(key).or_default();
        if let Some(existing) = overloads.iter_mut().find(|entry| entry.definition.arity == arity) {
            existing.definition = def;
            existing.runtime_flags = runtime_flags;
            existing.auxiliary_callback = auxiliary_callback;
            existing.scoped_callback = None;
        } else {
            self.function_generation += 1;
            let entry = RegisteredScalar {
                definition: def,
                runtime_flags,
                auxiliary_callback,
                scoped_callback: None,
                introduced_at: self.function_generation,
            };
            if entry.definition.name.eq_ignore_ascii_case("like") {
                overloads.insert(0, entry);
            } else {
                overloads.push(entry);
            }
        }
    }

    pub(crate) fn attach_scoped_scalar(
        &mut self,
        name: &str,
        arity: Option<usize>,
        callback: ScopedScalarCallback,
    ) {
        let entry = self.scalars.get_mut(&name.to_ascii_uppercase()).and_then(|overloads| {
            overloads.iter_mut().find(|entry| entry.definition.arity == arity)
        }).expect("scalar was registered");
        entry.scoped_callback = Some(callback);
    }

    pub(crate) fn scoped_scalar(
        &self,
        name: &str,
        argc: usize,
    ) -> Option<ScopedScalarInvocation> {
        if self.masked_scalar_error(name, argc).is_some() {
            return None;
        }
        let entry = self.find_scalar_entry(name, argc)?;
        Some(ScopedScalarInvocation {
            name: entry.definition.name.clone(),
            flags: entry.runtime_flags,
            callback: Arc::clone(entry.scoped_callback.as_ref()?),
        })
    }

    pub(crate) fn has_scoped_scalar(&self, name: &str, argc: usize) -> bool {
        self.find_scalar_entry(name, argc)
            .is_some_and(|entry| entry.scoped_callback.is_some())
    }

    /// Registers or replaces a scalar function (`arity: Some(n)` for fixed arity, `None` for variadic).
    pub fn register_scalar<F>(
        &mut self,
        name: impl Into<String>,
        arity: Option<usize>,
        flags: FunctionFlags,
        callback: F,
    ) where
        F: Fn(&[RuntimeValue]) -> Result<RuntimeValue> + Send + Sync + 'static,
    {
        self.register_scalar_shared(&name.into(), arity, flags, Arc::new(callback));
    }

    pub(crate) fn function_generation(&self) -> u64 {
        self.function_generation
    }

    /// Resolve overloads visible at prepare time. Build a temporary view only when the
    /// registry grew, keeping callback ownership in the connection.
    pub(crate) fn function_registry_at(&self, generation: u64) -> Option<Self> {
        if generation == self.function_generation {
            return None;
        }
        let mut view = self.clone();
        view.scalars.retain(|_, entries| {
            entries.retain(|entry| entry.introduced_at <= generation);
            !entries.is_empty()
        });
        view.aggregates.retain(|_, entries| {
            entries.retain(|entry| entry.introduced_at <= generation);
            !entries.is_empty()
        });
        Some(view)
    }

    /// Removes a registered scalar function overload, returning `true` if one was removed.
    pub fn unregister_scalar(&mut self, name: &str, arity: Option<usize>) -> bool {
        self.user_modified = true;
        let key = name.to_ascii_uppercase();
        self.clear_c_like_metadata(&key, arity);
        let Some(overloads) = self.scalars.get_mut(&key) else {
            return false;
        };
        let before = overloads.len();
        overloads.retain(|entry| entry.definition.arity != arity);
        let removed = overloads.len() != before;
        if overloads.is_empty() {
            self.scalars.remove(&key);
        }
        removed
    }

    /// sqlite3CreateFunc keeps a callback-free FuncDef at the selected UTF-8 arity.
    pub(crate) fn mask_scalar_definition(&mut self, name: &str, arity: Option<usize>) {
        let key = name.to_ascii_uppercase();
        self.note_c_function_definition(&key, arity);
        self.remove_aggregate_overload(&key, arity);
        self.deleted_scalar_arities.entry(key).or_default().push(arity);
    }

    fn remove_aggregate_overload(&mut self, key: &str, arity: Option<usize>) {
        if let Some(overloads) = self.aggregates.get_mut(key) {
            overloads.retain(|entry| entry.definition.arity != arity);
            if overloads.is_empty() {
                self.aggregates.remove(key);
            }
        }
    }

    pub(crate) fn deleted_scalar_arities(&self, name: &str) -> &[Option<usize>] {
        if self.deleted_scalar_arities.is_empty() {
            return &[];
        }
        with_ascii_upper_key(name, |key| self.deleted_scalar_arities.get(key))
            .map_or(&[], Vec::as_slice)
    }

    fn clear_scalar_mask(&mut self, key: &str, arity: Option<usize>) {
        if let Some(deleted) = self.deleted_scalar_arities.get_mut(key) {
            deleted.retain(|entry| *entry != arity);
            if deleted.is_empty() {
                self.deleted_scalar_arities.remove(key);
            }
        }
    }

    pub(crate) fn scalar_mask_matches(&self, name: &str, arity: Option<usize>) -> bool {
        let deleted = self.deleted_scalar_arities(name);
        deleted.contains(&arity)
            || arity.is_some_and(|argc| {
                deleted.contains(&None)
                    && !self.has_scalar_overload(name, arity)
                    && !self.find_aggregate(name, argc).is_some_and(|definition| definition.arity == arity)
            })
    }

    fn masked_scalar_error(&self, name: &str, argc: usize) -> Option<SqliteError> {
        if !self.scalar_mask_matches(name, Some(argc)) {
            return None;
        }
        use sqliters_codegen::builtin_funcs::{BUILTIN_FUNCS, CONNECTION_FUNCS};
        let has_connection_function = CONNECTION_FUNCS.iter().any(|entry| {
            entry.0.eq_ignore_ascii_case(name)
                && !self.deleted_scalar_arities(name).contains(&usize::try_from(entry.1).ok())
        });
        let has_live_name = self.has_scalar_name(name) || self.has_aggregate_name(name)
            || has_connection_function || BUILTIN_FUNCS.iter().any(|entry| entry.0.eq_ignore_ascii_case(name));
        let message = if has_live_name {
            format!("wrong number of arguments to function {name}()")
        } else {
            format!("no such function: {name}")
        };
        Some(SqliteError::new(ErrorCode::Error, message))
    }

    /// Finds a registration by its declared arity, including a variadic declaration.
    pub(crate) fn has_scalar_overload(&self, name: &str, arity: Option<usize>) -> bool {
        with_ascii_upper_key(name, |key| self.scalars.get(key))
            .is_some_and(|overloads| overloads.iter().any(|entry| entry.definition.arity == arity))
    }

    /// Returns `true` if any scalar overload with `name` (ASCII case-insensitive) is registered.
    #[inline]
    pub fn has_scalar_name(&self, name: &str) -> bool {
        if self.scalars.is_empty() {
            return false;
        }
        with_ascii_upper_key(name, |k| self.scalars.contains_key(k))
    }

    /// Finds the best matching registered scalar overload for `(name, argc)` (exact arity preferred
    /// over variadic `None`, matching `sqlite3FindFunction`).
    #[inline]
    pub fn find_scalar(&self, name: &str, argc: usize) -> Option<&ScalarFunctionDef> {
        self.find_scalar_entry(name, argc).map(|entry| &entry.definition)
    }

    #[inline]
    fn find_scalar_entry(&self, name: &str, argc: usize) -> Option<&RegisteredScalar> {
        if self.scalars.is_empty() {
            return None;
        }
        let overloads = with_ascii_upper_key(name, |k| self.scalars.get(k))?;
        overloads
            .iter()
            .find(|entry| entry.definition.arity == Some(argc))
            .or_else(|| overloads.iter().find(|entry| entry.definition.arity.is_none()))
    }

    pub(crate) fn scalar_uses_auxiliary_data(&self, name: &str, argc: usize) -> bool {
        self.find_scalar_entry(name, argc).is_some_and(|entry| entry.auxiliary_callback.is_some())
    }

    /// The (arity, flags) of every scalar function registered under `name` (any arity).
    pub fn scalar_overloads(&self, name: &str) -> Vec<(Option<usize>, FunctionFlags)> {
        with_ascii_upper_key(name, |k| self.scalars.get(k))
            .map(|v| v.iter().map(|entry| (entry.definition.arity, entry.definition.flags)).collect())
            .unwrap_or_default()
    }

    fn clear_c_like_metadata(&mut self, name: &str, arity: Option<usize>) {
        if name.eq_ignore_ascii_case("like") {
            self.c_like_flags.remove(&arity);
            self.c_like_modes.remove(&arity);
            if let Some(v) = self.aggregates.get_mut("LIKE") { v.retain(|entry| entry.definition.arity != arity); }
        }
    }

    pub(crate) fn c_like_flags(&self, name: &str, arity: Option<usize>) -> Option<u32> {
        name.eq_ignore_ascii_case("like").then(|| self.c_like_flags.get(&arity).copied()).flatten()
    }

    /// func.c:2363–2384. Returns whether sqlite3CreateFunc expires statements.
    pub(crate) fn register_c_like(&mut self, arity: usize, case_sensitive: bool, active: bool) -> bool {
        use sqliters_codegen::consts::{SQLITE_FUNC_CASE, SQLITE_FUNC_LIKE, SQLITE_FUNC_UNSAFE};
        let scalar = self.find_scalar("like", arity).map(|f| f.arity);
        let aggregate = self.find_aggregate("like", arity).map(|f| f.arity);
        let current = if scalar == Some(Some(arity)) || aggregate == Some(Some(arity)) {
            Some(Some(arity))
        } else { scalar.or(aggregate) };
        let exact = current.is_none_or(|n| n == Some(arity));
        let added_flags = SQLITE_FUNC_LIKE | if case_sensitive { SQLITE_FUNC_CASE } else { 0 };
        if active && exact {
            if let Some(def) = self.scalars.get_mut("LIKE")
                .and_then(|v| v.iter_mut().map(|entry| &mut entry.definition).find(|f| f.arity == Some(arity)))
            {
                let flags = self.c_like_flags.get(&Some(arity)).copied()
                    .unwrap_or_else(|| crate::cgen::func_flags(def.flags));
                self.c_like_flags.insert(Some(arity), (flags | added_flags) & !SQLITE_FUNC_UNSAFE);
                def.flags = def.flags | FunctionFlags::INNOCUOUS;
            } else if let Some(def) = self.aggregates.get_mut("LIKE")
                .and_then(|v| v.iter_mut().map(|entry| &mut entry.definition).find(|f| f.arity == Some(arity)))
            {
                let flags = self.c_like_flags.get(&Some(arity)).copied()
                    .unwrap_or_else(|| crate::cgen::func_flags(def.flags));
                self.c_like_flags.insert(Some(arity), (flags | added_flags) & !SQLITE_FUNC_UNSAFE);
                def.flags = def.flags | FunctionFlags::INNOCUOUS;
            } else {
                sqliters_codegen::callback::note_like_builtin_flags(arity, added_flags);
            }
            return false;
        }
        self.register_scalar("like", Some(arity), FunctionFlags::INNOCUOUS, move |args| {
            let values: Vec<Value> = args.iter().map(|v| v.value.clone()).collect();
            sqliters_vdbe::eval_registered_like(&values, &VmRuntimeContext::default(), case_sensitive)
                .map(RuntimeValue::plain)
        });
        if let Some(v) = self.aggregates.get_mut("LIKE") { v.retain(|entry| entry.definition.arity != Some(arity)); }
        self.c_like_flags.insert(Some(arity), 1 | added_flags);
        self.c_like_modes.insert(Some(arity), case_sensitive);
        exact
    }

    fn call_scalar_definition(
        &self,
        entry: &RegisteredScalar,
        args: &[RuntimeValue],
        runtime_ctx: &VmRuntimeContext,
        strict_subtype: bool,
    ) -> Result<RuntimeValue> {
        let def = &entry.definition;
        if def.name.eq_ignore_ascii_case("like")
            && let Some(&mode) = self.c_like_modes.get(&def.arity)
        {
            let values: Vec<Value> = args.iter().map(|v| v.value.clone()).collect();
            return sqliters_vdbe::eval_registered_like(&values, runtime_ctx, mode).map(RuntimeValue::plain);
        }
        let callback = Arc::clone(&def.callback);
        // sqlite3_value_subtype() of an argument of a scalar function: OP_Function passes the
        // argument registers as they are (SQLITE_SUBTYPE matters only to window functions and
        // ordered aggregates, whose arguments pass through an ephemeral table)
        let result = catch_callback_panic(&def.name, || callback(args))?;
        enforce_result_subtype_contract(&def.name, entry.runtime_flags, strict_subtype, result)
    }

    pub(crate) fn call_scalar_with_auxiliary_data(
        &self,
        name: &str,
        args: &[RuntimeValue],
        strict_subtype: bool,
        auxiliary_data: &mut sqliters_vdbe::function_aux::FunctionAuxData<'_>,
    ) -> Option<Result<RuntimeValue>> {
        let entry = self.find_scalar_entry(name, args.len())?;
        let callback = entry.auxiliary_callback?;
        Some(catch_callback_panic(&entry.definition.name, || callback(args, auxiliary_data))
            .and_then(|result| enforce_result_subtype_contract(
                &entry.definition.name, entry.runtime_flags, strict_subtype, result,
            )))
    }

    pub(crate) fn call_scalar_bound(
        &self, name: &str, arity: Option<usize>, args: &[RuntimeValue], runtime_ctx: &VmRuntimeContext,
        strict_subtype: bool,
    ) -> Result<RuntimeValue> {
        if let Some(entry) = with_ascii_upper_key(name, |k| self.scalars.get(k))
            .and_then(|v| v.iter().find(|entry| entry.definition.arity == arity))
        {
            return self.call_scalar_definition(entry, args, runtime_ctx, strict_subtype);
        }
        self.call_scalar(name, args, runtime_ctx, strict_subtype)
    }

    /// The (arity, flags, supports_window) of every aggregate or window function registered
    /// under `name` (any arity).
    pub fn aggregate_overloads(&self, name: &str) -> Vec<(Option<usize>, FunctionFlags, bool)> {
        with_ascii_upper_key(name, |k| self.aggregates.get(k))
            .map(|v| v.iter().map(|entry| &entry.definition).map(|d| (d.arity, d.flags, d.supports_window)).collect())
            .unwrap_or_default()
    }

    /// Registers or replaces an aggregate or window function (`sqlite3_create_function` / `sqlite3_create_window_function`).
    pub fn register_window_aggregate<F>(
        &mut self,
        name: impl Into<String>,
        arity: Option<usize>,
        flags: FunctionFlags,
        supports_window: bool,
        supports_inverse: bool,
        factory: F,
    ) where
        F: Fn() -> Box<dyn WindowAggregateInstance> + Send + Sync + 'static,
    {
        self.user_modified = true;
        let name = name.into();
        let key = name.to_ascii_uppercase();
        if self.builtin_tier.remove(&key) {
            self.aggregates.remove(&key);
        }
        self.note_c_function_definition(&key, arity);
        self.clear_scalar_mask(&key, arity);
        self.unregister_scalar(&name, arity);
        let name = if key == "LIKE" { "like".to_owned() } else { name };
        let def = WindowFunctionDef {
            name,
            arity,
            flags,
            supports_window,
            supports_inverse: supports_window && supports_inverse,
            factory: Arc::new(factory),
        };
        let overloads = self.aggregates.entry(key).or_default();
        if let Some(existing) = overloads.iter_mut().find(|entry| entry.definition.arity == arity) {
            existing.definition = def;
        } else {
            self.function_generation += 1;
            let entry = RegisteredAggregate { definition: def, introduced_at: self.function_generation };
            if entry.definition.name.eq_ignore_ascii_case("like") {
                overloads.insert(0, entry);
            } else {
                overloads.push(entry);
            }
        }
    }

    /// Returns `true` if any custom aggregate/window overload with `name` (ASCII case-insensitive) is registered.
    #[inline]
    pub fn has_aggregate_name(&self, name: &str) -> bool {
        if self.aggregates.is_empty() {
            return false;
        }
        with_ascii_upper_key(name, |k| self.aggregates.contains_key(k))
    }

    /// Finds the best matching registered aggregate/window overload for `(name, argc)`.
    #[inline]
    pub fn find_aggregate(&self, name: &str, argc: usize) -> Option<&WindowFunctionDef> {
        if self.aggregates.is_empty() {
            return None;
        }
        let overloads = with_ascii_upper_key(name, |k| self.aggregates.get(k))?;
        overloads
            .iter()
            .map(|entry| &entry.definition)
            .find(|d| d.arity == Some(argc))
            .or_else(|| overloads.iter().map(|entry| &entry.definition).find(|d| d.arity.is_none()))
    }

    /// Validates a SQL function call at `prepare` time against registered custom scalar and
    /// aggregate functions first, then built-in scalar and aggregate functions (`sqlite3FindFunction`).
    pub fn validate_call(
        &self,
        name: &str,
        star_args: bool,
        arg_count: usize,
        distinct: bool,
        has_filter: bool,
        allow_aggregates: bool,
    ) -> Result<()> {
        if let Some(error) = self.masked_scalar_error(name, if star_args { 0 } else { arg_count }) {
            return Err(error);
        }
        if !star_args && self.find_scalar(name, arg_count).is_some() {
            if has_filter {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("FILTER may not be used with non-aggregate {name}()"),
                ));
            }
            if distinct {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("{name}() is not an aggregate function"),
                ));
            }
            return Ok(());
        }
        let eff_argc = if star_args { 0 } else { arg_count };
        if let Some(_agg) = self.find_aggregate(name, eff_argc) {
            if star_args && eff_argc != 0 {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("wrong number of arguments to function {name}()"),
                ));
            }
            if distinct && (star_args || arg_count != 1) {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "DISTINCT aggregates must have exactly one argument",
                ));
            }
            if !allow_aggregates {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("misuse of aggregate function {name}()"),
                ));
            }
            return Ok(());
        }
        if self.test_internal_functions && name.eq_ignore_ascii_case("affinity") {
            if star_args || arg_count != 1 {
                return Err(SqliteError::new(ErrorCode::Error,
                    format!("wrong number of arguments to function {name}()")));
            }
            if has_filter {
                return Err(SqliteError::new(ErrorCode::Error,
                    format!("FILTER may not be used with non-aggregate {name}()")));
            }
            return Ok(());
        }
        match validate_function_call(
            name,
            star_args,
            arg_count,
            distinct,
            has_filter,
            allow_aggregates,
        ) {
            Ok(()) => Ok(()),
            Err(err)
                if (self.has_scalar_name(name) || self.has_aggregate_name(name))
                    && err.message.starts_with("no such function:") =>
            {
                Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("wrong number of arguments to function {name}()"),
                ))
            }
            Err(err) => Err(err),
        }
    }

    /// Invokes a scalar function (`name`, `args`) enforcing `FunctionFlags::SUBTYPE` argument
    /// stripping and `FunctionFlags::RESULT_SUBTYPE` strict checking identically for custom and
    /// built-in functions.
    pub fn call_scalar(
        &self,
        name: &str,
        args: &[RuntimeValue],
        runtime_ctx: &VmRuntimeContext,
        strict_subtype: bool,
    ) -> Result<RuntimeValue> {
        self.call_scalar_in_schema(name, args, runtime_ctx, strict_subtype, None)
    }

    pub(crate) fn call_scalar_in_schema(
        &self,
        name: &str,
        args: &[RuntimeValue],
        runtime_ctx: &VmRuntimeContext,
        strict_subtype: bool,
        datetime_location: Option<&str>,
    ) -> Result<RuntimeValue> {
        if let Some(error) = self.masked_scalar_error(name, args.len()) {
            return Err(error);
        }
        if let Some(entry) = self.find_scalar_entry(name, args.len()) {
            return self.call_scalar_definition(entry, args, runtime_ctx, strict_subtype);
        }
        if let Some(location) = datetime_location
            && let Some(result) = sqliters_vdbe::functions::eval_pure_datetime(
                name, args, runtime_ctx, location,
            )
        {
            return result;
        }
        match eval_scalar_function_rt_with_strict(name, args, runtime_ctx, strict_subtype) {
            Ok(v) => Ok(v),
            Err(err)
                if self.has_scalar_name(name) && err.message.starts_with("no such function:") =>
            {
                Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("wrong number of arguments to function {name}()"),
                ))
            }
            Err(err) => Err(err),
        }
    }

    fn c_function_name_is_representable(name: &str) -> bool {
        name.len() <= 255 && !name.as_bytes().contains(&0)
    }

    fn note_c_function_definition(&mut self, name: &str, arity: Option<usize>) {
        if !Self::c_function_name_is_representable(name) {
            return;
        }
        let name = name.to_ascii_lowercase();
        let arities = self.c_function_arities.entry(name.clone()).or_default();
        if arities.is_empty() {
            self.c_function_hash.insert(&name, ());
        }
        let narg = arity.map_or(-1, |argc| argc as i64);
        if !arities.contains(&narg) {
            // sqlite3FindFunction prepends a fresh FuncDef for a new arity.
            // Replacement and removal leave that definition at the same position.
            arities.push(narg);
        }
    }

    /// Visible per-connection rows in sqlite3HashFirst/Next and FuncDef.pNext order.
    pub(crate) fn pragma_function_entries(&self) -> Vec<(String, &'static str, i64, i64)> {
        let mut entries = self.custom_function_entries();
        if entries.iter().any(|(name, ..)| !Self::c_function_name_is_representable(name)) {
            // The Rust API also accepts names outside sqlite3CreateFunc's input domain.
            return entries;
        }
        let name_order: BTreeMap<_, _> = self.c_function_hash.keys().into_iter().enumerate()
            .map(|(index, name)| (name, index))
            .collect();
        for (name, ..) in &mut entries {
            name.make_ascii_lowercase();
        }
        entries.sort_by_cached_key(|(name, _, arity, _)| {
            let name_index = name_order.get(name).copied().unwrap_or(usize::MAX);
            let arity_index = self.c_function_arities.get(name)
                .and_then(|arities| arities.iter().rev().position(|narg| narg == arity))
                .unwrap_or(usize::MAX);
            (name_index, arity_index)
        });
        entries
    }

    /// Returns metadata `(name, type_str, narg, flags)` for all registered custom functions.
    pub fn custom_function_entries(&self) -> Vec<(String, &'static str, i64, i64)> {
        // pragma.c `pragmaFunclistLine`: the flags column shows SQLITE_DETERMINISTIC,
        // SQLITE_DIRECTONLY, SQLITE_SUBTYPE and SQLITE_INNOCUOUS only.
        const MASK: u32 = FunctionFlags::DETERMINISTIC.0
            | FunctionFlags::DIRECTONLY.0
            | FunctionFlags::SUBTYPE.0
            | FunctionFlags::INNOCUOUS.0;
        let mut out = Vec::new();
        for overloads in self.scalars.values() {
            for entry in overloads {
                let def = &entry.definition;
                out.push((
                    def.name.clone(),
                    "s",
                    def.arity.map_or(-1, |a| a as i64),
                    i64::from(def.flags.0 & MASK),
                ));
            }
        }
        for overloads in self.aggregates.values() {
            for entry in overloads {
                let def = &entry.definition;
                let kind = if def.supports_window { "w" } else { "a" };
                out.push((
                    def.name.clone(),
                    kind,
                    def.arity.map_or(-1, |a| a as i64),
                    i64::from(def.flags.0 & MASK),
                ));
            }
        }
        out
    }
}

/// Thread-safe callback type for registered custom collations.
pub type CollationCallback = Arc<dyn Fn(&str, &str) -> Ordering + Send + Sync>;

/// Thread-safe callback type for fallible registered custom collations.
pub type FallibleCollationCallback = Arc<dyn Fn(&str, &str) -> Result<Ordering> + Send + Sync>;

#[derive(Clone)]
struct CollationRegistration {
    collation: CustomCollation,
    infallible: bool,
}

/// A collating function as `sqlite3_create_collation_v2()` registers it for one encoding.
pub type CollationFn = Arc<dyn Fn(&str, &str) -> Result<Ordering> + Send + Sync>;

/// The `xDel` of `sqlite3_create_collation_v2()`: called once, when the collating function is
/// replaced or deleted (createCollation: "if( p->xDel ){ p->xDel(p->pUser); }"), or when the
/// connection closes (sqlite3LeaveMutexAndCloseZombie), whichever comes first. Programs that
/// still hold the comparator do not keep it alive: C expires them.
pub struct CollationDestroy(std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>);

impl CollationDestroy {
    pub fn new(f: impl FnOnce() + Send + 'static) -> Arc<Self> {
        Arc::new(Self(std::sync::Mutex::new(Some(Box::new(f)))))
    }

    /// Runs `xDel` unless it has run already.
    pub fn fire(&self) {
        let f = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        if let Some(f) = f {
            f();
        }
    }
}

impl Drop for CollationDestroy {
    fn drop(&mut self) {
        if let Some(f) = self.0.get_mut().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
            f();
        }
    }
}

impl std::fmt::Debug for CollationDestroy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CollationDestroy")
    }
}

thread_local! {
    /// The text encoding of the database of the connection running on this thread (set when it
    /// is entered): the encoding whose collating functions C selects (`sqlite3FindCollSeq`).
    static CURRENT_TEXT_ENCODING: std::cell::Cell<sqliters_types::TextEncoding> =
        const { std::cell::Cell::new(sqliters_types::TextEncoding::Utf8) };
}

thread_local! {
    /// SQLITE_LIMIT_LIKE_PATTERN_LENGTH of the connection running on this thread
    /// (`sqlite3_limit(sqlite3_context_db_handle(ctx), SQLITE_LIMIT_LIKE_PATTERN_LENGTH, -1)`).
    static CURRENT_LIKE_PATTERN_LIMIT: std::cell::Cell<i32> =
        const { std::cell::Cell::new(sqliters_types::SQLITE_MAX_LIKE_PATTERN_LENGTH as i32) };
}

pub(crate) fn set_current_like_pattern_limit(limit: i32) {
    CURRENT_LIKE_PATTERN_LIMIT.with(|c| c.set(limit));
}

/// The connection's SQLITE_LIMIT_LIKE_PATTERN_LENGTH, for functions that read it from their
/// context's database handle.
pub fn current_like_pattern_limit() -> i32 {
    CURRENT_LIKE_PATTERN_LIMIT.with(std::cell::Cell::get)
}

pub(crate) fn set_current_text_encoding(enc: sqliters_types::TextEncoding) {
    CURRENT_TEXT_ENCODING.with(|c| c.set(enc));
}

pub(crate) fn current_text_encoding() -> sqliters_types::TextEncoding {
    CURRENT_TEXT_ENCODING.with(std::cell::Cell::get)
}

/// `matchQuality()` of `sqlite3FindFunction()` among the encodings of one name and arity:
/// the database encoding, then the other UTF-16 one, then UTF-8 (in a UTF-8 database
/// UTF-16LE before UTF-16BE).
pub(crate) fn encoding_preference(enc: sqliters_types::TextEncoding) -> [usize; 3] {
    match enc {
        sqliters_types::TextEncoding::Utf8 => [0, 1, 2],
        sqliters_types::TextEncoding::Utf16Le => [1, 2, 0],
        sqliters_types::TextEncoding::Utf16Be => [2, 1, 0],
    }
}

pub(crate) fn encoding_slot(enc: sqliters_types::TextEncoding) -> usize {
    coll_slot(enc)
}

/// `findCollSeqEntry()` slot of an encoding: UTF-8, UTF-16LE, UTF-16BE.
fn coll_slot(enc: sqliters_types::TextEncoding) -> usize {
    match enc {
        sqliters_types::TextEncoding::Utf8 => 0,
        sqliters_types::TextEncoding::Utf16Le => 1,
        sqliters_types::TextEncoding::Utf16Be => 2,
    }
}

/// Connection-level registry for built-in and custom collation sequences.
#[derive(Clone)]
pub struct CollationRegistry {
    custom: BTreeMap<String, CollationRegistration>,
    /// The collating functions of each name by encoding (UTF-8, UTF-16LE, UTF-16BE); the
    /// entry in `custom` dispatches to them.
    enc_slots: BTreeMap<String, [Option<CollationFn>; 3]>,
    /// findCollSeqEntry never removes a hash entry when xCmp becomes NULL.
    c_entries: Vec<String>,
    /// UTF-8 builtin xCmp slots cleared through this registry's remove API.
    removed_builtin_comparators: BTreeSet<String>,
    /// The `xDel` of each name's collating function by encoding (UTF-8, UTF-16LE, UTF-16BE).
    destroy: BTreeMap<String, [Option<Arc<CollationDestroy>>; 3]>,
    /// The `xDel`s of replaced or deleted functions, run by the connection once it is left
    /// (an `xDel` may call into the connection).
    pending_destroy: Vec<Arc<CollationDestroy>>,
}

impl Default for CollationRegistry {
    fn default() -> Self {
        Self {
            custom: BTreeMap::new(),
            enc_slots: BTreeMap::new(),
            c_entries: vec!["BINARY".to_owned(), "NOCASE".to_owned(), "RTRIM".to_owned()],
            removed_builtin_comparators: BTreeSet::new(),
            destroy: BTreeMap::new(),
            pending_destroy: Vec::new(),
        }
    }
}

impl std::fmt::Debug for CollationRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CollationRegistry")
            .field("custom_names", &self.custom.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl CollationRegistry {
    pub(crate) fn note_entry(&mut self, name: &str) -> String {
        if let Some(first) = self.c_entries.iter().find(|n| n.eq_ignore_ascii_case(name)) {
            return first.clone();
        }
        self.c_entries.push(name.to_owned());
        name.to_owned()
    }
    /// Creates a collation registry with built-in `BINARY`, `NOCASE`, and `RTRIM` support.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or replaces an infallible custom collation sequence (ASCII case-insensitive name),
    /// isolating any panic inside `std::panic::catch_unwind`.
    pub fn register_collation<F>(&mut self, name: impl Into<String>, callback: F)
    where
        F: Fn(&str, &str) -> Ordering + Send + Sync + 'static,
    {
        let name_str = name.into();
        let label = format!("collation {name_str}");
        self.register_comparator(name_str, true, move |a, b| {
            catch_infallible_callback_panic(&label, || callback(a, b))
        });
    }

    /// Registers or replaces a fallible custom collation sequence (ASCII case-insensitive name),
    /// isolating any panic inside `std::panic::catch_unwind`.
    pub fn register_fallible_collation<F>(&mut self, name: impl Into<String>, callback: F)
    where
        F: Fn(&str, &str) -> Result<Ordering> + Send + Sync + 'static,
    {
        self.register_comparator(name.into(), false, callback);
    }

    /// [`Self::register_fallible_collation`] with the `xDel` of `sqlite3_create_collation_v2()`.
    pub fn register_fallible_collation_v2<F>(&mut self, name: impl Into<String>, callback: F, destroy: Option<Arc<CollationDestroy>>)
    where
        F: Fn(&str, &str) -> Result<Ordering> + Send + Sync + 'static,
    {
        let name = name.into();
        self.register_comparator(name.clone(), false, callback);
        self.set_destroy(&name, 0, destroy);
    }

    /// createCollation(): replacing or deleting the function of `name` for one encoding runs
    /// the `xDel` of the old one (queued until the connection is left); `destroy` is the new
    /// function's.
    fn replace_destroy(&mut self, name: &str, slot: usize) {
        let key = name.to_ascii_uppercase();
        if let Some(slots) = self.destroy.get_mut(&key)
            && let Some(old) = slots[slot].take()
        {
            self.pending_destroy.push(old);
        }
    }

    fn set_destroy(&mut self, name: &str, slot: usize, destroy: Option<Arc<CollationDestroy>>) {
        if let Some(d) = destroy {
            self.destroy.entry(name.to_ascii_uppercase()).or_default()[slot] = Some(d);
        }
    }

    /// The `xDel`s of the functions replaced or deleted since the last call.
    pub(crate) fn take_pending_destroy(&mut self) -> Vec<Arc<CollationDestroy>> {
        std::mem::take(&mut self.pending_destroy)
    }

    /// `sqlite3_create_collation_v2(db, name, enc, ..)`: sets (or with `None` clears) the
    /// collating function of `name` for one encoding. The others are kept: a comparison uses
    /// the function of the database encoding, else (`synthCollSeq`) the first of UTF-16BE,
    /// UTF-16LE and UTF-8 that is set.
    pub fn register_collation_for_encoding(
        &mut self,
        name: &str,
        enc: sqliters_types::TextEncoding,
        callback: Option<CollationFn>,
    ) {
        let key = name.to_ascii_uppercase();
        self.replace_destroy(name, coll_slot(enc));
        let mut slots = self.enc_slots.remove(&key).unwrap_or_default();
        slots[coll_slot(enc)] = callback;
        if slots.iter().all(Option::is_none) {
            self.note_entry(name);
            self.custom.remove(&key);
            return;
        }
        let name_str = self.note_entry(name);
        self.removed_builtin_comparators.remove(&key);
        let label = format!("collation {name_str}");
        let chosen = slots.clone();
        let collation = CustomCollation::new(name_str, move |a, b| {
            let enc = CURRENT_TEXT_ENCODING.with(std::cell::Cell::get);
            let f = chosen[coll_slot(enc)]
                .as_ref()
                .or_else(|| [2usize, 1, 0].iter().find_map(|&i| chosen[i].as_ref()));
            match f {
                Some(f) => catch_callback_panic(&label, || f(a, b)),
                None => Ok(a.cmp(b)),
            }
        });
        self.custom.insert(key.clone(), CollationRegistration { collation, infallible: false });
        self.enc_slots.insert(key, slots);
    }

    fn register_comparator<F>(&mut self, name: String, infallible: bool, callback: F)
    where
        F: Fn(&str, &str) -> Result<Ordering> + Send + Sync + 'static,
    {
        let key_u = name.to_ascii_uppercase();
        if self.enc_slots.get(&key_u).is_some_and(|s| s[1].is_some() || s[2].is_some()) {
            // (a UTF-8 registration beside UTF-16 ones: only the UTF-8 slot changes)
            self.register_collation_for_encoding(&name, sqliters_types::TextEncoding::Utf8, Some(Arc::new(callback)));
            return;
        }
        self.replace_destroy(&name, 0);
        self.enc_slots.remove(&key_u);
        let name_str = self.note_entry(&name);
        let key = name_str.to_ascii_uppercase();
        self.removed_builtin_comparators.remove(&key);
        let label = format!("collation {name_str}");
        let collation = CustomCollation::new(name_str, move |a, b| {
            catch_callback_panic(&label, || callback(a, b))
        });
        self.custom.insert(key, CollationRegistration { collation, infallible });
    }

    /// Removes a custom collation by name, returning `true` if it was present.
    /// The application registered a collating sequence (`sqlite3_create_collation`).
    pub(crate) fn has_application_collation(&self) -> bool {
        !self.custom.is_empty() || !self.enc_slots.is_empty()
    }

    pub fn unregister_collation(&mut self, name: &str) -> bool {
        self.note_entry(name);
        if self.enc_slots.get(&name.to_ascii_uppercase()).is_none_or(|s| !(s[1].is_some() || s[2].is_some())) {
            self.replace_destroy(name, 0);
        }
        if Collation::from_name(name).is_some() {
            self.removed_builtin_comparators.insert(name.to_ascii_uppercase());
        }
        let key = name.to_ascii_uppercase();
        if self.enc_slots.get(&key).is_some_and(|s| s[1].is_some() || s[2].is_some()) {
            let had = self.enc_slots.get(&key).is_some_and(|s| s[0].is_some());
            self.register_collation_for_encoding(name, sqliters_types::TextEncoding::Utf8, None);
            return had;
        }
        self.enc_slots.remove(&key);
        self.custom.remove(&key).is_some()
    }

    /// `sqlite3FindCollSeq(db, enc, name, 0)->xCmp != 0`: the collation has a function for
    /// that encoding.
    pub(crate) fn has_comparator_for_encoding(&self, name: &str, enc: sqliters_types::TextEncoding) -> bool {
        let key = name.to_ascii_uppercase();
        if let Some(slots) = self.enc_slots.get(&key) {
            return slots[coll_slot(enc)].is_some();
        }
        enc == sqliters_types::TextEncoding::Utf8 && self.has_registration_comparator(name)
    }

    pub(crate) fn has_registration_comparator(&self, name: &str) -> bool {
        let key = name.to_ascii_uppercase();
        if let Some(slots) = self.enc_slots.get(&key) {
            return slots[0].is_some();
        }
        self.custom.contains_key(&key)
            || (Collation::from_name(name).is_some() && !self.removed_builtin_comparators.contains(&key))
    }

    pub(crate) fn has_infallible_registration(&self, name: &str) -> bool {
        self.custom.get(&name.to_ascii_uppercase()).is_some_and(|entry| entry.infallible)
    }

    /// Looks up a registered custom collation descriptor by name (ASCII case-insensitive).
    #[inline]
    pub fn get_custom(&self, name: &str) -> Option<CustomCollation> {
        self.custom.get(&name.to_ascii_uppercase()).map(|entry| entry.collation.clone())
    }

    /// The name under which the application-defined collating sequence `name` was registered
    /// (the lookup ignores ASCII case); `None` for built-in or unknown collations.
    pub fn registered_name(&self, name: &str) -> Option<String> {
        self.custom.get(&name.to_ascii_uppercase()).map(|entry| entry.collation.name.to_string())
    }

    /// Returns `true` if `name` resolves to either a registered custom collation or a built-in
    /// SQLite collation (`BINARY`, `NOCASE`, `RTRIM`).
    #[inline]
    pub fn has_collation(&self, name: &str) -> bool {
        self.custom.contains_key(&name.to_ascii_uppercase()) || Collation::from_name(name).is_some()
    }

    /// Resolves `name` into a [`KeySortOrder`], returning an error if `name` is neither a
    /// registered custom collation nor a built-in collation.
    pub fn resolve_key_sort_order(
        &self,
        name: &str,
        desc: bool,
        nulls_last: bool,
    ) -> Result<KeySortOrder> {
        if let Some(cc) = self.get_custom(name) {
            return Ok(KeySortOrder {
                desc,
                nulls_last,
                collation: Collation::Binary,
                custom_collation: Some(cc),
            });
        }
        if let Some(coll) = Collation::from_name(name) {
            return Ok(KeySortOrder {
                desc,
                nulls_last,
                collation: coll,
                custom_collation: None,
            });
        }
        Err(SqliteError::with_extended(
            sqliters_types::extended::SQLITE_ERROR_MISSING_COLLSEQ,
            format!("no such collation sequence: {name}"),
        ))
    }

    /// Resolves `name` into a [`KeySortOrder`], falling back to an unbound placeholder
    /// [`CustomCollation`] if `name` has not been registered yet (used when loading persistent
    /// schema definitions before application collations are registered).
    pub fn resolve_key_sort_order_or_unbound(
        &self,
        name: &str,
        desc: bool,
        nulls_last: bool,
    ) -> KeySortOrder {
        if let Some(cc) = self.get_custom(name) {
            KeySortOrder {
                desc,
                nulls_last,
                collation: Collation::Binary,
                custom_collation: Some(cc),
            }
        } else if let Some(coll) = Collation::from_name(name) {
            KeySortOrder {
                desc,
                nulls_last,
                collation: coll,
                custom_collation: None,
            }
        } else {
            KeySortOrder {
                desc,
                nulls_last,
                collation: Collation::Binary,
                custom_collation: Some(CustomCollation::unbound(name)),
            }
        }
    }

    /// Compares two UTF-8 strings under `name`, returning an error if the collation does not exist
    /// or if a custom collation returns an error or panics.
    pub fn compare(
        &self,
        name: &str,
        left: &str,
        right: &str,
        encoding: TextEncoding,
    ) -> Result<Ordering> {
        if let Some(cc) = self.get_custom(name) {
            return (cc.comparator)(left, right);
        }
        let Some(coll) = Collation::from_name(name) else {
            return Err(SqliteError::with_extended(
                sqliters_types::extended::SQLITE_ERROR_MISSING_COLLSEQ,
                format!("no such collation sequence: {name}"),
            ));
        };
        Ok(Value::Text(left.to_owned()).cmp_sqlite_with_encoding(
            &Value::Text(right.to_owned()),
            coll,
            encoding,
        ))
    }

    /// `pragma.c:1456`: names in aCollSeq order, including NULL comparators.
    pub fn all_collation_names(&self) -> Vec<String> {
        let keys: Vec<&str> = self.c_entries.iter().map(String::as_str).collect();
        crate::schema::c_hash_iteration_order(&keys).into_iter()
            .map(|i| self.c_entries[i].clone()).collect()
    }
}

/// Callback invoked periodically by [`ProgressTracker::tick`]. Returning `true` interrupts
/// execution with `ErrorCode::Interrupt` (`sqlite3_progress_handler`).
pub type ProgressCallback = Box<dyn FnMut() -> bool + Send>;

struct ProgressHandlerState {
    interval: u32,
    since_last: u32,
    callback: ProgressCallback,
}

enum OpenAccumulatorSlot {
    Builtin {
        name: String,
        flags: FunctionFlags,
        collation_name: String,
        acc: Box<AggregateAccumulator>,
    },
    Custom {
        name: String,
        flags: FunctionFlags,
        supports_window: bool,
        supports_inverse: bool,
        distinct_seen: Option<(String, Vec<Value>)>,
        instance: Box<dyn WindowAggregateInstance>,
    },
}

/// Tracks logical execution steps across both `VdbeVm` opcode execution and relational interpreter
/// loops, optionally invoking a progress handler callback every `interval` steps, and holds open
/// stateful aggregate/window accumulators for [`ExecutionContext`].
#[derive(Default)]
pub struct ProgressTracker {
    op_count: u64,
    handler: Option<ProgressHandlerState>,
    open_accumulators: Vec<Option<OpenAccumulatorSlot>>,
}

impl std::fmt::Debug for ProgressTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProgressTracker")
            .field("op_count", &self.op_count)
            .field("interval", &self.handler.as_ref().map(|h| h.interval))
            .finish()
    }
}

impl ProgressTracker {
    /// Creates an idle progress tracker with zero accumulated ticks.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns whether a live progress handler callback is configured.
    #[inline(always)]
    pub fn is_enabled(&self) -> bool {
        self.handler.is_some()
    }

    /// Configures or clears the progress handler (`interval == 0` or `callback.is_none()` disables).
    pub fn set_handler(&mut self, interval: u32, callback: Option<ProgressCallback>) {
        if interval == 0 {
            self.handler = None;
            return;
        }
        self.handler = callback.map(|cb| ProgressHandlerState {
            interval,
            since_last: 0,
            callback: cb,
        });
    }

    /// Adds `n` executed instructions of the machine to the tick counter (the handler is
    /// called by the machine itself, at C's cadence).
    #[inline]
    pub(crate) fn add_ops(&mut self, n: u64) {
        self.op_count = self.op_count.wrapping_add(n);
    }

    /// Returns the cumulative count of logical progress ticks recorded on this tracker.
    #[inline]
    pub fn op_count(&self) -> u64 {
        self.op_count
    }

    /// Resets the cumulative logical progress tick counter to `0` and clears any stale open
    /// accumulators from a prior aborted execution.
    #[inline]
    pub fn reset_op_count(&mut self) {
        self.op_count = 0;
        self.open_accumulators.clear();
        if let Some(h) = &mut self.handler {
            h.since_last = 0;
        }
    }

    /// Records one logical progress step and invokes any active progress handler when `interval`
    /// steps have elapsed.
    #[inline]
    pub fn tick(&mut self) -> Result<()> {
        self.op_count = self.op_count.wrapping_add(1);
        if let Some(h) = &mut self.handler {
            h.since_last = h.since_last.saturating_add(1);
            if h.since_last >= h.interval {
                h.since_last = 0;
                if catch_infallible_callback_panic("progress_handler", || (h.callback)())? {
                    return Err(SqliteError::new(ErrorCode::Interrupt, "interrupted"));
                }
            }
        }
        Ok(())
    }

    /// `db->nProgressOps` when a progress handler is installed, else 0 (the port of C's
    /// virtual machine calls the handler at C's cadence itself).
    #[inline]
    pub fn interval(&self) -> u64 {
        self.handler.as_ref().map_or(0, |h| u64::from(h.interval))
    }

    /// `db->xProgress(db->pProgressArg)`: `true` asks for an interrupt.
    pub fn invoke(&mut self) -> Result<bool> {
        match &mut self.handler {
            Some(h) => catch_infallible_callback_panic("progress_handler", || (h.callback)()),
            None => Ok(false),
        }
    }

    /// Batch-records `ticks` logical steps when no progress handler is installed.
    #[inline(always)]
    pub fn add_ticks_without_handler(&mut self, ticks: u64) {
        self.op_count = self.op_count.wrapping_add(ticks);
    }
}

/// Callback invoked by `vdbeCommit` (`sqlite3_commit_hook`) immediately before two-phase commit.
/// Returning `true` vetoes the commit and triggers full multi-DB rollback (`SQLITE_CONSTRAINT_COMMITHOOK`).
pub type CommitHookCallback = Box<dyn FnMut() -> bool + Send>;

/// Callback invoked whenever a transaction is rolled back (`sqlite3_rollback_hook`).
pub type RollbackHookCallback = Box<dyn FnMut() + Send>;

/// Recorded `(op, db_name, table_name, rowid)` event for [`UpdateHookCallback`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateHookEvent {
    pub op: RowMutationOp,
    pub db_name: String,
    pub table_name: String,
    pub rowid: i64,
}

/// Callback invoked after each physical row `INSERT`, `UPDATE`, or `DELETE` on a rowid table (`sqlite3_update_hook`).
pub type UpdateHookCallback = Box<dyn FnMut(RowMutationOp, &str, &str, i64) + Send>;

/// Callback invoked when a top-level SQL statement begins execution (`sqlite3_trace_v2` / `SQLITE_TRACE_STMT`).
pub type TraceHookCallback = Box<dyn FnMut(&str) + Send>;

/// `SQLITE_TRACE_STMT` / `SQLITE_TRACE_PROFILE` / `SQLITE_TRACE_ROW` / `SQLITE_TRACE_CLOSE`.
pub const TRACE_STMT: u32 = 0x01;
pub const TRACE_PROFILE: u32 = 0x02;
pub const TRACE_ROW: u32 = 0x04;
pub const TRACE_CLOSE: u32 = 0x08;

/// The statement a `sqlite3_trace_v2` event is about, as the callback can read it from its
/// `sqlite3_stmt*`: `sqlite3_sql(pStmt)` and `sqlite3_expanded_sql(pStmt)`.
#[derive(Debug, Clone, Copy)]
pub struct TraceStmtText<'a> {
    pub sql: &'a str,
    pub expanded: &'a str,
}

/// One `sqlite3_trace_v2` event. Statements and the connection are identified by numbers
/// standing for C's pointers.
#[derive(Debug, Clone, Copy)]
pub enum TraceV2Event<'a> {
    /// A statement or a trigger program starts running: the X argument (the unexpanded text,
    /// or `-- ...` for a trigger program and its steps).
    Stmt { stmt: u64, sql: &'a str, text: TraceStmtText<'a> },
    /// A statement finished: the nanoseconds since its first step.
    Profile { stmt: u64, nanos: i64, text: TraceStmtText<'a> },
    /// A statement produced a row.
    Row { stmt: u64, text: TraceStmtText<'a> },
    /// The connection is closing.
    Close { db: u64 },
}

/// The `sqlite3_trace_v2` callback.
pub type TraceV2Callback = Box<dyn FnMut(TraceV2Event<'_>) + Send>;

/// Connection-level `vdbeCommit` and rollback hook state (`sqlite3_commit_hook` + `sqlite3_rollback_hook` + Phase 7 virtual table stubs).
#[derive(Default)]
pub struct CommitCoordinatorHooks {
    commit_hook: Option<CommitHookCallback>,
    rollback_hook: Option<RollbackHookCallback>,
}

impl std::fmt::Debug for CommitCoordinatorHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommitCoordinatorHooks")
            .field("has_commit_hook", &self.commit_hook.is_some())
            .field("has_rollback_hook", &self.rollback_hook.is_some())
            .finish()
    }
}

impl CommitCoordinatorHooks {
    /// Sets or clears the connection commit hook (`sqlite3_commit_hook`).
    pub fn set_commit_hook(&mut self, hook: Option<CommitHookCallback>) {
        self.commit_hook = hook;
    }

    /// Sets or clears the connection rollback hook (`sqlite3_rollback_hook`).
    pub fn set_rollback_hook(&mut self, hook: Option<RollbackHookCallback>) {
        self.rollback_hook = hook;
    }

    /// Returns `true` if a rollback hook is currently registered.
    #[inline]
    pub fn has_rollback_hook(&self) -> bool {
        self.rollback_hook.is_some()
    }

    /// Invokes any registered `sqlite3_rollback_hook` inside `std::panic::catch_unwind`.
    pub fn invoke_rollback_hook(&mut self) -> Result<()> {
        if let Some(ref mut cb) = self.rollback_hook {
            catch_infallible_callback_panic("rollback_hook", cb)?;
        }
        Ok(())
    }

    /// Step 2 of `vdbeCommit`: runs `xSync` across active virtual tables before `nTrans` counting
    /// and exclusive lock acquisition (Phase 2 no-op; Phase 7 virtual tables plug in here).
    #[inline]
    pub fn vtab_sync_all(&mut self) -> Result<()> {
        Ok(())
    }

    /// Step 4 of `vdbeCommit`: invokes any registered `sqlite3_commit_hook` when `need_xcommit` is
    /// true; returning `true` or panicking aborts commit with `SQLITE_CONSTRAINT_COMMITHOOK`.
    pub fn invoke_commit_hook(&mut self) -> Result<()> {
        if let Some(ref mut cb) = self.commit_hook {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(cb)) {
                Ok(true) => {
                    return Err(SqliteError::with_extended(
                        extended::SQLITE_CONSTRAINT_COMMITHOOK,
                        "constraint failed",
                    ));
                }
                Err(payload) => {
                    let msg = panic_payload_message(payload.as_ref());
                    return Err(SqliteError::with_extended(
                        extended::SQLITE_CONSTRAINT_COMMITHOOK,
                        format!("commit_hook callback panicked: {msg}"),
                    ));
                }
                Ok(false) => {}
            }
        }
        Ok(())
    }

    /// Step 6 of `vdbeCommit`: runs `xCommit` across active virtual tables after B-tree commit
    /// completes (Phase 2 no-op; Phase 7 virtual tables plug in here).
    #[inline]
    pub fn vtab_commit_all(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Concrete [`ExecutionServices`] adapter in `sqliters-core` borrowing disjoint connection service
/// fields so storage (`&mut Btree` / `BtreeAccess`) can be mutably borrowed simultaneously without
/// aliasing `ConnectionInner`.
pub struct ExecutionContext<'a> {
    pub interrupt_flag: &'a AtomicBool,
    pub runtime: &'a VmRuntimeContext,
    pub encoding: TextEncoding,
    pub functions: &'a FunctionRegistry,
    pub collations: &'a CollationRegistry,
    pub progress: &'a mut ProgressTracker,
    pub strict_subtype: bool,
}

pub(crate) struct TablelessStorage;

impl sqliters_vdbe::BtreeAccess for TablelessStorage {
    fn btree_ref(&self, _db: DatabaseId) -> Result<&sqliters_btree::Btree> {
        Err(SqliteError::new(ErrorCode::Internal, "tableless program accessed a B-tree"))
    }

    fn btree_mut(&mut self, _db: DatabaseId) -> Result<&mut sqliters_btree::Btree> {
        Err(SqliteError::new(ErrorCode::Internal, "tableless program accessed a B-tree"))
    }
}

pub(crate) struct ScopedReadServices<'a> {
    pub(crate) shared: &'a Arc<crate::ConnectionShared>,
    pub(crate) inner: &'a mut crate::ConnectionInner,
    pub(crate) functions: FunctionRegistry,
    pub(crate) runtime: VmRuntimeContext,
}

impl ScopedReadServices<'_> {
    pub(crate) fn refresh_changes(&mut self) {
        let current = &self.inner.runtime;
        self.runtime.last_insert_rowid = current.last_insert_rowid;
        self.runtime.last_changes = current.last_changes;
        self.runtime.total_changes = current.total_changes;
        self.runtime.nested_changes = current.nested_changes;
    }

    fn services(&mut self) -> ExecutionContext<'_> {
        ExecutionContext {
            interrupt_flag: &self.inner.active_interrupt_flag,
            runtime: &self.runtime,
            encoding: self.runtime.text_encoding,
            functions: &self.functions,
            collations: &self.inner.collations,
            progress: &mut self.inner.progress,
            strict_subtype: self.inner.strict_subtype,
        }
    }
}

impl ExecutionServices for ScopedReadServices<'_> {
    fn check_interrupted(&mut self) -> Result<()> {
        self.services().check_interrupted()
    }

    fn tick_progress(&mut self) -> Result<()> {
        self.services().tick_progress()
    }

    fn call_scalar(&mut self, name: &str, args: &[RuntimeValue]) -> Result<RuntimeValue> {
        if let Some(invocation) = self.functions.scoped_scalar(name, args.len())
            && let Some(result) = crate::call_scoped_scalar_in_session(
                self.shared, self.inner, invocation, args,
            )
        {
            self.refresh_changes();
            return result;
        }
        self.services().call_scalar(name, args)
    }

    fn call_scalar_with_auxiliary_data(
        &mut self,
        name: &str,
        args: &[RuntimeValue],
        auxiliary_data: &mut sqliters_vdbe::function_aux::FunctionAuxData<'_>,
    ) -> Option<Result<RuntimeValue>> {
        self.services().call_scalar_with_auxiliary_data(name, args, auxiliary_data)
    }

    fn compare_collated(&mut self, name: &str, left: &str, right: &str) -> Result<Ordering> {
        self.services().compare_collated(name, left, right)
    }

    fn strict_subtype(&self) -> bool {
        self.inner.strict_subtype
    }
}

impl ExecutionContext<'_> {
    /// Phase 2 `vdbeCommit` Step 2 (`sqlite3VtabSync`).
    #[inline]
    pub fn vtab_sync_all(&mut self, hooks: &mut CommitCoordinatorHooks) -> Result<()> {
        hooks.vtab_sync_all()
    }

    /// Phase 2 `vdbeCommit` Step 4 (`xCommitCallback`).
    #[inline]
    pub fn invoke_commit_hook(&mut self, hooks: &mut CommitCoordinatorHooks) -> Result<()> {
        hooks.invoke_commit_hook()
    }

    /// Phase 2 `vdbeCommit` Step 6 (`sqlite3VtabCommit`).
    #[inline]
    pub fn vtab_commit_all(&mut self, hooks: &mut CommitCoordinatorHooks) {
        let _ = hooks.vtab_commit_all();
    }
}

pub(crate) fn step_clock_date_scalar(name: &str) -> bool {
    ["date", "time", "datetime", "julianday", "unixepoch"]
        .iter()
        .any(|builtin| name.eq_ignore_ascii_case(builtin))
}

impl ExecutionServices for ExecutionContext<'_> {
    #[inline(always)]
    fn fast_interrupt_and_no_progress(&self) -> Option<&AtomicBool> {
        (!self.progress.is_enabled()).then_some(self.interrupt_flag)
    }

    #[inline(always)]
    fn add_ticks_without_handler(&mut self, ticks: u64) {
        self.progress.add_ticks_without_handler(ticks);
    }

    #[inline]
    fn check_interrupted(&mut self) -> Result<()> {
        if self.interrupt_flag.load(AtomicOrdering::Relaxed) {
            return Err(SqliteError::new(ErrorCode::Interrupt, "interrupted"));
        }
        Ok(())
    }

    #[inline]
    fn tick_progress(&mut self) -> Result<()> {
        self.progress.tick()
    }

    fn call_scalar(&mut self, name: &str, args: &[RuntimeValue]) -> Result<RuntimeValue> {
        self.functions
            .call_scalar(name, args, self.runtime, self.strict_subtype)
    }

    fn call_scalar_with_auxiliary_data(
        &mut self,
        name: &str,
        args: &[RuntimeValue],
        auxiliary_data: &mut sqliters_vdbe::function_aux::FunctionAuxData<'_>,
    ) -> Option<Result<RuntimeValue>> {
        self.functions.call_scalar_with_auxiliary_data(
            name, args, self.strict_subtype, auxiliary_data,
        )
    }

    fn call_scalar_with_step_clock(
        &mut self,
        name: &str,
        args: &[RuntimeValue],
        clock: &mut dyn FnMut() -> i64,
    ) -> Result<RuntimeValue> {
        if step_clock_date_scalar(name)
            && args.first().is_some_and(|arg| {
                is_datetime_current_value(&arg.value, self.runtime.text_encoding)
            })
            && self.functions.find_scalar(name, args.len()).is_none()
        {
            let runtime = VmRuntimeContext {
                stmt_timestamp_ms: Some(clock()),
                ..*self.runtime
            };
            return self.functions.call_scalar(name, args, &runtime, self.strict_subtype);
        }
        self.call_scalar(name, args)
    }

    fn compare_collated(
        &mut self,
        collation_name: &str,
        left: &str,
        right: &str,
    ) -> Result<Ordering> {
        self.collations
            .compare(collation_name, left, right, self.encoding)
    }

    #[inline]
    fn strict_subtype(&self) -> bool {
        self.strict_subtype
    }

    fn agg_open(&mut self, name: &str, arity: usize) -> Result<AggregateStepId> {
        self.agg_open_collated(name, arity, false, "BINARY")
    }

    fn agg_open_collated(
        &mut self,
        name: &str,
        arity: usize,
        distinct: bool,
        collation_name: &str,
    ) -> Result<AggregateStepId> {
        if !self.collations.has_collation(collation_name) {
            return Err(SqliteError::with_extended(
                sqliters_types::extended::SQLITE_ERROR_MISSING_COLLSEQ,
                format!("no such collation sequence: {collation_name}"),
            ));
        }

        let slot_val = if let Some(def) = self.functions.find_aggregate(name, arity) {
            let instance = catch_infallible_callback_panic(&def.name, || (def.factory)())?;
            OpenAccumulatorSlot::Custom {
                name: def.name.clone(),
                flags: def.flags,
                supports_window: def.supports_window,
                supports_inverse: !distinct && def.supports_inverse,
                distinct_seen: distinct.then(|| (collation_name.to_owned(), Vec::new())),
                instance,
            }
        } else {
            let upper = name.to_ascii_uppercase();
            let kind = match (upper.as_str(), arity) {
                ("COUNT", 0) => AggregateKind::CountStar,
                ("COUNT", 1) => AggregateKind::Count,
                ("SUM", 1) => AggregateKind::Sum,
                ("TOTAL", 1) => AggregateKind::Total,
                ("AVG", 1) => AggregateKind::Avg,
                ("MIN", 1) => AggregateKind::Min,
                ("MAX", 1) => AggregateKind::Max,
                ("GROUP_CONCAT", 1 | 2) | ("STRING_AGG", 2) => AggregateKind::GroupConcat,
                ("JSON_GROUP_ARRAY", 1) => AggregateKind::JsonGroupArray,
                ("JSONB_GROUP_ARRAY", 1) => AggregateKind::JsonbGroupArray,
                ("JSON_GROUP_OBJECT", 2) => AggregateKind::JsonGroupObject,
                ("JSONB_GROUP_OBJECT", 2) => AggregateKind::JsonbGroupObject,
                (
                    "COUNT" | "SUM" | "TOTAL" | "AVG" | "MIN" | "MAX" | "GROUP_CONCAT"
                    | "STRING_AGG" | "JSON_GROUP_ARRAY" | "JSONB_GROUP_ARRAY" | "JSON_GROUP_OBJECT"
                    | "JSONB_GROUP_OBJECT",
                    _,
                ) => {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        format!("wrong number of arguments to function {name}()"),
                    ));
                }
                _ if self.functions.has_aggregate_name(name) => {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        format!("wrong number of arguments to function {name}()"),
                    ));
                }
                _ => {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        format!("no such function: {name}"),
                    ));
                }
            };
            let builtin_coll = Collation::from_name(collation_name).unwrap_or(Collation::Binary);
            OpenAccumulatorSlot::Builtin {
                name: name.to_ascii_lowercase(),
                flags: kind.function_flags(),
                collation_name: collation_name.to_owned(),
                acc: Box::new(
                    AggregateAccumulator::new_with_collation(kind, distinct, builtin_coll)
                        .with_encoding(self.encoding),
                ),
            }
        };

        let slots = &mut self.progress.open_accumulators;
        if let Some((idx, empty)) = slots.iter_mut().enumerate().find(|(_, s)| s.is_none()) {
            *empty = Some(slot_val);
            Ok(AggregateStepId(idx))
        } else {
            let idx = slots.len();
            slots.push(Some(slot_val));
            Ok(AggregateStepId(idx))
        }
    }

    fn agg_supports_inverse(&self, id: AggregateStepId) -> bool {
        match self
            .progress
            .open_accumulators
            .get(id.0)
            .and_then(Option::as_ref)
        {
            Some(OpenAccumulatorSlot::Builtin { acc, .. }) => acc.supports_inverse(),
            Some(OpenAccumulatorSlot::Custom {
                supports_inverse, ..
            }) => *supports_inverse,
            None => false,
        }
    }

    fn agg_step(&mut self, id: AggregateStepId, args: &[RuntimeValue]) -> Result<()> {
        let collations = self.collations;
        let encoding = self.encoding;
        let Some(Some(slot)) = self.progress.open_accumulators.get_mut(id.0) else {
            return Err(SqliteError::misuse(
                "aggregate step on unopened accumulator",
            ));
        };
        match slot {
            OpenAccumulatorSlot::Builtin {
                flags,
                collation_name,
                acc,
                ..
            } => {
                // (OP_AggStep / OP_AggInverse pass the argument registers as they are: a
                // window function's arguments lose their subtypes earlier, in the ephemeral
                // table, unless it has SQLITE_SUBTYPE - see window.rs)
                let _ = flags;
                let filtered = args;
                let cname = collation_name.as_str();
                acc.step_rt_with_cmp(filtered, |a, b| match (a, b) {
                    (Value::Text(la), Value::Text(lb)) => {
                        collations.compare(cname, la, lb, encoding)
                    }
                    _ => Ok(a.cmp_sqlite_with_encoding(b, Collation::Binary, encoding)),
                })
            }
            OpenAccumulatorSlot::Custom {
                name,
                flags,
                distinct_seen,
                instance,
                ..
            } => {
                // (OP_AggStep / OP_AggInverse pass the argument registers as they are: a
                // window function's arguments lose their subtypes earlier, in the ephemeral
                // table, unless it has SQLITE_SUBTYPE - see window.rs)
                let _ = flags;
                let filtered = args;
                if let Some((cname, seen)) = distinct_seen
                    && let Some(first) = filtered.first()
                {
                    if first.value.is_null() {
                        return Ok(());
                    }
                    let mut dup = false;
                    for prev in seen.iter() {
                        let eq = match (&first.value, prev) {
                            (Value::Text(la), Value::Text(lb)) => {
                                collations.compare(cname, la, lb, encoding)?.is_eq()
                            }
                            (a, b) => a
                                .cmp_sqlite_with_encoding(b, Collation::Binary, encoding)
                                .is_eq(),
                        };
                        if eq {
                            dup = true;
                            break;
                        }
                    }
                    if dup {
                        return Ok(());
                    }
                    seen.push(first.value.clone());
                }
                let fn_name = name.as_str();
                catch_callback_panic(fn_name, || instance.step(filtered))
            }
        }
    }

    fn agg_value(&mut self, id: AggregateStepId) -> Result<RuntimeValue> {
        let strict = self.strict_subtype;
        let Some(Some(slot)) = self.progress.open_accumulators.get(id.0) else {
            return Err(SqliteError::misuse(
                "aggregate value on unopened accumulator",
            ));
        };
        match slot {
            OpenAccumulatorSlot::Builtin {
                name, flags, acc, ..
            } => {
                let rv = acc.value_rt()?;
                enforce_result_subtype_contract(name, *flags, strict, rv)
            }
            OpenAccumulatorSlot::Custom {
                name,
                flags,
                supports_window,
                instance,
                ..
            } => {
                if !*supports_window {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        format!("{name}() may not be used as a window function"),
                    ));
                }
                let fn_name = name.as_str();
                let rv = catch_callback_panic(fn_name, || instance.value())?;
                enforce_result_subtype_contract(name, *flags, strict, rv)
            }
        }
    }

    fn agg_inverse(&mut self, id: AggregateStepId, args: &[RuntimeValue]) -> Result<()> {
        let Some(Some(slot)) = self.progress.open_accumulators.get_mut(id.0) else {
            return Err(SqliteError::misuse(
                "aggregate inverse on unopened accumulator",
            ));
        };
        match slot {
            OpenAccumulatorSlot::Builtin { flags, acc, .. } => {
                // (OP_AggStep / OP_AggInverse pass the argument registers as they are: a
                // window function's arguments lose their subtypes earlier, in the ephemeral
                // table, unless it has SQLITE_SUBTYPE - see window.rs)
                let _ = flags;
                let filtered = args;
                acc.inverse_rt(filtered)
            }
            OpenAccumulatorSlot::Custom {
                name,
                flags,
                supports_inverse,
                instance,
                ..
            } => {
                if !*supports_inverse {
                    return Err(SqliteError::misuse(
                        "aggregate accumulator does not support inverse",
                    ));
                }
                // (OP_AggStep / OP_AggInverse pass the argument registers as they are: a
                // window function's arguments lose their subtypes earlier, in the ephemeral
                // table, unless it has SQLITE_SUBTYPE - see window.rs)
                let _ = flags;
                let filtered = args;
                let fn_name = name.as_str();
                catch_callback_panic(fn_name, || instance.inverse(filtered))
            }
        }
    }

    fn agg_finalize(&mut self, id: AggregateStepId) -> Result<RuntimeValue> {
        let strict = self.strict_subtype;
        let Some(slot_opt) = self.progress.open_accumulators.get_mut(id.0) else {
            return Err(SqliteError::misuse(
                "aggregate finalize on unopened accumulator",
            ));
        };
        let Some(slot) = slot_opt.take() else {
            return Err(SqliteError::misuse(
                "aggregate finalize on unopened accumulator",
            ));
        };
        match slot {
            OpenAccumulatorSlot::Builtin {
                name, flags, acc, ..
            } => {
                let rv = acc.finalize_rt()?;
                enforce_result_subtype_contract(&name, flags, strict, rv)
            }
            OpenAccumulatorSlot::Custom {
                name,
                flags,
                mut instance,
                ..
            } => {
                let rv = catch_callback_panic(&name, || instance.finalize())?;
                enforce_result_subtype_contract(&name, flags, strict, rv)
            }
        }
    }
}

/// Logical origin of a single physical row mutation passing through the shared mutation pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationOrigin {
    TopLevelInsert,
    TopLevelUpdate,
    TopLevelDelete,
    UpsertDoUpdate,
    ReplaceConflictDelete,
    FkCascadeDelete,
    FkActionUpdate,
}

/// Snapshot of a table row's `rowid` (`0` for `WITHOUT ROWID` tables) and logical column values.
#[derive(Debug, Clone, PartialEq)]
pub struct MutationRow {
    pub rowid: i64,
    pub values: Vec<Value>,
}

/// Structured row-mutation descriptor routed through the shared DML / `UPSERT` / `OR REPLACE` /
/// foreign-key mutation pipeline.
#[derive(Debug, Clone, PartialEq)]
pub struct MutationContext {
    pub db_id: DatabaseId,
    pub table_name: String,
    pub origin: MutationOrigin,
    pub old_row: Option<MutationRow>,
    pub new_row: Option<MutationRow>,
    pub excluded_row: Option<MutationRow>,
    pub effective_conflict: ConflictAction,
    pub emit_update_hook: bool,
    pub invalidate_blobs: bool,
}

/// Connection-level row-mutation event dispatcher (Phase 3 metadata core, Phase 4 trigger hookup,
/// Phase 6 `update_hook` and incremental `Blob` invalidation).
#[derive(Default)]
pub struct MutationPipeline {
    trace_enabled: bool,
    events: Vec<MutationContext>,
    update_hook: Option<UpdateHookCallback>,
}

impl std::fmt::Debug for MutationPipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MutationPipeline")
            .field("trace_enabled", &self.trace_enabled)
            .field("events_len", &self.events.len())
            .field("has_update_hook", &self.update_hook.is_some())
            .finish()
    }
}

impl MutationPipeline {
    /// Creates an idle mutation pipeline with tracing disabled.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets or clears the connection `update_hook` (`sqlite3_update_hook`).
    pub fn set_update_hook(&mut self, hook: Option<UpdateHookCallback>) {
        self.update_hook = hook;
    }

    /// Returns `true` if a connection `update_hook` is currently registered.
    #[inline]
    pub fn has_update_hook(&self) -> bool {
        self.update_hook.is_some()
    }

    /// Enables or disables recording of [`MutationContext`] descriptors for inspection/testing.
    #[inline]
    pub fn set_trace_enabled(&mut self, enabled: bool) {
        self.trace_enabled = enabled;
        if !enabled {
            self.events.clear();
        }
    }

    /// Returns `true` if mutation trace recording is currently active.
    #[inline]
    pub fn is_trace_enabled(&self) -> bool {
        self.trace_enabled
    }

    /// Drains and returns all recorded [`MutationContext`] events since the last call.
    #[inline]
    pub fn take_events(&mut self) -> Vec<MutationContext> {
        std::mem::take(&mut self.events)
    }

    /// Current number of buffered [`MutationContext`] trace events.
    #[inline]
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Returns `true` when no [`MutationContext`] trace events are buffered.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Truncates uncommitted trace events on statement/savepoint/transaction rollback.
    #[inline]
    pub fn truncate(&mut self, len: usize) {
        self.events.truncate(len);
    }

    /// Clears all buffered trace events (e.g., on full transaction rollback when opened inside tx).
    #[inline]
    pub fn clear(&mut self) {
        self.events.clear();
    }

    /// Dispatches a completed physical row mutation through the shared event boundary.
    #[inline]
    pub fn dispatch(&mut self, ctx: MutationContext) {
        if self.trace_enabled {
            self.events.push(ctx);
        }
    }

    /// `db->xUpdateCallback(db->pUpdateArg, op, zDb, zTbl, iRowid)`, called by the port of
    /// C's virtual machine (`OP_Insert`, `OP_Delete`).
    pub fn invoke_update_hook(&mut self, op: RowMutationOp, db_name: &str, table: &str, rowid: i64) -> Result<()> {
        if let Some(cb) = self.update_hook.as_mut() {
            catch_infallible_callback_panic("update_hook", || cb(op, db_name, table, rowid))?;
        }
        Ok(())
    }

    /// Dispatches a completed physical row mutation, recording trace metadata and invoking any
    /// registered `sqlite3_update_hook` when `ctx.emit_update_hook` is true.
    pub fn dispatch_with_db_name(&mut self, ctx: MutationContext, db_name: &str) -> Result<()> {
        let emit_hook = ctx.emit_update_hook;
        let op_and_rowid = if emit_hook && self.update_hook.is_some() {
            match ctx.origin {
                MutationOrigin::TopLevelInsert => ctx
                    .new_row
                    .as_ref()
                    .map(|r| (RowMutationOp::Insert, r.rowid)),
                MutationOrigin::TopLevelUpdate
                | MutationOrigin::UpsertDoUpdate
                | MutationOrigin::FkActionUpdate => ctx
                    .new_row
                    .as_ref()
                    .map(|r| (RowMutationOp::Update, r.rowid)),
                MutationOrigin::TopLevelDelete
                | MutationOrigin::FkCascadeDelete
                | MutationOrigin::ReplaceConflictDelete => ctx
                    .old_row
                    .as_ref()
                    .map(|r| (RowMutationOp::Delete, r.rowid)),
            }
        } else {
            None
        };
        let table_name = if op_and_rowid.is_some() {
            Some(ctx.table_name.clone())
        } else {
            None
        };
        if self.trace_enabled {
            self.events.push(ctx);
        }
        if let (Some((op, rowid)), Some(tbl_name), Some(cb)) =
            (op_and_rowid, table_name, self.update_hook.as_mut())
        {
            catch_infallible_callback_panic("update_hook", || cb(op, db_name, &tbl_name, rowid))?;
        }
        Ok(())
    }
}
