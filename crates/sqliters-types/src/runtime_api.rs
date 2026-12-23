//! Cross-phase runtime value and execution-service contracts (`DatabaseId`, `RuntimeValue`,
//! `FunctionFlags`, `AggregateStepId`, `RowMutationOp`, and `ExecutionServices`).
//!
//! This module lives in `sqliters-types` with **zero** dependency on `Btree`, `Pager`, `VdbeVm`,
//! or `Connection`, enabling both `sqliters-vdbe` and `sqliters-core` to share a single execution
//! service boundary without introducing reverse crate edges.

use std::any::Any;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt;
use std::ops::{BitAnd, BitOr, BitOrAssign};
use std::sync::Arc;

use crate::error::{ErrorCode, Result, SqliteError};
use crate::value::{TextEncoding, Value};

/// Maximum number of attached databases per connection (`SQLITE_MAX_ATTACHED` in `sqliteLimit.h`).
pub const SQLITE_MAX_ATTACHED: usize = 10;

/// Total database slot capacity (`0: main`, `1: temp`, `2..=11: attached`).
pub const MAX_DB_SLOTS: usize = 2 + SQLITE_MAX_ATTACHED;

/// Logical database slot index (`iDb` in SQLite `db->aDb[iDb]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct DatabaseId(pub usize);

impl DatabaseId {
    /// Slot `0`: primary database (`main`).
    pub const MAIN: Self = Self(0);

    /// Slot `1`: temporary database (`temp`).
    pub const TEMP: Self = Self(1);

    /// Returns the raw zero-based slot index.
    #[inline]
    pub const fn index(self) -> usize {
        self.0
    }

    /// Returns `true` if this identifier refers to `main` (`0`).
    #[inline]
    pub const fn is_main(self) -> bool {
        self.0 == 0
    }

    /// Returns `true` if this identifier refers to `temp` (`1`).
    #[inline]
    pub const fn is_temp(self) -> bool {
        self.0 == 1
    }

    /// Returns `true` if this identifier refers to an attached database slot (`2..=11`).
    #[inline]
    pub const fn is_attached(self) -> bool {
        self.0 >= 2 && self.0 < MAX_DB_SLOTS
    }
}

/// Owned payload of `sqlite3_result_pointer`. Both the tag and Rust type must match a lookup.
#[derive(Clone)]
pub struct RuntimePointer(Arc<RuntimePointerData>);

struct RuntimePointerData {
    tag: &'static str,
    payload: Box<dyn Any + Send + Sync>,
}

impl RuntimePointer {
    /// A pointer of type `tag` to `payload` (`sqlite3_bind_pointer()`).
    pub fn new<T: Any + Send + Sync>(tag: &'static str, payload: T) -> Self {
        Self(Arc::new(RuntimePointerData { tag, payload: Box::new(payload) }))
    }

    pub fn downcast_ref<T: Any>(&self, tag: &str) -> Option<&T> {
        if self.0.tag == tag {
            self.0.payload.downcast_ref()
        } else {
            None
        }
    }
}

impl fmt::Debug for RuntimePointer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuntimePointer").field("tag", &self.0.tag).finish_non_exhaustive()
    }
}

impl PartialEq for RuntimePointer {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// External bytes supplied through `sqlite3_result_text` or `sqlite3_result_text16`.
#[doc(hidden)]
pub struct OwnedResultText {
    bytes: Vec<u8>,
    encoding: TextEncoding,
    destructor: Option<Box<dyn FnOnce(Vec<u8>) + Send + Sync>>,
}

impl OwnedResultText {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn encoding(&self) -> TextEncoding {
        self.encoding
    }
}

impl fmt::Debug for OwnedResultText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedResultText")
            .field("encoding", &self.encoding)
            .field("len", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

impl Drop for OwnedResultText {
    fn drop(&mut self) {
        if let Some(destructor) = self.destructor.take() {
            destructor(std::mem::take(&mut self.bytes));
        }
    }
}

/// Ephemeral SQL value with the [`Value`] storage class and its in-flight `subtype` tag
/// (`Mem.eSubtype` / `MEM_Subtype` in `sqlite/src/vdbeInt.h`). A typed pointer is SQL NULL.
///
/// `subtype` is **never** persisted into SQLite Format 3 records, B-trees, or sorter keys;
/// reading from disk or sorter records always yields `subtype == 0`.
#[derive(Debug)]
pub struct RuntimeValue {
    pub value: Value,
    pub subtype: u8,
    pointer: Option<RuntimePointer>,
    owned_text: Option<Box<OwnedResultText>>,
    raw_utf8_text: Option<Arc<Vec<u8>>>,
    from_bind: bool,
}

impl Clone for RuntimeValue {
    fn clone(&self) -> Self {
        // sqlite3VdbeMemCopy copies text bytes without transferring their external owner.
        Self {
            value: self.value.clone(),
            subtype: self.subtype,
            pointer: self.pointer.clone(),
            owned_text: None,
            raw_utf8_text: self.raw_utf8_text.clone(),
            from_bind: self.from_bind,
        }
    }
}

impl PartialEq for RuntimeValue {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value && self.subtype == other.subtype && self.pointer == other.pointer
    }
}

impl Default for RuntimeValue {
    #[inline]
    fn default() -> Self {
        Self::null()
    }
}

impl RuntimeValue {
    /// Constructs a plain runtime value with `subtype == 0`.
    #[inline]
    pub const fn plain(value: Value) -> Self {
        Self {
            value, subtype: 0, pointer: None, owned_text: None, raw_utf8_text: None, from_bind: false,
        }
    }

    /// Constructs a runtime value truncating `subtype` to its low 8 bits (`(subtype & 0xff) as u8`),
    /// matching `sqlite3_result_subtype` (`sqlite/src/vdbeapi.c:579`).
    #[inline]
    pub const fn with_subtype(value: Value, subtype: u32) -> Self {
        Self {
            value,
            subtype: (subtype & 0xff) as u8,
            pointer: None,
            owned_text: None,
            raw_utf8_text: None,
            from_bind: false,
        }
    }

    /// Marks a runtime value read from a bound parameter register (`MEM_FromBind`).
    #[doc(hidden)]
    #[inline]
    pub fn set_from_bind(&mut self, from_bind: bool) {
        self.from_bind = from_bind;
    }

    /// Returns whether the current value retains its SQL parameter origin.
    #[inline]
    pub fn is_from_bind(&self) -> bool {
        self.from_bind
    }

    /// Builds a UTF-8 SQL TEXT value while retaining bytes that a Rust String cannot hold.
    #[doc(hidden)]
    pub fn from_utf8_text(bytes: Vec<u8>) -> Self {
        match String::from_utf8(bytes) {
            Ok(text) => Self::plain(Value::Text(text)),
            Err(error) => {
                let bytes = error.into_bytes();
                let mut result = Self::plain(Value::Text(String::from_utf8_lossy(&bytes).into_owned()));
                result.raw_utf8_text = Some(Arc::new(bytes));
                result
            }
        }
    }

    /// Returns the retained bytes only while they still describe the publicly mutable value.
    #[doc(hidden)]
    pub fn raw_utf8_text(&self) -> Option<&[u8]> {
        let bytes = self.raw_utf8_text.as_deref()?;
        let Value::Text(text) = &self.value else { return None };
        let mut remaining = text.as_bytes();
        for chunk in bytes.utf8_chunks() {
            remaining = remaining.strip_prefix(chunk.valid().as_bytes())?;
            if !chunk.invalid().is_empty() {
                remaining = remaining.strip_prefix("\u{fffd}".as_bytes())?;
            }
        }
        remaining.is_empty().then_some(bytes.as_slice())
    }

    /// The value as `sqlite3_value_text()` gives it: TEXT that is not valid UTF-8 keeps its bytes
    /// ([`Value::RawText`]).
    pub fn value_with_raw_text(&self) -> Value {
        self.raw_utf8_text().map_or_else(|| self.value.clone(), |b| Value::RawText(b.to_vec()))
    }

    /// Converts a non-NULL UTF-8 expression operand to the bytes used by `||` and `hex()`.
    #[doc(hidden)]
    pub fn utf8_expr_bytes(&self) -> Option<Cow<'_, [u8]>> {
        match &self.value {
            Value::Null => None,
            Value::Text(text) => Some(Cow::Borrowed(self.raw_utf8_text().unwrap_or(text.as_bytes()))),
            Value::Blob(bytes) => Some(Cow::Borrowed(bytes)),
            other => Some(Cow::Owned(other.to_text_lossy().into_bytes())),
        }
    }

    /// Constructs a text result and takes ownership of the external allocation.
    #[doc(hidden)]
    pub fn with_owned_text(
        bytes: Vec<u8>,
        encoding: TextEncoding,
        destructor: impl FnOnce(Vec<u8>) + Send + Sync + 'static,
    ) -> Self {
        let owner = Box::new(OwnedResultText {
            bytes,
            encoding,
            destructor: Some(Box::new(destructor)),
        });
        let mut value = Self::plain(Value::Text(encoding.decode_bytes(owner.bytes())));
        value.owned_text = Some(owner);
        value
    }

    #[doc(hidden)]
    pub fn take_owned_text(&mut self) -> Option<Box<OwnedResultText>> {
        self.owned_text.take()
    }

    /// Produces the SQL column of a result row without releasing an external text owner.
    #[doc(hidden)]
    #[inline]
    pub fn take_result_value(&mut self) -> Value {
        if self.owned_text.is_some() {
            // SQLite keeps the register and its owner alive while SQLITE_ROW is visible.
            self.value.clone()
        } else {
            std::mem::take(self).value
        }
    }

    #[doc(hidden)]
    pub fn release_owned_text_for_encoding(&mut self, encoding: TextEncoding) {
        if self.owned_text.as_ref().is_some_and(|owner| owner.encoding() != encoding) {
            self.owned_text = None;
        }
    }

    /// Creates a typed pointer that has the SQL storage class NULL.
    pub fn with_pointer<T: Any + Send + Sync>(tag: &'static str, payload: T) -> Self {
        Self::from_pointer(RuntimePointer(Arc::new(RuntimePointerData {
            tag,
            payload: Box::new(payload),
        })))
    }

    /// Rebuilds a runtime value from a pointer already held by the execution engine.
    pub fn from_pointer(pointer: RuntimePointer) -> Self {
        Self {
            value: Value::Null,
            subtype: b'p',
            pointer: Some(pointer),
            owned_text: None,
            raw_utf8_text: None,
            from_bind: false,
        }
    }

    /// Returns the pointer carried by this value when its SQL representation still permits it.
    pub fn pointer(&self) -> Option<&RuntimePointer> {
        if self.subtype == b'p' && matches!(self.value, Value::Null) {
            self.pointer.as_ref()
        } else {
            None
        }
    }

    /// Constructs a plain `NULL` runtime value (`subtype == 0`).
    #[inline]
    pub const fn null() -> Self {
        Self::plain(Value::Null)
    }

    /// Clears `subtype` to `0` in place (`OP_ClrSubtype`).
    #[inline]
    pub fn clear_subtype(&mut self) {
        self.subtype = 0;
        self.pointer = None;
    }

    /// Consumes `self` and returns a copy with `subtype == 0`.
    #[inline]
    pub fn without_subtype(mut self) -> Self {
        self.clear_subtype();
        self
    }

    /// Returns `true` if `self.subtype != 0`.
    #[inline]
    pub const fn has_subtype(&self) -> bool {
        self.subtype != 0
    }
}

impl From<Value> for RuntimeValue {
    #[inline]
    fn from(value: Value) -> Self {
        Self::plain(value)
    }
}

impl From<RuntimeValue> for Value {
    #[inline]
    fn from(rv: RuntimeValue) -> Self {
        rv.value
    }
}

/// Scalar/aggregate/window function property bitflags (`sqlite.h.in` `SQLITE_DETERMINISTIC`..`SQLITE_RESULT_SUBTYPE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FunctionFlags(pub u32);

impl FunctionFlags {
    pub const NONE: Self = Self(0);
    /// Function always produces the same output for identical inputs (`SQLITE_DETERMINISTIC`).
    pub const DETERMINISTIC: Self = Self(0x0000_0800);
    /// Function may only be invoked from top-level SQL (`SQLITE_DIRECTONLY`).
    pub const DIRECTONLY: Self = Self(0x0008_0000);
    /// Function inspects incoming argument subtypes via `sqlite3_value_subtype` (`SQLITE_SUBTYPE`).
    pub const SUBTYPE: Self = Self(0x0010_0000);
    /// Function has no side effects and is safe inside untrusted schemas (`SQLITE_INNOCUOUS`).
    pub const INNOCUOUS: Self = Self(0x0020_0000);
    /// Function is permitted to set result subtypes via `sqlite3_result_subtype` (`SQLITE_RESULT_SUBTYPE`).
    pub const RESULT_SUBTYPE: Self = Self(0x0100_0000);
    /// Aggregate orders its first argument internally and accepts `WITHIN GROUP (ORDER BY ...)` (`SQLITE_SELFORDER1`).
    pub const SELF_ORDER1: Self = Self(0x0200_0000);

    #[inline]
    pub const fn contains(self, flag: Self) -> bool {
        (self.0 & flag.0) == flag.0
    }

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub const fn without(self, flag: Self) -> Self {
        Self(self.0 & !flag.0)
    }
}

impl BitOr for FunctionFlags {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        self.union(rhs)
    }
}

impl BitOrAssign for FunctionFlags {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for FunctionFlags {
    type Output = Self;

    #[inline]
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

/// Owned handle identifying an in-flight aggregate or window accumulator instance managed by an
/// [`ExecutionServices`] implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AggregateStepId(pub usize);

/// Row-level DML operation kind for mutation/trigger/hook pipelines (`SQLITE_INSERT`, `SQLITE_UPDATE`, `SQLITE_DELETE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RowMutationOp {
    Insert,
    Update,
    Delete,
}

/// Storage-independent row mutation notification metadata passed to [`ExecutionServices::on_row_mutation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowMutationEvent<'a> {
    pub db: DatabaseId,
    pub db_name: &'a str,
    pub table_name: &'a str,
    pub op: RowMutationOp,
    pub rowid: i64,
}

/// Strips incoming argument subtypes when invoking a function whose [`FunctionFlags`] lacks
/// [`FunctionFlags::SUBTYPE`] (`sqlite/src/vdbe.c` `OP_Function` `SQLITE_SUBTYPE` check).
#[inline]
pub fn strip_unsubscribed_subtypes<'a>(
    flags: FunctionFlags,
    args: &'a [RuntimeValue],
    scratch: &'a mut Vec<RuntimeValue>,
) -> &'a [RuntimeValue] {
    if flags.contains(FunctionFlags::SUBTYPE) || args.iter().all(|a| a.subtype == 0) {
        args
    } else {
        scratch.clear();
        scratch.extend(args.iter().cloned().map(RuntimeValue::without_subtype));
        scratch.as_slice()
    }
}

/// Enforces `SQLITE_STRICT_SUBTYPE` (`sqlite/src/vdbeapi.c:568-575`): if a scalar function returns
/// `subtype != 0` without [`FunctionFlags::RESULT_SUBTYPE`] while `strict_subtype` is enabled,
/// fails with `ErrorCode::Error` `"misuse of sqlite3_result_subtype() by <func>()"`.
#[inline]
pub fn enforce_result_subtype_contract(
    func_name: &str,
    flags: FunctionFlags,
    strict_subtype: bool,
    result: RuntimeValue,
) -> Result<RuntimeValue> {
    if result.subtype != 0
        && result.pointer().is_none()
        && !flags.contains(FunctionFlags::RESULT_SUBTYPE)
        && strict_subtype
    {
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("misuse of sqlite3_result_subtype() by {func_name}()"),
        ));
    }
    Ok(result)
}

/// Storage-independent runtime execution services shared by compiled VDBE programs and the
/// relational interpreter (`InterruptHandle`, progress handler ticks, scalar/aggregate/window
/// invocation, fallible collations, and row-mutation hook notifications).
pub trait ExecutionServices {
    /// Checks whether execution has been interrupted (`sqlite3_interrupt` / `AtomicBool`),
    /// returning `Err(ErrorCode::Interrupt)` if interrupted.
    fn check_interrupted(&mut self) -> Result<()>;

    /// Advances the logical progress counter by one unit and invokes any configured progress
    /// callback (`sqlite3_progress_handler`).
    fn tick_progress(&mut self) -> Result<()>;

    /// Invokes a scalar SQL function with ephemeral [`RuntimeValue`] arguments and returns its
    /// [`RuntimeValue`] output after enforcing `FunctionFlags::SUBTYPE` input filtering and
    /// `FunctionFlags::RESULT_SUBTYPE` strict validation.
    fn call_scalar(&mut self, name: &str, args: &[RuntimeValue]) -> Result<RuntimeValue>;

    /// Calls a scalar registered to receive its statement's auxiliary data.
    #[doc(hidden)]
    fn call_scalar_with_auxiliary_data(
        &mut self,
        _name: &str,
        _args: &[RuntimeValue],
        _auxiliary_data: &mut crate::function_aux::FunctionAuxData<'_>,
    ) -> Option<Result<RuntimeValue>> {
        None
    }

    /// Calls a scalar in a streaming read with an on-demand clock shared by this VM step.
    #[doc(hidden)]
    fn call_scalar_with_step_clock(
        &mut self,
        name: &str,
        args: &[RuntimeValue],
        _clock: &mut dyn FnMut() -> i64,
    ) -> Result<RuntimeValue> {
        self.call_scalar(name, args)
    }

    /// Compares two UTF-8 strings under the named collation sequence (`BINARY`, `NOCASE`, `RTRIM`,
    /// or user-registered collation).
    fn compare_collated(
        &mut self,
        collation_name: &str,
        left: &str,
        right: &str,
    ) -> Result<Ordering>;

    /// Whether `SQLITE_STRICT_SUBTYPE` enforcement is active (default `true` in SQLite 3.54.1).
    #[inline]
    fn strict_subtype(&self) -> bool {
        true
    }

    /// Opens a stateful aggregate or window accumulator instance.
    fn agg_open(&mut self, name: &str, _arity: usize) -> Result<AggregateStepId> {
        Err(SqliteError::new(
            ErrorCode::Error,
            format!("no such function: {name}"),
        ))
    }

    /// Opens a stateful aggregate or window accumulator instance with explicit `DISTINCT` and
    /// collation metadata.
    fn agg_open_collated(
        &mut self,
        name: &str,
        arity: usize,
        _distinct: bool,
        _collation_name: &str,
    ) -> Result<AggregateStepId> {
        self.agg_open(name, arity)
    }

    /// Returns `true` if the open accumulator `id` supports O(1) sliding-frame row removal via
    /// [`Self::agg_inverse`] (`xInverse != NULL` in SQLite `FuncDef`).
    fn agg_supports_inverse(&self, _id: AggregateStepId) -> bool {
        false
    }

    /// Feeds one row of arguments into an open aggregate/window accumulator (`xStep`).
    fn agg_step(&mut self, _id: AggregateStepId, _args: &[RuntimeValue]) -> Result<()> {
        Err(SqliteError::misuse(
            "aggregate step on unopened accumulator",
        ))
    }

    /// Reads the current window value without consuming accumulator state (`xValue`).
    fn agg_value(&mut self, _id: AggregateStepId) -> Result<RuntimeValue> {
        Err(SqliteError::misuse(
            "aggregate value on unopened accumulator",
        ))
    }

    /// Removes a departing window frame row from an open accumulator (`xInverse`).
    fn agg_inverse(&mut self, _id: AggregateStepId, _args: &[RuntimeValue]) -> Result<()> {
        Err(SqliteError::misuse(
            "aggregate inverse on unopened accumulator",
        ))
    }

    /// Finalizes and releases an open aggregate/window accumulator (`xFinal`).
    fn agg_finalize(&mut self, _id: AggregateStepId) -> Result<RuntimeValue> {
        Err(SqliteError::misuse(
            "aggregate finalize on unopened accumulator",
        ))
    }

    /// Notifies registered row-mutation hooks (`sqlite3_update_hook` / invalidators).
    fn on_row_mutation(&mut self, _event: RowMutationEvent<'_>) -> Result<()> {
        Ok(())
    }

    /// Returns a direct reference to the connection interrupt flag when no live progress handler
    /// callback is installed, allowing tight VDBE loops to poll interrupts inline without vtable
    /// dispatch on every instruction.
    #[inline]
    fn fast_interrupt_and_no_progress(&self) -> Option<&std::sync::atomic::AtomicBool> {
        None
    }

    /// Batch-records `ticks` logical progress steps when no progress handler callback is installed.
    #[inline]
    fn add_ticks_without_handler(&mut self, _ticks: u64) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_id_slots_and_helpers() {
        assert_eq!(DatabaseId::default(), DatabaseId::MAIN);
        assert_eq!(DatabaseId::MAIN.index(), 0);
        assert_eq!(DatabaseId::TEMP.index(), 1);
        assert!(DatabaseId::MAIN.is_main());
        assert!(!DatabaseId::MAIN.is_temp());
        assert!(!DatabaseId::MAIN.is_attached());
        assert!(DatabaseId::TEMP.is_temp());
        assert!(DatabaseId(2).is_attached());
        assert!(DatabaseId(11).is_attached());
        assert!(!DatabaseId(12).is_attached());
        assert_eq!(MAX_DB_SLOTS, 12);
    }

    #[test]
    fn runtime_value_subtype_mask_and_helpers() {
        let plain = RuntimeValue::from(Value::Text("abc".to_owned()));
        assert_eq!(plain.subtype, 0);
        assert!(!plain.has_subtype());

        let masked = RuntimeValue::with_subtype(Value::Text("{}".to_owned()), 0x14A);
        assert_eq!(masked.subtype, 0x4A);
        assert!(masked.has_subtype());

        let mut cleared = masked.clone();
        cleared.clear_subtype();
        assert_eq!(cleared.subtype, 0);
        assert_eq!(masked.without_subtype().subtype, 0);
    }

    #[test]
    fn subtype_contract_stripping_and_strict_enforcement() {
        let args = vec![
            RuntimeValue::with_subtype(Value::Text("{}".to_owned()), 74),
            RuntimeValue::plain(Value::Integer(1)),
        ];
        let mut scratch = Vec::new();
        let stripped =
            strip_unsubscribed_subtypes(FunctionFlags::DETERMINISTIC, &args, &mut scratch);
        assert_eq!(stripped[0].subtype, 0);
        assert_eq!(stripped[0].value, Value::Text("{}".to_owned()));

        let preserved = strip_unsubscribed_subtypes(
            FunctionFlags::DETERMINISTIC | FunctionFlags::SUBTYPE,
            &args,
            &mut scratch,
        );
        assert_eq!(preserved[0].subtype, 74);

        let bad = enforce_result_subtype_contract(
            "bad_fn",
            FunctionFlags::DETERMINISTIC,
            true,
            RuntimeValue::with_subtype(Value::Text("x".to_owned()), 74),
        )
        .unwrap_err();
        assert_eq!(bad.code, ErrorCode::Error);
        assert_eq!(
            bad.message,
            "misuse of sqlite3_result_subtype() by bad_fn()"
        );

        let ok = enforce_result_subtype_contract(
            "good_fn",
            FunctionFlags::RESULT_SUBTYPE,
            true,
            RuntimeValue::with_subtype(Value::Text("x".to_owned()), 74),
        )
        .unwrap();
        assert_eq!(ok.subtype, 74);
    }
}
