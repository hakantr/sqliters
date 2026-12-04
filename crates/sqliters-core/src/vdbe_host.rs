//! The connection as the port of C's virtual machine sees it (`sqliters_vdbe::vdbe`).
//!
//! Every statement goes to C's path first: the program of `sqliters-codegen` runs on the port
//! of C's virtual machine. A statement the generator or the machine cannot handle yet still
//! falls back to the old engine executor; those fallbacks are being removed one by one
//! (`docs/YOL_HARITASI.md`, phase 1).
//! - `SQLITERS_VDBE_TRACE` prints `vm: machine :: <sql>` or `vm: fallback: <reason> :: <sql>` on
//!   stderr for every prepared statement.
//! - `SQLITERS_ROUTE_STATS` counts the statements that ran on the engine, by fallback reason
//!   ([`route_stats`]); the Tcl test runner prints the counts at the end of a run.
//! - `SQLITERS_NO_ENGINE` (a measurement switch for removing the engine, phase 1): a step that
//!   ran on the engine fails with "engine fallback: <reason>", so every test that still needs
//!   the engine shows up as a failure. Implies `SQLITERS_ROUTE_STATS`.

use std::sync::{Arc, atomic::AtomicI32};

use sqliters_btree::Btree;
use sqliters_codegen::PrepareResult;
use sqliters_codegen::sqliteint::PartialIndexBinding;
use sqliters_pager::{JournalMode, LockingMode, PagerOpenOptions, TransactionState};
use sqliters_types::DatabaseKind;
use sqliters_syntax::{BinaryOp, SelectStmt, Stmt};
use sqliters_types::{
    AggregateStepId, Collation, DatabaseId, ErrorCode, ExecutionServices, Result, RuntimeValue, SqliteError, TextEncoding, Value,
};
use sqliters_vdbe::vdbe::{
    ApplicationSortCollations, COLTYPE_ANY, COLTYPE_BLOB, COLTYPE_CUSTOM, COLTYPE_INT, COLTYPE_INTEGER, COLTYPE_REAL, COLTYPE_TEXT, TableColRt, TableRt, Vdbe,
    VdbeHost, unsupported_reason,
};
use sqliters_vdbe::vdbeaux::{COLNAME_NAME, FuncDef, KEYINFO_ORDER_DESC, Program, VdbeOp};
use sqliters_vdbe::vdbemem::{CollRt, Mem};
use sqliters_vdbe::vdbeaux::{P4, P4Vtab};

use crate::ConnectionInner;
use crate::engine::{ExecContext, LimitBitwiseCounts, LimitBitwiseOperand, OrderLimitExpression};
use crate::db_set::{DatabaseSet, TempStoreMode};
use crate::execution_context::{CollationRegistry, ExecutionContext, FunctionRegistry, ProgressTracker};
use crate::schema::TableSchema;

/// True: statements the generator and the machine support completely are executed by the
/// machine. Only in-crate tests can still force the engine (`ForceMachine`), until the engine
/// is removed (phase 1.12).
pub(crate) fn exec_switch_on() -> bool {
    #[cfg(test)]
    if let Some(on) = FORCE.with(std::cell::Cell::get) {
        return on;
    }
    true
}

thread_local! {
    /// An override of the process switch for statements prepared on the test thread.
    #[cfg(test)]
    static FORCE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// Number of statements the machine has run on this thread.
    static RUNS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Overrides the switch on the calling thread until dropped (tests).
#[cfg(test)]
#[must_use]
pub(crate) struct ForceMachine {
    previous: Option<bool>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

#[cfg(test)]
impl ForceMachine {
    pub(crate) fn on() -> Self {
        Self::set(true)
    }

    pub(crate) fn off() -> Self {
        Self::set(false)
    }

    fn set(on: bool) -> Self {
        Self {
            previous: FORCE.with(|f| f.replace(Some(on))),
            _thread: std::marker::PhantomData,
        }
    }
}

#[cfg(test)]
impl Drop for ForceMachine {
    fn drop(&mut self) {
        FORCE.with(|f| f.set(self.previous));
    }
}

/// Number of statements the machine has run on the calling thread (tests).
#[cfg(test)]
pub(crate) fn machine_runs() -> u64 {
    RUNS.with(std::cell::Cell::get)
}

fn trace_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SQLITERS_VDBE_TRACE").is_some())
}

fn route_stats_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SQLITERS_ROUTE_STATS").is_some() || no_engine())
}

/// `SQLITERS_NO_ENGINE`: a step that ran on the engine fails (see the module documentation).
pub(crate) fn no_engine() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SQLITERS_NO_ENGINE").is_some())
}

thread_local! {
    /// The last fallback reason traced on this thread (only with `SQLITERS_ROUTE_STATS`).
    static LAST_FALLBACK: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Statements that ran on the engine, by fallback reason (only with `SQLITERS_ROUTE_STATS`).
static ROUTE_STATS: std::sync::Mutex<std::collections::BTreeMap<String, u64>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// The fallback reason recorded since the last call (and clears it), when route statistics are
/// on.
pub(crate) fn take_fallback_reason() -> Option<String> {
    if !route_stats_on() {
        return None;
    }
    LAST_FALLBACK.with(|r| r.borrow_mut().take())
}

/// True when route statistics are collected (`SQLITERS_ROUTE_STATS`).
pub(crate) fn route_stats_enabled() -> bool {
    route_stats_on()
}

/// Counts one statement that ran on the engine for `reason`.
pub(crate) fn note_engine_statement(reason: &str, sql: &str) {
    if let Ok(mut stats) = ROUTE_STATS.lock() {
        *stats.entry(reason.to_owned()).or_insert(0) += 1;
    }
    // (SQLITERS_ROUTE_SQL: each statement that ran on the engine, for finding the cause)
    static SQL_ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *SQL_ON.get_or_init(|| std::env::var_os("SQLITERS_ROUTE_SQL").is_some()) {
        let first: String = sql.chars().take(160).map(|c| if c == '\n' { ' ' } else { c }).collect();
        eprintln!("route-sql\t{reason}\t{first}");
    }
}

/// Statements that ran on the engine since the process started, by fallback reason, most
/// frequent first (empty unless `SQLITERS_ROUTE_STATS` is set).
pub fn route_stats() -> Vec<(String, u64)> {
    let mut out: Vec<(String, u64)> = ROUTE_STATS
        .lock()
        .map(|s| s.iter().map(|(k, v)| (k.clone(), *v)).collect())
        .unwrap_or_default();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

thread_local! {
    /// (route statistics) C's code generator rejected the statement with an error since the
    /// last `take_c_compile_error`: the statement fails with C's error, the engine runs nothing
    static C_COMPILE_ERROR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// See [`C_COMPILE_ERROR`].
pub(crate) fn take_c_compile_error() -> bool {
    C_COMPILE_ERROR.with(|c| c.replace(false))
}

fn trace(what: &str, sql: &str) {
    if route_stats_on() && what.starts_with("fallback") {
        LAST_FALLBACK.with(|r| *r.borrow_mut() = Some(what.to_owned()));
    }
    if route_stats_on() && what.starts_with("machine: C compile error") {
        C_COMPILE_ERROR.with(|c| c.set(true));
    }
    if trace_on() {
        let first: String = sql.chars().take(200).map(|c| if c == '\n' { ' ' } else { c }).collect();
        eprintln!("vm: {what} :: {first}");
    }
}

/// The program the machine runs for a read statement, `None` when the statement stays on the
/// engine's execution path (always, when the switch is off); `Err`: C's compile error (the
/// error of `sqlite3_prepare`, as for a statement that writes).
pub(crate) fn machine_program(
    inner: &ConnectionInner,
    stmt: Option<&Stmt>,
    raw_sql: &str,
    n_param: usize,
) -> Result<Option<Arc<Program>>> {
    machine_program_with_prepare(inner, stmt, raw_sql, n_param, None, None)
}

pub(crate) fn machine_program_with_prepare(
    inner: &ConnectionInner,
    stmt: Option<&Stmt>,
    raw_sql: &str,
    n_param: usize,
    bound_values: Option<&[Value]>,
    prepared: Option<Box<Program>>,
) -> Result<Option<Arc<Program>>> {
    if !exec_switch_on() {
        return Ok(None);
    }
    if matches!(stmt, Some(Stmt::Pragma { schema: Some(schema), name, value: Some(_) })
        if schema.eq_ignore_ascii_case("main") && name.eq_ignore_ascii_case("quick_check"))
    {
        let (result, _, _) = crate::cgen::c_prepare_quiet(inner, raw_sql);
        return match result {
            PrepareResult::Program(program)
                if program.read_only && program.btree_mask == 1 && program.n_var as usize == n_param
                    && unsupported_reason(&program).is_none() =>
            {
                Ok(Some(Arc::new(*program)))
            }
            // (pragma.c: sqlite3LocateTable() of the argument failed - "no such table:
            // main.<name>", the database's own name - the error of the prepare)
            PrepareResult::Error { code, message, offset } => Err(SqliteError::with_extended(code, message)
                .with_offset(if offset >= 0 { offset as usize } else { SqliteError::NO_OFFSET })),
            _ => Ok(None),
        };
    }
    read_machine_program(inner, stmt, raw_sql, n_param, ReadMachineScope::Standard, bound_values, prepared)
}

/// A SELECT that reads a virtual table: the planner of C's code generator talks to the
/// modules (xBestIndex with every term where.c offers, LIMIT / OFFSET terms, IN handled
/// at once, the right-hand values) and the machine runs its program.
pub(crate) fn virtual_table_read_program(
    inner: &ConnectionInner,
    stmt: Option<&Stmt>,
    raw_sql: &str,
    n_param: usize,
    bound_values: Option<&[Value]>,
    prepared: Option<Box<Program>>,
) -> Result<Option<Arc<Program>>> {
    read_machine_program(inner, stmt, raw_sql, n_param, ReadMachineScope::Standard, bound_values, prepared)
}

fn has_two_named_sort_collations(op: &VdbeOp) -> bool {
    matches!(&op.p4, P4::KeyInfo(key) if key.a_coll.iter().flatten()
        .filter(|coll| Collation::from_name(&coll.name).is_none()).nth(1).is_some())
}

pub(crate) fn custom_sort_policy_matches(
    inner: &ConnectionInner, program: &Program, stmt: Option<&Stmt>, require_snapshot: bool,
) -> bool {
    if program.binary_sort_column.is_some() {
        let Some(Stmt::Select(select)) = stmt else { return false };
        return !inner.authorizer.is_some()
            && crate::engine::binary_sort_order_collation(select, &inner.db_set, &inner.collations)
                .is_some_and(|(_, table, _, _)| program.fallible_limit_sort_open.is_some()
                    || binary_file_sort_policy(inner, table, program.worker_file_sort));
    }
    if program.nonnegative_sort_limit_parameter.is_some() {
        return !inner.authorizer.is_some() && matches!(stmt, Some(Stmt::Select(select))
            if crate::engine::bound_prefix_ge_top_n(select, &inner.db_set, &inner.collations).is_some());
    }
    if let Some(open) = program.fallible_limit_sort_open {
        !inner.authorizer.is_some() && match stmt {
            Some(Stmt::Select(select)) if matches!(&select.body.head,
                sqliters_syntax::SelectCore::Select { selection: Some(_), .. })
                || program.a_op.get(open).is_some_and(has_two_named_sort_collations) => {
                crate::engine::custom_limit_order_collation(select, &inner.db_set, &inner.collations).is_some()
            }
            _ => true,
        }
    } else if let Some(open) = program.fallible_file_sort_open {
        // The literal concat sorter is the only file sorter that accepts OP_Concat.
        if program.btree_mask == 1 << DatabaseId::TEMP.index()
            || program.a_op.iter().any(|op| op.opcode == sqliters_vdbe::opcodes::OP_Concat)
        {
            return literal_concat_sort_order(inner, stmt)
                .is_some_and(|(db, _, _, _, _)| program.btree_mask == 1 << db.index());
        }
        let Some(op) = program.a_op.get(open) else { return false };
        let P4::KeyInfo(key) = &op.p4 else { return false };
        let collation = key.a_coll.first().and_then(Option::as_deref).map(|coll| coll.name.as_str());
        let has_named_pair = has_two_named_sort_collations(op);
        if has_named_pair && !program.worker_file_sort {
            return matches!(stmt, Some(Stmt::Select(select)) if serial_builtin_sort_order(inner, select).is_some());
        }
        (!has_named_pair && registered_serial_file_sort_policy(inner, stmt, collation))
            || (op.p3 == 0
                && (has_named_pair || collation.is_some_and(|name| {
                    crate::engine::registered_worker_order_collation(name, &inner.collations)
                }))
                && registered_worker_file_sort(inner, stmt, require_snapshot))
    } else {
        true
    }
}

fn binary_sort_uses_workers(inner: &ConnectionInner, table: &TableSchema) -> bool {
    (1..=sqliters_codegen::consts::SQLITE_MAX_WORKER_THREADS).contains(&inner.db_set.worker_threads_limit)
        && !inner.db_set.temp_store().is_memory()
        && if inner.collations.get_custom("BINARY").is_some() {
            inner.effective_encoding() != TextEncoding::Utf8 || inner.collations.has_infallible_registration("BINARY")
        } else {
            table.without_rowid
        }
}

fn binary_file_sort_policy(inner: &ConnectionInner, table: &TableSchema, with_workers: bool) -> bool {
    let workers = binary_sort_uses_workers(inner, table);
    if workers || inner.collations.get_custom("BINARY").is_some() {
        with_workers == workers
    } else {
        !with_workers && file_sort_policy(inner, Some("BINARY"))
    }
}

fn file_sort_policy(inner: &ConnectionInner, collation: Option<&str>) -> bool {
    !inner.authorizer.is_some() && inner.db_set.worker_threads_limit == 0
        && match inner.db_set.temp_store() {
            TempStoreMode::File => true,
            TempStoreMode::Default => matches!(
                collation.and_then(Collation::from_name), Some(Collation::NoCase | Collation::RTrim)),
            TempStoreMode::Memory => false,
        }
}

fn registered_serial_file_sort_policy(
    inner: &ConnectionInner, stmt: Option<&Stmt>, collation: Option<&str>,
) -> bool {
    file_sort_policy(inner, collation)
        || (!inner.authorizer.is_some() && inner.db_set.worker_threads_limit == 0
            && inner.db_set.temp_store() == TempStoreMode::Default
            && matches!(stmt, Some(Stmt::Select(select))
                if crate::engine::default_named_nulls_last_sort(select, &inner.db_set, &inner.collations)))
}

fn serial_builtin_sort_order<'a>(
    inner: &'a ConnectionInner, select: &'a SelectStmt,
) -> Option<(ApplicationSortCollations<'a>, &'a TableSchema, bool)> {
    if inner.authorizer.is_some() {
        return None;
    }
    let order = crate::engine::registered_file_order_collation(select, &inner.db_set, &inner.collations, false)?;
    let (_, name) = order.0.stock?;
    if inner.db_set.worker_threads_limit > 0 && !inner.db_set.temp_store().is_memory()
        && inner.collations.has_infallible_registration(name)
    {
        return None;
    }
    Some(order)
}

pub(crate) fn registered_worker_file_sort(
    inner: &ConnectionInner, stmt: Option<&Stmt>, require_snapshot: bool,
) -> bool {
    !inner.authorizer.is_some()
        && ((inner.db_set.worker_threads_limit > 0
                && matches!(stmt, Some(Stmt::Select(select)) if select.limit.is_none()
                    && crate::engine::binary_sort_order_collation(select, &inner.db_set, &inner.collations)
                        .is_some_and(|(_, table, _, _)| binary_sort_uses_workers(inner, table))))
            || crate::engine::registered_worker_file_sort(
                stmt, &inner.db_set, &inner.collations, require_snapshot,
            ))
}

pub(crate) fn custom_sort_read_program(
    inner: &ConnectionInner, stmt: Option<&Stmt>, sql: &str, n_param: usize,
) -> Option<Arc<Program>> {
    custom_limit_sort_read_program(inner, stmt, sql, n_param)
        .or_else(|| custom_file_sort_read_program(inner, stmt, sql, n_param))
}

/// Validate the startup operands of the numeric LIMIT expression.
#[allow(non_upper_case_globals)]
fn limit_expression_program_ops(program: &Program, open: usize, expression: OrderLimitExpression) -> Option<Vec<usize>> {
    use sqliters_vdbe::opcodes::*;
    let parameter = match expression {
        OrderLimitExpression::UnaryParameter(index) => Some(index),
        _ => None,
    };
    let mixed_bitwise = match expression {
        OrderLimitExpression::ConstantArithmetic { bitwise, .. } => bitwise,
        _ => LimitBitwiseCounts::default(),
    };
    let bitwise_opcode = match expression {
        OrderLimitExpression::ConstantBitwise { operator: BinaryOp::BitAnd, .. }
        | OrderLimitExpression::BoundBitwise { operator: BinaryOp::BitAnd, .. } => Some(OP_BitAnd),
        OrderLimitExpression::ConstantBitwise { operator: BinaryOp::BitOr, .. }
        | OrderLimitExpression::BoundBitwise { operator: BinaryOp::BitOr, .. } => Some(OP_BitOr),
        OrderLimitExpression::ConstantBitwise { operator: BinaryOp::ShiftLeft, .. } => Some(OP_ShiftLeft),
        OrderLimitExpression::ConstantBitwise { operator: BinaryOp::ShiftRight, .. } => Some(OP_ShiftRight),
        _ => None,
    };
    let (constant_opcode, add_or_subtract, multiply, divide, remainder, outer_negation) = match expression {
        OrderLimitExpression::ConstantArithmetic { operator, add_or_subtract, multiply, divide, remainder, outer_negation, .. } => {
            let opcode = match operator {
                BinaryOp::Add => OP_Add,
                BinaryOp::Subtract => OP_Subtract,
                BinaryOp::Multiply => OP_Multiply,
                BinaryOp::Divide => OP_Divide,
                BinaryOp::Remainder => OP_Remainder,
                BinaryOp::BitAnd => OP_BitAnd,
                BinaryOp::BitOr => OP_BitOr,
                _ => return None,
            };
            (Some(opcode), add_or_subtract, multiply, divide, remainder, outer_negation)
        }
        OrderLimitExpression::ConstantBitwise { outer_negation, .. } => {
            let opcode = if outer_negation { OP_Subtract } else { bitwise_opcode? };
            (Some(opcode), false, false, false, false, outer_negation)
        }
        OrderLimitExpression::BoundBitwise { outer_negation, .. } => {
            let opcode = if outer_negation { OP_Subtract } else { bitwise_opcode? };
            (Some(opcode), false, false, false, false, outer_negation)
        }
        _ => (None, false, false, false, false, false),
    };
    let ops = &program.a_op;
    let pc = open + 1;
    let load = ops.get(pc)?;
    if load.opcode == OP_Integer && expression == OrderLimitExpression::UnaryLiteral {
        // C folds signed 32-bit integer expressions into a single load.
        return Some(Vec::new());
    }
    let register = match (load.opcode, parameter) {
        (OP_Int64 | OP_Real, None) if constant_opcode.is_none() => load.p2,
        (OP_Variable, Some(index)) if usize::try_from(load.p1).ok() == Some(index) && load.p3 == 0 => load.p2,
        (OP_Subtract, _) if constant_opcode.is_none() => load.p3,
        (opcode, None) if constant_opcode == Some(opcode) => load.p3,
        _ => return None,
    };
    let [coerce, check] = ops.get(pc + 1..pc + 3)? else { return None };
    if register <= 0 || load.p5 != 0
        || coerce.opcode != OP_MustBeInt || coerce.p1 != register || coerce.p2 != 0
        || coerce.p3 != 0 || coerce.p5 != 0 || check.opcode != OP_IfNot || check.p1 != register
        || !ops.get(usize::try_from(check.p2).ok()?).is_some_and(|op| op.opcode == OP_Halt)
    {
        return None;
    }
    match load.opcode {
        OP_Int64 | OP_Variable => return Some(Vec::new()),
        OP_Real => return Some(vec![pc]),
        _ => {}
    }

    let init = ops.first().filter(|op| op.opcode == OP_Init)?;
    let startup = usize::try_from(init.p2).ok()?;
    let [transaction, constants @ .., back] = ops.get(startup..)? else { return None };
    if transaction.opcode != OP_Transaction || back.opcode != OP_Goto || back.p2 as usize != open {
        return None;
    }

    if let OrderLimitExpression::BoundBitwise { left, right, outer_negation, .. } = expression {
        let mut allowed = vec![pc];
        let (bitwise, inputs_end) = if outer_negation {
            if load.p2 <= 0 || load.p1 <= 0 {
                return None;
            }
            let opcode = bitwise_opcode?;
            let source = |register| constants.iter().enumerate().rev().find(|(_, op)| {
                let output = if op.opcode == opcode { op.p3 } else { op.p2 };
                output == register
            });
            let (_, zero) = source(load.p2)?;
            let (position, bitwise) = source(load.p1)?;
            // C loads the two startup operands into distinct registers, even when they share a bind index.
            if zero.opcode != OP_Integer || zero.p1 != 0 || zero.p3 != 0
                || bitwise.opcode != opcode || bitwise.p1 == bitwise.p2
            {
                return None;
            }
            allowed.push(startup + 1 + position);
            (bitwise, position)
        } else {
            (load, constants.len())
        };
        if bitwise.p2 <= 0 || bitwise.p1 <= 0
            || constants.iter().enumerate().any(|(position, op)| {
                op.p5 != 0 || (position != inputs_end
                    && !matches!(op.opcode, OP_Integer | OP_Int64 | OP_Variable))
            })
        {
            return None;
        }
        for (register, operand) in [(bitwise.p2, left), (bitwise.p1, right)] {
            let source = constants[..inputs_end].iter().rev().find(|op| op.p2 == register)?;
            let matches = match operand {
                LimitBitwiseOperand::Parameter(index) => source.opcode == OP_Variable && source.p3 == 0
                    && usize::try_from(source.p1).ok() == Some(index),
                LimitBitwiseOperand::Integer(integer) => match source.opcode {
                    OP_Integer => source.p3 == 0 && i64::from(source.p1) == integer,
                    OP_Int64 => sqliters_vdbe::vdbeaux::int32_to_64(source.p1, source.p3) == integer,
                    _ => false,
                },
            };
            if !matches {
                return None;
            }
        }
        return Some(allowed);
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Operand {
        Zero,
        Literal,
        Parameter,
    }
    // The LIMIT can use its own parameter and numeric loads. Other bindings
    // cannot enter the calculation, including as a unary zero operand.
    let mut registers = std::collections::BTreeMap::new();
    let mut allowed = Vec::new();
    let zero_counts = LimitBitwiseCounts::default();
    let arithmetic = |op: &VdbeOp, registers: &std::collections::BTreeMap<i32, (Operand, LimitBitwiseCounts)>| {
        if op.p3 <= 0 || op.p5 != 0 {
            return None;
        }
        let &(left, left_bitwise) = registers.get(&op.p2)?;
        let &(right, right_bitwise) = registers.get(&op.p1)?;
        let constant_operands = left != Operand::Parameter && right != Operand::Parameter;
        let mixed_operator = match op.opcode {
            OP_BitAnd if mixed_bitwise.and != 0 => Some(BinaryOp::BitAnd),
            OP_BitOr if mixed_bitwise.or != 0 => Some(BinaryOp::BitOr),
            _ => None,
        };
        let operand = match op.opcode {
            OP_Add | OP_Subtract if add_or_subtract && constant_operands => Some(Operand::Literal),
            OP_Multiply if multiply && constant_operands => Some(Operand::Literal),
            OP_Divide if divide && constant_operands => Some(Operand::Literal),
            OP_Remainder if remainder && constant_operands => Some(Operand::Literal),
            OP_BitAnd | OP_BitOr | OP_ShiftLeft | OP_ShiftRight
                if constant_operands && (bitwise_opcode == Some(op.opcode) || mixed_operator.is_some()) => Some(Operand::Literal),
            OP_Subtract if left == Operand::Zero => Some(match right {
                Operand::Parameter => Operand::Parameter,
                Operand::Zero | Operand::Literal => Operand::Literal,
            }),
            _ => None,
        }?;
        // A shared startup register contributes its expression to each input that reads it.
        Some((operand, left_bitwise.for_operation(right_bitwise, mixed_operator)?))
    };
    for (address, op) in (startup + 1..).zip(constants) {
        match op.opcode {
            OP_Integer => { registers.insert(op.p2, (if op.p1 == 0 { Operand::Zero } else { Operand::Literal }, zero_counts)); }
            OP_Int64 => { registers.insert(op.p2, (Operand::Literal, zero_counts)); }
            OP_Real if op.p5 == 0 => {
                registers.insert(op.p2, (Operand::Literal, zero_counts));
                allowed.push(address);
            }
            OP_Add | OP_Subtract | OP_Multiply | OP_Divide | OP_Remainder | OP_BitAnd | OP_BitOr | OP_ShiftLeft | OP_ShiftRight => {
                let operand = arithmetic(op, &registers)?;
                registers.insert(op.p3, operand);
                allowed.push(address);
            }
            OP_Variable if parameter.is_some_and(|index| usize::try_from(op.p1).ok() == Some(index))
                && op.p3 == 0 && op.p5 == 0 => {
                registers.insert(op.p2, (Operand::Parameter, zero_counts));
            }
            OP_Variable => { registers.remove(&op.p2); }
            _ => return None,
        }
    }
    if outer_negation && registers.get(&load.p2) != Some(&(Operand::Zero, zero_counts)) {
        return None;
    }
    let expected = if parameter.is_some() { Operand::Parameter } else { Operand::Literal };
    if arithmetic(load, &registers) != Some((expected, mixed_bitwise)) {
        return None;
    }
    allowed.push(pc);
    for (opcode, count) in [(OP_BitAnd, mixed_bitwise.and), (OP_BitOr, mixed_bitwise.or)] {
        if count != 0 && allowed.iter().filter(|&&address| ops[address].opcode == opcode).count() > count {
            return None;
        }
    }
    Some(allowed)
}

/// A plain ORDER BY with LIMIT uses a private index rather than the full sorter.
#[allow(non_upper_case_globals)]
fn custom_limit_sort_read_program(
    inner: &ConnectionInner, stmt: Option<&Stmt>, sql: &str, n_param: usize,
) -> Option<Arc<Program>> {
    use sqliters_vdbe::opcodes::*;
    let Some(Stmt::Select(select)) = stmt else { return None };
    if inner.authorizer.is_some() {
        return None;
    }
    let (names, table, binary_slot, nonnegative_limit_parameter) = if let Some((names, table, _, slot)) =
        crate::engine::binary_sort_order_collation(select, &inner.db_set, &inner.collations)
    {
        if !crate::engine::simple_order_limit(select.limit.as_ref()?, true) {
            return None;
        }
        (names, table, Some(slot), None)
    } else if let Some((names, table)) =
        crate::engine::custom_limit_order_collation(select, &inner.db_set, &inner.collations)
    {
        (names, table, None, None)
    } else {
        let (names, table, parameter) =
            crate::engine::bound_prefix_ge_top_n(select, &inner.db_set, &inner.collations)?;
        (names, table, None, Some(parameter))
    };
    let sqliters_syntax::SelectCore::Select { selection, .. } = &select.body.head else { return None; };
    let filtered = selection.is_some();
    // The admitted compound filter contains one primary-key prefix equality.
    let prefix_threshold_jump = match selection {
        Some(sqliters_syntax::Expr::Binary { op: sqliters_syntax::BinaryOp::And, right, .. }) => {
            Some(match right.as_ref() {
                sqliters_syntax::Expr::Binary { op: sqliters_syntax::BinaryOp::Ge, .. } => OP_Lt,
                sqliters_syntax::Expr::Binary { op: sqliters_syntax::BinaryOp::Lt, .. } => OP_Ge,
                _ => return None,
            })
        }
        _ => None,
    };
    let prefix_equality = prefix_threshold_jump.is_some() || matches!(selection, Some(sqliters_syntax::Expr::Binary {
        op: sqliters_syntax::BinaryOp::Eq, ..
    }));
    let expanded = filtered || names.second.is_some() || binary_slot.is_some();
    let PrepareResult::Program(mut program) = crate::cgen::c_prepare(inner, sql).0 else {
        return None;
    };
    if !program.read_only || program.explain != 0 || program.btree_mask != 1
        || !program.p_program.is_empty() || program.n_var as usize != n_param
    {
        return None;
    }
    let encoding = inner.effective_encoding();
    let open = sqliters_vdbe::vdbe::custom_limit_sort_open(&program, names, encoding as u8)?;
    let mut reads = program.a_op.iter().filter(|op| op.opcode == OP_OpenRead);
    let read = reads.next()?;
    let sort = &program.a_op[open];
    if reads.next().is_some() || read.p1 == sort.p1 || read.p2 != table.root_pgno as i32 || read.p3 != 0
        || (expanded && !matches!(&sort.p4, P4::KeyInfo(key) if usize::from(key.n_key_field) == select.order_by.len()))
    {
        return None;
    }
    if table.without_rowid {
        binary_without_rowid_sort_table(&inner.db_set, encoding, read)
            .filter(|table| (binary_slot.is_none() && !prefix_equality) || table.has_strict_integer_without_rowid_key())?;
    } else if !matches!(read.p4, P4::Int32(_)) {
        return None;
    }
    if prefix_equality {
        // C's equality hint pairs a one-field seek with its adjacent upper bound.
        let mut steps = program.a_op.iter().enumerate()
            .filter(|(_, op)| op.opcode == OP_Next && op.p1 == read.p1);
        let (step_pc, next) = steps.next()?;
        let bound_pc = usize::try_from(next.p2).ok()?;
        let seek_pc = bound_pc.checked_sub(1)?;
        let seek = program.a_op.get(seek_pc)?;
        let bound = program.a_op.get(bound_pc)?;
        let end = step_pc + 1;
        if !table.without_rowid || read.p5 != sqliters_codegen::consts::OPFLAG_SEEKEQ as u16
            || steps.next().is_some() || next.p5 != 0 || bound_pc >= step_pc
            || seek.opcode != OP_SeekGE || bound.opcode != OP_IdxGT || seek.p3 != bound.p3
            || [seek, bound].iter().any(|op| op.p1 != read.p1 || op.p2 as usize != end)
            || !program.a_op.get(end).is_some_and(|op| op.opcode == OP_Sort && op.p1 == sort.p1)
        {
            return None;
        }
        if let Some(jump) = prefix_threshold_jump {
            let [column, comparison] = program.a_op.get(bound_pc + 1..bound_pc + 3)? else { return None; };
            if column.opcode != OP_Column || column.p1 != read.p1 || column.p5 != 0
                || column.p2 < table.without_rowid_pk_cols.len() as i32 || column.p2 >= table.columns.len() as i32
                || comparison.opcode != jump || comparison.p3 != column.p3 || comparison.p2 as usize != step_pc
            {
                return None;
            }
        }
    }
    let limit = select.limit.as_ref()?;
    let coerced_limit = crate::engine::coercible_order_limit(limit);
    let expression_ops = if let Some(expression) = crate::engine::order_limit_expression(limit) {
        limit_expression_program_ops(&program, open, expression)?
    } else {
        Vec::new()
    };
    if !program.a_op.iter().enumerate().all(|(pc, op)| match op.opcode {
        OP_Init | OP_Integer | OP_Int64 | OP_Variable | OP_MustBeInt
        | OP_OffsetLimit | OP_IfNot | OP_IfNotZero | OP_IfPos | OP_AddImm
        | OP_MakeRecord | OP_ResultRow | OP_Goto | OP_Halt | OP_OpenRead => true,
        OP_OpenEphemeral => pc == open,
        OP_Real | OP_Add | OP_Subtract | OP_Multiply | OP_Divide | OP_Remainder | OP_BitAnd | OP_BitOr | OP_ShiftLeft | OP_ShiftRight if expression_ops.contains(&pc) => true,
        // Match the literal load and coercion for the LIMIT register, before any OFFSET.
        OP_Real | OP_String8 => {
            let literal_matches = match (op.opcode, coerced_limit) {
                (OP_Real, Some(sqliters_syntax::Expr::Float(value))) => {
                    sqliters_vdbe::vdbeaux::int32_to_64(op.p1, op.p3) as u64 == value.to_bits()
                }
                (OP_String8, Some(sqliters_syntax::Expr::String(text))) => {
                    op.p1 == 0 && op.p3 == 0
                        && matches!(&op.p4, P4::Dynamic(bytes) if bytes == text.as_bytes())
                }
                _ => false,
            };
            literal_matches && pc == open + 1 && op.p2 > 0 && op.p5 == 0
                && program.a_op.get(pc + 1).is_some_and(|next| {
                    next.opcode == OP_MustBeInt && next.p1 == op.p2
                        && next.p2 == 0 && next.p3 == 0 && next.p5 == 0
                })
        },
        OP_Transaction => op.p1 == 0 && op.p2 == 0,
        OP_Rewind | OP_Rowid => op.p1 == read.p1,
        OP_Column | OP_Next => op.p1 == read.p1 || op.p1 == sort.p1,
        OP_Sequence | OP_Last | OP_IdxLE | OP_Delete | OP_IdxInsert | OP_Sort => op.p1 == sort.p1,
        OP_Null => expanded && op.p1 == 0 && op.p2 > 0 && op.p3 == 0 && op.p5 == 0,
        _ => filtered && sqliters_vdbe::vdbe::is_integer_order_filter_op(op, read, encoding as u8),
    }) {
        return None;
    }
    program.fallible_limit_sort_open = Some(open);
    program.nonnegative_sort_limit_parameter = nonnegative_limit_parameter;
    program.binary_sort_column = binary_slot;
    trace("machine: custom LIMIT sorter", sql);
    Some(Arc::new(*program))
}

pub(crate) fn custom_file_sort_read_program(
    inner: &ConnectionInner, stmt: Option<&Stmt>, sql: &str, n_param: usize,
) -> Option<Arc<Program>> {
    literal_concat_sort_program(inner, stmt, sql, n_param)
        .or_else(|| file_sort_read_program(inner, stmt, sql, n_param, false))
}

fn literal_concat_sort_order<'a>(
    inner: &'a ConnectionInner, stmt: Option<&'a Stmt>,
) -> Option<(DatabaseId, &'a str, &'a TableSchema, usize, bool)> {
    use sqliters_syntax::{BinaryOp, ColumnRef, Expr, ResultColumn, SelectCore, TableOrSubquery};

    if inner.authorizer.is_some() || inner.db_set.worker_threads_limit != 0
        || inner.db_set.temp_store() != TempStoreMode::Default
    {
        return None;
    }
    let Some(Stmt::Select(select)) = stmt else { return None };
    if select.limit.is_some() || !select.ctes.is_empty() || !select.body.compounds.is_empty() {
        return None;
    }
    let SelectCore::Select {
        distinct: false, projection, from: Some(from), selection: None,
        group_by, having: None, windows,
    } = &select.body.head else { return None };
    let TableOrSubquery::Table { name, table_args: None, alias: None, indexed_by: None } =
        &from.head else { return None };
    if !from.joins.is_empty() || !group_by.is_empty() || !windows.is_empty() {
        return None;
    }
    let (db @ (DatabaseId::MAIN | DatabaseId::TEMP), table) =
        inner.db_set.find_user_table_in_set(name)? else { return None };
    if table.without_rowid || table.columns.iter().any(|column| column.generated.is_some()) {
        return None;
    }

    let [ResultColumn::Expr {
        expr: Expr::Collate { expr, collation }, alias: Some(alias), ..
    }] = projection.as_slice() else { return None };
    let Expr::Binary { op: BinaryOp::Concat, left, right } = expr.as_ref() else { return None };
    let [order] = select.order_by.as_slice() else { return None };
    let column = match (left.as_ref(), right.as_ref()) {
        (Expr::Column(column), Expr::String(literal)) | (Expr::String(literal), Expr::Column(column))
            if !literal.is_empty() => column,
        _ => return None,
    };
    let ColumnRef { table: None, schema: None, column: source, .. } = column else { return None };
    let Expr::Column(ColumnRef { table: None, schema: None, column: key, .. }) = &order.expr
        else { return None };
    if !key.eq_ignore_ascii_case(alias)
        || Collation::from_name(collation).is_some() || !inner.collations.has_collation(collation)
    {
        return None;
    }
    let (source, _) = table.find_column(source)?;
    let main_covering_order = db == DatabaseId::MAIN
        && source == 0 && !order.desc && order.nulls_last.is_none();
    Some((db, collation, table, source, main_covering_order))
}

#[allow(non_upper_case_globals)]
fn literal_concat_sort_program(
    inner: &ConnectionInner, stmt: Option<&Stmt>, sql: &str, n_param: usize,
) -> Option<Arc<Program>> {
    use sqliters_vdbe::opcodes::*;

    let (db, name, table, source, main_covering_order) = literal_concat_sort_order(inner, stmt)?;
    let PrepareResult::Program(mut program) = crate::cgen::c_prepare(inner, sql).0 else {
        return None;
    };
    let db_index = db.index();
    if !program.read_only || program.explain != 0 || program.btree_mask != 1 << db_index
        || !program.p_program.is_empty() || program.n_var as usize != n_param
    {
        return None;
    }
    let names = ApplicationSortCollations { first: name, second: None, stock: None };
    let encoding = inner.effective_encoding() as u8;
    let open = sqliters_vdbe::vdbe::custom_file_sort_open(&program, names, encoding, 1)?;
    let mut reads = program.a_op.iter().filter(|op| op.opcode == OP_OpenRead);
    let read = reads.next()?;
    let sort = &program.a_op[open];
    let mut pseudos = program.a_op.iter().filter(|op| op.opcode == OP_OpenPseudo);
    let pseudo = pseudos.next()?;
    if reads.next().is_some() || pseudos.next().is_some() || read.p3 != db_index as i32
        || read.p1 == sort.p1 || pseudo.p1 == read.p1 || pseudo.p1 == sort.p1
    {
        return None;
    }
    let indexes = &inner.db_set.slot(db)?.schema.indexes;
    match &read.p4 {
        P4::KeyInfo(read_key) if read_key.enc == encoding
            && (db == DatabaseId::TEMP || main_covering_order) => {
            let index = indexes.iter().find(|index| {
                index.root_pgno as i32 == read.p2 && index.table_name.eq_ignore_ascii_case(&table.name)
            })?;
            let [key] = index.columns.as_slice() else { return None };
            let index_collation = key.sort_order.collation_name();
            // Rewind/Next read the index in physical order without comparing keys.
            // For an application BINARY, require the supported bound ROWID key.
            let binary_index = main_covering_order
                && index_collation.eq_ignore_ascii_case("BINARY")
                && inner.collations.has_registration_comparator("BINARY")
                && (inner.collations.get_custom("BINARY").is_none()
                    || (!index.unique && key.expr.is_none() && key.sort_order.custom_collation.is_some()));
            if index.where_clause.is_some() || key.col_idx != Some(source)
                || key.sort_order.nulls_last != key.sort_order.desc
                || !(index_collation.eq_ignore_ascii_case(name) || binary_index)
            {
                return None;
            }
        }
        P4::Int32(1) if source == 0 && read.p2 == table.root_pgno as i32
            && !indexes.iter().any(|index| index.table_name.eq_ignore_ascii_case(&table.name)) => {}
        _ => return None,
    }

    if !program.a_op.iter().enumerate().all(|(pc, op)| match op.opcode {
        OP_Init | OP_String8 | OP_Concat | OP_MakeRecord | OP_ResultRow
        | OP_Goto | OP_Halt | OP_OpenRead | OP_OpenPseudo => true,
        OP_Transaction => op.p1 == db_index as i32 && op.p2 == 0,
        OP_Rewind | OP_Next => op.p1 == read.p1,
        OP_Column => (op.p1 == read.p1 || op.p1 == pseudo.p1) && op.p2 == 0,
        OP_SorterOpen => pc == open,
        OP_SorterInsert | OP_SorterSort | OP_SorterNext => op.p1 == sort.p1,
        OP_SorterData => op.p1 == sort.p1 && op.p3 == pseudo.p1,
        _ => false,
    }) {
        return None;
    }
    program.fallible_file_sort_open = Some(open);
    trace("machine: literal concat sorter", sql);
    Some(Arc::new(*program))
}

/// Keep the previous sorter VM until a replacement can inherit its statement counters.
pub(crate) fn mixed_stock_without_rowid_serial_sort_program(
    inner: &ConnectionInner, stmt: Option<&Stmt>, sql: &str, n_param: usize,
) -> Option<Arc<Program>> {
    let Some(Stmt::Select(select)) = stmt else { return None; };
    let (names, table, _, _) =
        crate::engine::binary_sort_order_collation(select, &inner.db_set, &inner.collations)?;
    if !table.without_rowid || names.stock.is_none() || inner.collations.get_custom("BINARY").is_some() {
        return None;
    }
    custom_file_sort_read_program(inner, stmt, sql, n_param)
}

pub(crate) fn registered_worker_file_sort_read_program(
    inner: &ConnectionInner, stmt: Option<&Stmt>, sql: &str, n_param: usize,
) -> Option<Arc<Program>> {
    file_sort_read_program(inner, stmt, sql, n_param, true)
}

#[allow(non_upper_case_globals)]
fn file_sort_read_program(
    inner: &ConnectionInner, stmt: Option<&Stmt>, sql: &str, n_param: usize, with_workers: bool,
) -> Option<Arc<Program>> {
    use sqliters_vdbe::opcodes::*;
    if with_workers && !registered_worker_file_sort(inner, stmt, true) {
        return None;
    }
    let Some(Stmt::Select(select)) = stmt else { return None };
    let (names, root, without_rowid, total, binary_slot) = if let Some((names, table, total, slot)) =
        crate::engine::binary_sort_order_collation(select, &inner.db_set, &inner.collations)
            .filter(|(_, table, _, _)| binary_file_sort_policy(inner, table, with_workers))
    {
        if inner.authorizer.is_some() || select.limit.is_some() {
            return None;
        }
        (names, table.root_pgno, table.without_rowid, total, Some(slot))
    } else if with_workers {
        let (names, table, total) =
            crate::engine::registered_file_order_collation(select, &inner.db_set, &inner.collations, true)?;
        (names, table.root_pgno, table.without_rowid, total, None)
    } else if let Some((names, table, total)) = serial_builtin_sort_order(inner, select) {
        (names, table.root_pgno, table.without_rowid, total, None)
    } else {
        let (name, root) =
            crate::engine::custom_file_order_collation(select, &inner.db_set, &inner.collations)?;
        if !registered_serial_file_sort_policy(inner, stmt, Some(name)) {
            return None;
        }
        (ApplicationSortCollations { first: name, second: None, stock: None }, root, false, false, None)
    };
    let PrepareResult::Program(mut program) = crate::cgen::c_prepare(inner, sql).0 else {
        return None;
    };
    if !program.read_only || program.explain != 0 || program.btree_mask != 1
        || !program.p_program.is_empty() || program.n_var as usize != n_param
    {
        return None;
    }
    let encoding = inner.effective_encoding();
    let max_key_fields = (if without_rowid { 3 } else { 2 }) + names.count() as u16 - 1;
    let open = sqliters_vdbe::vdbe::custom_file_sort_open(&program, names, encoding as u8, max_key_fields)?;
    let mut reads = program.a_op.iter().filter(|op| op.opcode == OP_OpenRead);
    let mut pseudos = program.a_op.iter().filter(|op| op.opcode == OP_OpenPseudo);
    let read = reads.next()?;
    let pseudo = pseudos.next()?;
    let sort = &program.a_op[open];
    if reads.next().is_some() || pseudos.next().is_some()
        || read.p1 == sort.p1 || pseudo.p1 == read.p1 || pseudo.p1 == sort.p1
        || read.p2 != root as i32 || read.p3 != 0
        || (with_workers && sort.p3 != 0)
    {
        return None;
    }
    if without_rowid {
        binary_without_rowid_sort_table(&inner.db_set, encoding, read)
            .filter(|table| binary_slot.is_none() || table.has_strict_integer_without_rowid_key())?;
    } else if !matches!(read.p4, P4::Int32(_)) {
        return None;
    }
    let has_integer_filter = with_workers
        && matches!(&select.body.head, sqliters_syntax::SelectCore::Select { selection: Some(_), .. });
    if !program.a_op.iter().enumerate().all(|(pc, op)| match op.opcode {
        OP_Init | OP_MakeRecord | OP_ResultRow | OP_Goto | OP_Halt
        | OP_OpenRead | OP_OpenPseudo => true,
        OP_Transaction => op.p1 == 0 && op.p2 == 0,
        OP_Rewind | OP_Rowid | OP_Next => op.p1 == read.p1,
        OP_Column => op.p1 == read.p1 || op.p1 == pseudo.p1,
        OP_SorterOpen => pc == open,
        OP_SorterInsert | OP_SorterSort | OP_SorterNext => op.p1 == sort.p1,
        OP_SorterData => op.p1 == sort.p1 && op.p3 == pseudo.p1,
        _ => has_integer_filter && sqliters_vdbe::vdbe::is_integer_order_filter_op(op, read, encoding as u8),
    }) {
        return None;
    }
    if with_workers || names.second.is_some() || binary_slot.is_some() {
        if !matches!(&sort.p4, P4::KeyInfo(key)
            if usize::from(key.n_key_field) == select.order_by.len())
        {
            return None;
        }
        if total {
            let eligible = if (without_rowid && binary_slot.is_some()) || Collation::from_name(names.first).is_none() {
                sqliters_vdbe::vdbe::is_worker_sort_with_named_collation(
                    &program, open, encoding, names, has_integer_filter,
                    |read, keys| has_worker_sort_table_key(&inner.db_set, encoding, read, keys),
                )
            } else {
                sqliters_vdbe::vdbe::is_worker_sort_with_collations(
                    &program, encoding, |_, _| false, |collation| collation.eq_ignore_ascii_case(names.first),
                )
            };
            if !eligible {
                return None;
            }
        }
    }
    program.worker_file_sort = with_workers;
    program.fallible_file_sort_open = Some(open);
    program.binary_sort_column = binary_slot;
    trace("machine: custom FILE sorter", sql);
    Some(Arc::new(*program))
}

fn has_declared_unique_sort_key(db_set: &DatabaseSet, root: u32, keys: &[VdbeOp]) -> bool {
    let schema = &db_set.main_slot().schema;
    if !schema.loaded || db_set.writable_schema_effective() {
        return false;
    }
    let Some(table) = schema.tables.iter().find(|table| table.root_pgno == root) else {
        return false;
    };
    // Generated columns can change the mapping from OP_Column to the declaration.
    if table.without_rowid || table.columns.iter().any(|column| column.generated.is_some()) {
        return false;
    }
    schema.indexes.iter().any(|index| {
        index.unique && index.root_pgno > 1 && index.where_clause.is_none()
            && index.table_name.eq_ignore_ascii_case(&table.name)
            && !index.columns.is_empty()
            && index.columns.iter().all(|part| {
                part.expr.is_none() && part.sort_order.collation == Collation::Binary
                    && part.sort_order.custom_collation.is_none()
                    && part.col_idx.is_some_and(|column| {
                        table.columns.get(column).is_some_and(|column| column.not_null.is_some())
                            && keys.iter().any(|key| usize::try_from(key.p2).ok() == Some(column))
                    })
            })
    })
}

fn has_worker_sort_table_key(db_set: &DatabaseSet, encoding: TextEncoding, read: &VdbeOp, keys: &[VdbeOp]) -> bool {
    let Ok(root) = u32::try_from(read.p2) else { return false };
    if matches!(read.p4, P4::Int32(_)) {
        return has_declared_unique_sort_key(db_set, root, keys);
    }
    binary_without_rowid_sort_table(db_set, encoding, read).is_some_and(|table| {
        let count = table.without_rowid_pk_cols.len();
        count == keys.len() && (0..count).all(|slot| {
            keys.iter().any(|key| usize::try_from(key.p2).ok() == Some(slot))
        })
    })
}

fn binary_without_rowid_sort_table<'a>(
    db_set: &'a DatabaseSet,
    encoding: TextEncoding,
    read: &VdbeOp,
) -> Option<&'a TableSchema> {
    let root = u32::try_from(read.p2).ok()?;
    let P4::KeyInfo(primary) = &read.p4 else { return None };
    let schema = &db_set.main_slot().schema;
    if !schema.loaded || db_set.writable_schema_effective() {
        return None;
    }
    let table = schema.tables.iter().find(|table| table.root_pgno == root && table.without_rowid)?;
    let fields = &table.without_rowid_pk_cols;
    let n_cols = table.columns.len();
    if usize::from(primary.n_key_field) != fields.len()
        || usize::from(primary.n_all_field) != n_cols || primary.enc != encoding as u8
        || primary.a_sort_flags.len() != n_cols || primary.a_coll.len() != n_cols
        || fields.len() > n_cols
        || primary.a_coll.iter().flatten().any(|coll| {
            !coll.name.eq_ignore_ascii_case("BINARY") || coll.enc != primary.enc
        })
        || table.columns.iter().any(|column| column.generated.is_some())
        || primary.a_sort_flags[fields.len()..].iter().any(|&flag| flag != 0)
    {
        return None;
    }
    let binary_primary_key = fields.iter().enumerate().all(|(slot, part)| {
        let flags = if part.sort_order.desc { KEYINFO_ORDER_DESC } else { 0 };
        part.expr.is_none() && part.sort_order.collation == Collation::Binary
            && part.sort_order.custom_collation.is_none() && primary.a_sort_flags[slot] == flags
            && part.col_idx.is_some_and(|column| {
                table.columns.get(column).is_some_and(|column| column.not_null.is_some())
                    && table.physical_record_slot(column) == slot
            })
    });
    binary_primary_key.then_some(table)
}

fn has_stock_sorter_collation(collations: &CollationRegistry, name: &str) -> bool {
    collations.has_registration_comparator(name) && collations.get_custom(name).is_none()
}

/// Admit only native table scans with a total ORDER BY key and stock collations.
pub(crate) fn worker_sort_read_program(
    inner: &ConnectionInner, stmt: Option<&Stmt>, sql: &str, n_param: usize, binary_serial_policy_changed: bool,
) -> Option<Arc<Program>> {
    let Some(Stmt::Select(select)) = stmt else { return None };
    let encoding = inner.effective_encoding();
    // The standard prepare handles UTF-8 ON unless a verified serial sort was
    // prepared before the connection enabled sorter workers.
    if (encoding == TextEncoding::Utf8 && exec_switch_on() && !binary_serial_policy_changed)
        || inner.db_set.worker_threads_limit <= 0 || inner.db_set.temp_store().is_memory()
        || (inner.db_set.worker_threads_limit > sqliters_codegen::consts::SQLITE_MAX_WORKER_THREADS
            && inner.db_set.sorter_mmap_limit() > 0)
        || inner.collations.get_custom("BINARY").is_some()
        || select.order_by.is_empty() || select.limit.is_some() || read_codegen_blocker(inner).is_some()
    {
        return None;
    }
    let PrepareResult::Program(program) = crate::cgen::c_prepare(inner, sql).0 else {
        return None;
    };
    if program.explain != 0 || program.n_var as usize != n_param
        || !sqliters_vdbe::vdbe::is_worker_sort_with_collations(
            &program, encoding,
            |read, keys| has_worker_sort_table_key(&inner.db_set, encoding, read, keys),
            |name| has_stock_sorter_collation(&inner.collations, name),
        )
    {
        return None;
    }
    trace("machine: worker sorter", sql);
    Some(Arc::new(*program))
}

/// A materialized legacy read cannot hold the page that C has at ResultRow. Use the
/// streaming machine for a single mapped b-tree when its program uses only the
/// cursor, projection, rowid-bound, count and binary sorter operations below.
#[allow(non_upper_case_globals)]
pub(crate) fn mapped_table_read_program(
    inner: &ConnectionInner,
    functions: &crate::execution_context::FunctionRegistry,
    stmt: Option<&Stmt>,
    sql: &str,
    n_param: usize,
) -> Option<Arc<Program>> {
    use sqliters_syntax::{Expr, SelectCore, TableOrSubquery};
    use sqliters_vdbe::opcodes::*;

    if inner.authorizer.is_some() {
        return None;
    }
    // The first attachment cannot move when another attachment is detached.
    let first_attached = DatabaseId(2);
    let attached_write = !inner.is_autocommit()
        && !inner.schema_changed_in_tx
        && inner.db_set.slot(first_attached).and_then(|slot| slot.btree.as_ref())
            .is_some_and(|bt| bt.pager().db_kind() == DatabaseKind::NamedDisk
                && matches!(bt.journal_mode(), JournalMode::Delete | JournalMode::Wal)
                && bt.transaction_state() == TransactionState::Write);
    if !attached_write && !inner.db_set.slots().iter().any(|slot| {
        slot.btree.as_ref().is_some_and(|bt| bt.pager().uses_fetch())
    }) {
        return None;
    }
    let Some(Stmt::Select(select)) = stmt else {
        return None;
    };
    let SelectCore::Select { from: Some(from), .. } = &select.body.head else {
        return None;
    };
    if !select.ctes.is_empty() || !select.body.compounds.is_empty() || !from.joins.is_empty() {
        return None;
    }
    let TableOrSubquery::Table { name, table_args: None, .. } = &from.head else {
        return None;
    };
    let (db, crate::db_set::RelationRef::Table(table)) =
        inner.db_set.find_relation_ref_in_set(name).ok()?? else {
            return None;
        };
    let mapped = inner.db_set.slot(db)?.btree.as_ref()?.pager().uses_fetch();
    if table.root_pgno <= 1 || table.without_rowid
        || (!mapped && !(attached_write && db == first_attached))
    {
        return None;
    }
    let PrepareResult::Program(program) = crate::cgen::select_schema_probe_with_functions(inner, sql, functions).0 else {
        return None;
    };
    if program.explain != 0
        || program.n_var as usize != n_param
        || program.btree_mask != 1u32.checked_shl(db.index() as u32)?
        || sqliters_vdbe::vdbe::unsupported_reason_mapped_read(&program).is_some()
    {
        return None;
    }
    let mut opens = program.a_op.iter().filter(|op| op.opcode == OP_OpenRead);
    let open = opens.next()?;
    if opens.next().is_some()
        || (open.p2 != table.root_pgno as i32
            && !program.a_op.iter().any(|op| op.opcode == OP_Count && op.p3 == 0))
    {
        return None;
    }
    if !mapped {
        // A live table cursor can seek again after a rollback. A SQLite sorter
        // owns its rows after the sort, so keep its existing execution path.
        // A fixed LIMIT can use the same live scan when its only extra
        // instructions initialize and decrement the row counter.
        let limit_counter = select.limit.as_ref().and_then(|limit| {
            let Expr::Integer(rows) = limit.limit else {
                return None;
            };
            if rows < 2 || limit.offset.is_some() {
                return None;
            }
            let rows = i32::try_from(rows).ok()?;
            let decrement = program.a_op.iter().find(|op| op.opcode == OP_DecrJumpZero)?;
            Some((rows, decrement.p1))
        });
        let direct_scan = open.p2 == table.root_pgno as i32
            && open.p3 == db.index() as i32
            && program.a_op.iter().any(|op| matches!(op.opcode, OP_Next | OP_Prev))
            && program.a_op.iter().all(|op| match op.opcode {
                OP_Integer => limit_counter == Some((op.p1, op.p2)),
                OP_DecrJumpZero => limit_counter.is_some_and(|(_, register)| op.p1 == register),
                OP_Init | OP_Halt | OP_Transaction | OP_Goto | OP_OpenRead | OP_Close
                | OP_Rewind | OP_Last | OP_Next | OP_Prev | OP_Rowid | OP_Column
                | OP_RealAffinity | OP_ResultRow | OP_Noop => true,
                _ => false,
            });
        return direct_scan.then(|| Arc::new(*program));
    }
    if !program.a_op.iter().all(|op| match op.opcode {
        OP_Init | OP_Halt | OP_Transaction | OP_Goto | OP_OpenRead | OP_Close
        | OP_Rewind | OP_Last | OP_Next | OP_Prev | OP_Count | OP_Rowid | OP_Column
        | OP_SeekRowid | OP_SeekGE | OP_SeekGT | OP_SeekLE | OP_SeekLT | OP_NotExists
        | OP_Integer | OP_Int64 | OP_Null | OP_Variable | OP_Copy | OP_SCopy
        | OP_MustBeInt | OP_IsNull | OP_IfNot | OP_IfPos | OP_OffsetLimit | OP_DecrJumpZero
        | OP_RealAffinity | OP_ResultRow | OP_Noop => true,
        OP_SorterOpen => matches!(&op.p4, P4::KeyInfo(key) if
            inner.collations.get_custom("BINARY").is_none()
                && key.a_coll.iter().flatten().all(|c| c.name.eq_ignore_ascii_case("BINARY"))),
        OP_SorterInsert | OP_SorterSort | OP_SorterData | OP_SorterNext
        | OP_OpenPseudo | OP_MakeRecord => true,
        OP_Function => matches!(&op.p4, P4::FuncCtx(call)
            if call.p_func.name.eq_ignore_ascii_case("length")
                && !functions.has_scalar_name("length")),
        _ => false,
    }) {
        return None;
    }
    Some(Arc::new(*program))
}

fn without_rowid_seek_root(inner: &ConnectionInner, stmt: Option<&Stmt>) -> Option<u32> {
    use sqliters_syntax::{BinaryOp, Expr, SelectCore, TableOrSubquery};
    let Some(Stmt::Select(select)) = stmt else { return None };
    let SelectCore::Select {
        from: Some(from), selection: Some(Expr::Binary { op: BinaryOp::Eq, .. }), ..
    } = &select.body.head else { return None };
    if inner.authorizer.is_some() || inner.collations.get_custom("BINARY").is_some()
        || !select.ctes.is_empty() || !select.body.compounds.is_empty() || !from.joins.is_empty()
        || !select.order_by.is_empty()
        || select.limit.as_ref().is_some_and(|limit| {
            limit.offset.is_some() || !matches!(limit.limit, Expr::Integer(_))
        })
    {
        return None;
    }
    let TableOrSubquery::Table { name, table_args: None, .. } = &from.head else { return None };
    let (db, crate::db_set::RelationRef::Table(table)) =
        inner.db_set.find_relation_ref_in_set(name).ok()?? else { return None };
    (db == DatabaseId::MAIN && table.without_rowid).then_some(table.root_pgno)
}

#[allow(non_upper_case_globals)]
fn without_rowid_seek_matches(prog: &Program, root: u32) -> bool {
    use sqliters_vdbe::opcodes::*;
    if !prog.read_only || prog.btree_mask != 1 || !prog.p_program.is_empty()
        || prog.a_op.iter().filter(|op| op.opcode == OP_SeekGE).count() != 1
        || !prog.a_op.iter().any(|op| op.opcode == OP_OpenRead && op.p2 == root as i32)
    {
        return false;
    }
    prog.a_op.iter().all(|op| match op.opcode {
        OP_OpenRead => op.p3 == 0 && matches!(&op.p4, P4::KeyInfo(key) if
            key.a_coll.iter().flatten().all(|coll| coll.name.eq_ignore_ascii_case("BINARY"))),
        OP_Transaction => op.p1 == 0 && op.p2 == 0,
        OP_Init | OP_Halt | OP_Goto | OP_String8 | OP_Integer | OP_Int64
        | OP_Null | OP_Variable | OP_Affinity | OP_IsNull | OP_SeekGE | OP_IdxGT
        | OP_NotFound | OP_Next | OP_Column | OP_ResultRow | OP_IfNot | OP_DecrJumpZero => true,
        _ => false,
    })
}

pub(crate) fn without_rowid_point_read_program(
    inner: &ConnectionInner, stmt: Option<&Stmt>, sql: &str, n_param: usize,
) -> Option<Arc<Program>> {
    let root = without_rowid_seek_root(inner, stmt)?;
    let PrepareResult::Program(program) = crate::cgen::c_prepare(inner, sql).0 else {
        return None;
    };
    (program.n_var as usize == n_param && without_rowid_seek_matches(&program, root)
        && sqliters_vdbe::vdbe::unsupported_reason(&program).is_none())
        .then(|| Arc::new(*program))
}

/// A native scan in the order of a STRICT WITHOUT ROWID integer primary key.
#[allow(non_upper_case_globals)]
pub(crate) fn strict_without_rowid_ordered_scan_program(
    inner: &ConnectionInner, stmt: Option<&Stmt>, sql: &str, n_param: usize,
) -> Option<Arc<Program>> {
    use sqliters_syntax::{Expr, ResultColumn, SelectCore, TableOrSubquery};
    use sqliters_vdbe::opcodes::*;

    let Some(Stmt::Select(select)) = stmt else { return None };
    let SelectCore::Select {
        distinct: false, projection, from: Some(from), selection: None,
        group_by, having: None, windows,
    } = &select.body.head else { return None };
    let TableOrSubquery::Table { name, table_args: None, alias: None, indexed_by: None } = &from.head else { return None };
    let integer = |expr: &Expr| matches!(expr, Expr::Integer(value) if *value >= 0);
    if !select.ctes.is_empty() || !select.body.compounds.is_empty() || !from.joins.is_empty()
        || !group_by.is_empty() || !windows.is_empty() || select.order_by.is_empty()
        || select.limit.as_ref().is_some_and(|limit| !integer(&limit.limit)
            || limit.offset.as_ref().is_some_and(|offset| !integer(offset)))
        || !has_stock_sorter_collation(&inner.collations, "BINARY") || read_codegen_blocker(inner).is_some()
    {
        return None;
    }
    let (DatabaseId::MAIN, table) = inner.db_set.find_user_table_in_set(name)? else { return None };
    let primary = &table.without_rowid_pk_cols;
    if !table.has_strict_integer_without_rowid_key() || !(1..=2).contains(&primary.len())
        || select.order_by.len() != primary.len()
    {
        return None;
    }
    let column_index = |expr: &Expr| {
        let Expr::Column(column) = expr else { return None };
        if column.schema.is_some() || column.table.is_some() {
            return None;
        }
        table.find_column(&column.column).map(|(index, _)| index)
    };
    let backwards = select.order_by[0].desc != primary[0].sort_order.desc;
    if !select.order_by.iter().zip(primary).all(|(term, key)| {
        term.nulls_last.is_none() && term.desc == (key.sort_order.desc ^ backwards)
            && column_index(&term.expr).is_some_and(|index| key.col_idx == Some(index))
    }) || !projection.iter().all(|column| matches!(column,
        ResultColumn::Expr { expr, alias: None, .. } if column_index(expr).is_some()))
    {
        return None;
    }
    let PrepareResult::Program(program) = crate::cgen::c_prepare(inner, sql).0 else { return None };
    if !program.read_only || program.explain != 0 || program.btree_mask != 1
        || !program.p_program.is_empty() || program.n_var as usize != n_param
    {
        return None;
    }
    let mut reads = program.a_op.iter().filter(|op| op.opcode == OP_OpenRead);
    let read = reads.next()?;
    let encoding = inner.effective_encoding();
    if reads.next().is_some() || read.p2 != table.root_pgno as i32 || read.p3 != 0 || read.p5 != 0 {
        return None;
    }
    binary_without_rowid_sort_table(&inner.db_set, encoding, read)?;
    let (position, advance) = if backwards { (OP_Last, OP_Prev) } else { (OP_Rewind, OP_Next) };
    if program.a_op.iter().filter(|op| op.opcode == position).count() != 1
        || program.a_op.iter().filter(|op| op.opcode == advance).count() != 1
        || !program.a_op.iter().all(|op| match op.opcode {
            OP_Init | OP_Noop | OP_Integer | OP_Int64 | OP_IfPos | OP_MustBeInt | OP_OffsetLimit
            | OP_DecrJumpZero | OP_ResultRow | OP_OpenRead | OP_Goto | OP_Halt => true,
            OP_Transaction => op.p1 == 0 && op.p2 == 0 && op.p5 == 1,
            OP_Rewind | OP_Last => op.opcode == position && op.p1 == read.p1,
            OP_Next | OP_Prev => op.opcode == advance && op.p1 == read.p1
                && usize::from(op.p5) == sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_FULLSCAN_STEP,
            OP_Column => op.p1 == read.p1 && matches!(op.p4, P4::NotUsed),
            _ => false,
        })
        || sqliters_vdbe::vdbe::unsupported_reason_row_case_read(&program, false, false, false, encoding as u8).is_some()
    {
        return None;
    }
    trace("machine: ordered STRICT primary-key scan", sql);
    Some(Arc::new(*program))
}

pub(crate) fn machine_owns_without_rowid_seek(
    inner: &ConnectionInner, stmt: Option<&Stmt>, prog: &Program,
) -> bool {
    without_rowid_seek_root(inner, stmt).is_some_and(|root| without_rowid_seek_matches(prog, root))
}

/// LIKE's binding and index selection depend on prepare-time function metadata.
pub(crate) fn like_machine_program(
    inner: &ConnectionInner, stmt: Option<&Stmt>, raw_sql: &str, n_param: usize, bound_values: Option<&[Value]>,
) -> Result<Option<Arc<Program>>> {
    read_machine_program(inner, stmt, raw_sql, n_param, ReadMachineScope::Like, bound_values, None)
}

/// A read rejected by legacy validation despite C eliminating its table source.
pub(crate) fn text_register_read_program(
    inner: &ConnectionInner, stmt: Option<&Stmt>, sql: &str, n_param: usize,
) -> Option<Arc<Program>> {
    read_machine_program(inner, stmt, sql, n_param, ReadMachineScope::TextRegister, None, None)
        .ok().flatten()
}

/// This entry also works with the diagnostic switch off; it accepts only a
/// checked program with no Btree use. An empty path containing only control
/// flow and integer initialization also works in UTF-16 without text operations.
pub(crate) fn schema_free_read_program(
    inner: &ConnectionInner, stmt: Option<&Stmt>, raw_sql: &str, n_param: usize,
) -> Result<Option<Arc<Program>>> {
    read_machine_program(inner, stmt, raw_sql, n_param, ReadMachineScope::SchemaFree, None, None)
}

/// The C planner orders explicit WHERE terms before implicit table-function
/// constraints. A duplicate constraint on the hidden schema column can leave
/// one of the terms for the VM to evaluate after VFilter.
#[allow(non_upper_case_globals)]
pub(crate) fn locking_mode_table_read_program(
    inner: &ConnectionInner,
    stmt: Option<&Stmt>,
    sql: &str,
    n_param: usize,
) -> Result<Option<Arc<Program>>> {
    use sqliters_syntax::{SelectCore, TableOrSubquery};

    let Some(Stmt::Select(select)) = stmt else {
        return Ok(None);
    };
    let SelectCore::Select { from: Some(from), .. } = &select.body.head else {
        return Ok(None);
    };
    if !select.ctes.is_empty() || !select.body.compounds.is_empty() || !from.joins.is_empty() {
        return Ok(None);
    }
    let TableOrSubquery::TableFunction { schema: None, name, args, .. } = &from.head else {
        return Ok(None);
    };
    if args.len() != 1
        || !name.eq_ignore_ascii_case("pragma_locking_mode")
        || !inner.db_set.vtab_registry().has_automatic_pragma_module(name)
    {
        return Ok(None);
    }
    Ok(read_machine_program(inner, stmt, sql, n_param, ReadMachineScope::Standard, None, None)?.filter(|program| {
        use sqliters_vdbe::opcodes::{OP_OpenRead, OP_ReopenIdx, OP_VOpen};

        !program.a_op.iter().any(|op| {
            matches!(op.opcode, OP_OpenRead | OP_ReopenIdx)
                || (op.opcode == OP_VOpen
                    && !matches!(&op.p4, P4::Vtab(table)
                        if table.name.eq_ignore_ascii_case("pragma_locking_mode")))
        }) && program.a_op.iter().any(|op| {
            matches!(&op.p4, P4::Vtab(vtab) if vtab.name.eq_ignore_ascii_case("pragma_locking_mode"))
        })
    }))
}

/// A simple ordered index scan can omit its sorter only when the planner and the
/// engine agree on the collation of the key it reads.
#[allow(non_upper_case_globals)]
fn ordered_index_collation_mismatch(
    inner: &ConnectionInner,
    select: &sqliters_syntax::SelectStmt,
    program: &Program,
) -> bool {
    use sqliters_syntax::{Expr, IndexHint, ResultColumn, SelectCore, TableOrSubquery};
    use sqliters_types::Collation;
    use sqliters_vdbe::opcodes::{OP_OpenEphemeral, OP_OpenRead, OP_SorterOpen};

    let [order] = select.order_by.as_slice() else {
        return false;
    };
    let Expr::Collate { expr, collation } = &order.expr else {
        return false;
    };
    let (Expr::Column(order_column), Some(requested)) =
        (expr.as_ref(), Collation::from_name(collation))
    else {
        return false;
    };
    let SelectCore::Select {
        distinct: false,
        projection,
        from: Some(from),
        selection: None,
        group_by,
        having: None,
        windows,
    } = &select.body.head
    else {
        return false;
    };
    let [ResultColumn::Expr { expr: Expr::Column(projected), alias: None, .. }] =
        projection.as_slice()
    else {
        return false;
    };
    let TableOrSubquery::Table {
        name,
        table_args: None,
        alias: None,
        indexed_by,
    } = &from.head
    else {
        return false;
    };
    if !select.ctes.is_empty()
        || !select.body.compounds.is_empty()
        || select.limit.is_some()
        || order.nulls_last.is_some()
        || !from.joins.is_empty()
        || !group_by.is_empty()
        || !windows.is_empty()
        || order_column.schema.is_some()
        || order_column.table.is_some()
        || projected.schema.is_some()
        || projected.table.is_some()
        || !projected.column.eq_ignore_ascii_case(&order_column.column)
        || program.a_op.iter().any(|op| matches!(op.opcode, OP_OpenEphemeral | OP_SorterOpen))
    {
        return false;
    }
    let Ok(Some((db_id, crate::db_set::RelationRef::Table(table)))) =
        inner.db_set.find_relation_ref_in_set(name)
    else {
        return false;
    };
    let Some(slot) = inner.db_set.slot(db_id) else {
        return false;
    };
    let index = match indexed_by {
        Some(IndexHint::IndexedBy(index_name)) => slot.schema.find_index(index_name),
        Some(IndexHint::NotIndexed) => return false,
        None => {
            // Resolve the actual index selected by the program, rather than a
            // candidate that merely happens to have the requested column.
            let mut opens = program.a_op.iter().filter(|op| {
                op.opcode == OP_OpenRead && matches!(&op.p4, P4::KeyInfo(_))
            });
            let (Some(open), None) = (opens.next(), opens.next()) else {
                return false;
            };
            if open.p3 != db_id.index() as i32 {
                return false;
            }
            slot.schema.indexes.iter().find(|index| index.root_pgno as i32 == open.p2)
        }
    };
    let Some(index) = index else {
        return false;
    };
    let [key] = index.columns.as_slice() else {
        return false;
    };
    if db_id != DatabaseId::MAIN
        || table.without_rowid
        || index.is_autoindex
        || index.where_clause.is_some()
        || !index.table_name.eq_ignore_ascii_case(&table.name)
        || key.col_idx.is_none()
        || !key.name.eq_ignore_ascii_case(&order_column.column)
        || key.sort_order.custom_collation.is_some()
        || inner.collations.get_custom(collation).is_some()
        || inner.collations.get_custom(key.sort_order.collation_name()).is_some()
        || key.sort_order.collation == requested
    {
        return false;
    }

    program.a_op.iter().any(|op| {
        let P4::KeyInfo(key_info) = &op.p4 else {
            return false;
        };
        op.opcode == OP_OpenRead
            && op.p2 == index.root_pgno as i32
            && op.p3 == db_id.index() as i32
            && key_info.a_coll.first().is_some_and(|collation| {
                let compiled = collation.as_ref().map_or(Some(Collation::Binary), |collation| {
                    Collation::from_name(&collation.name)
                });
                compiled == Some(requested)
            })
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadMachineScope {
    Standard,
    SchemaFree,
    TextRegister,
    Like,
    RowCase,
    LiveTableJoin,
}

/// A read the engine refuses with "row value misused" or a sub-select size error: whether the
/// row values are misused is decided by C's code generator, which accepts a row-valued
/// subquery as a CASE operand, and a WHERE term `(..) = (..)` / `(..) IS (..)` that
/// exprAnalyze splits into one term per field (tag-20220128a) even when a field is a row
/// value itself. A statement it compiles runs its program, which keeps the subquery's
/// registers, collation and ResultRow boundaries together, including on UTF-16 databases.
pub(crate) fn refused_read_program(
    inner: &ConnectionInner,
    stmt: &Stmt,
    sql: &str,
    n_param: usize,
    bound_values: Option<&[Value]>,
) -> Result<Option<Arc<Program>>> {
    if !matches!(stmt, Stmt::Select(_)) {
        return Ok(None);
    }
    read_machine_program(inner, Some(stmt), sql, n_param, ReadMachineScope::RowCase, bound_values, None)
}

/// A SELECT with a parenthesized FROM list of more than one term (C's SF_NestedFrom subquery):
/// its columns keep the qualifiers of their tables and its USING columns are not expanded
/// twice, which the legacy executor's derived table does not model, so C's program runs.
pub(crate) fn nested_from_read_program(
    inner: &ConnectionInner,
    stmt: &Stmt,
    sql: &str,
    n_param: usize,
) -> Result<Option<Arc<Program>>> {
    if !matches!(stmt, Stmt::Select(_)) {
        return Ok(None);
    }
    read_machine_program(inner, Some(stmt), sql, n_param, ReadMachineScope::RowCase, None, None)
}

/// SQLITE_TESTCTRL_INTERNAL_FUNCTIONS: expr_compare(), expr_implies_expr() and
/// implies_nonnull_row() are computed by the code generator from the resolved expressions
/// (exprCodeInlineFunction). The legacy executor has no resolved expressions, so a read
/// that uses them runs C's program.
pub(crate) fn internal_test_function_read_program(
    inner: &ConnectionInner,
    stmt: &Stmt,
    sql: &str,
    n_param: usize,
    bound_values: Option<&[Value]>,
) -> Result<Option<Arc<Program>>> {
    if !matches!(stmt, Stmt::Select(_)) {
        return Ok(None);
    }
    read_machine_program(inner, Some(stmt), sql, n_param, ReadMachineScope::RowCase, bound_values, None)
}

/// Replace only the confirmed prepare-time diagnostic for a row subquery
/// compared with scalar WHEN values. The probe never supplies an executable program.
pub(crate) fn scalar_when_row_subquery_error(
    inner: &ConnectionInner,
    select: &sqliters_syntax::SelectStmt,
    sql: &str,
    legacy_message: &str,
) -> Option<SqliteError> {
    use crate::dml_c::{Walk, walk_select};
    use sqliters_syntax::{Expr, ResultColumn, SelectCore};

    let width = legacy_message.strip_prefix("sub-select returns ")?
        .strip_suffix(" columns - expected 1")?.parse::<usize>().ok()?;
    if width < 2 {
        return None;
    }
    let mut scalar_when = false;
    let mut custom_collation = false;
    walk_select(select, &mut |expr| {
        if let Expr::Case { operand: Some(operand), branches, .. } = expr
            && let Expr::Subquery(query) = operand.as_ref()
        {
            // Star projection widths are decided by C after name resolution.
            let could_return_row = match &query.body.head {
                SelectCore::Select { projection, .. } => projection.len() > 1
                    || projection.iter().any(|column| {
                        matches!(column, ResultColumn::Star | ResultColumn::TableStar { .. })
                    }),
                SelectCore::Values(rows) => rows.first().is_some_and(|row| row.len() > 1),
            };
            scalar_when |= could_return_row && branches.iter().all(|(when, _)| {
                !matches!(when, Expr::RowValue(_) | Expr::Subquery(_))
            });
        }
        if let Expr::Collate { collation, .. } = expr {
            custom_collation |= inner.collations.get_custom(collation).is_some();
        }
        Walk::Deep
    });
    if !scalar_when || custom_collation || read_codegen_blocker(inner).is_some()
        || inner.collations.get_custom("BINARY").is_some()
    {
        return None;
    }
    match crate::cgen::c_prepare_diagnostic(inner, sql) {
        PrepareResult::Error { code, message, offset }
            if code == ErrorCode::Error as i32 && message == "row value misused" =>
        {
            Some(SqliteError::with_extended(code, message)
                .with_offset(usize::try_from(offset).unwrap_or(SqliteError::NO_OFFSET)))
        }
        _ => None,
    }
}

/// `PRAGMA reverse_unordered_selects` (SQLITE_ReverseOrder) makes wherePathSolver set
/// revMask on every loop of a query without ORDER BY: rowid and index ranges, IN loops
/// (walked from their last value), OR-term (MULTI-INDEX OR) loops and joins. The engine
/// reverses only a plain full scan, so a read of plain tables with no ORDER BY runs C's
/// program.
pub(crate) fn reverse_order_read_program(
    inner: &ConnectionInner,
    stmt: Option<&Stmt>,
    raw_sql: &str,
    n_param: usize,
    bound_values: Option<&[Value]>,
) -> Result<Option<Arc<Program>>> {
    use sqliters_syntax::{SelectCore, TableOrSubquery};

    if inner.db_set.c_flags_toggled() & sqliters_codegen::consts::SQLITE_ReverseOrder == 0 {
        return Ok(None);
    }
    let Some(Stmt::Select(select)) = stmt else { return Ok(None) };
    let SelectCore::Select { from: Some(from), .. } = &select.body.head else { return Ok(None) };
    if !select.ctes.is_empty() || !select.body.compounds.is_empty() || !select.order_by.is_empty() {
        return Ok(None);
    }
    let plain = |source: &TableOrSubquery| {
        let TableOrSubquery::Table { name, table_args: None, .. } = source else { return false };
        inner.db_set.find_user_table_in_set(name).is_some_and(|(db, table)| {
            matches!(db, DatabaseId::MAIN | DatabaseId::TEMP) && table.root_pgno > 1
        })
    };
    if !plain(&from.head) || !from.joins.iter().all(|join| plain(&join.right)) {
        return Ok(None);
    }
    read_machine_program(
        inner, stmt, raw_sql, n_param, ReadMachineScope::LiveTableJoin, bound_values, None,
    )
}

/// where.c may drive the loop of a table with the values of `x IN (...)` when x is the rowid
/// or the first column of an index (codeINTerm walks the ephemeral IN table, or an index of
/// the sub-select's table, in key order, backwards for a DESC column, and seeks with each
/// key), and which index it drives, if any, is its cost decision. The engine's planner has no
/// sub-select IN term and weighs IN lists its own way, so the rows came out in another
/// order. A read of one table with such a term runs C's program.
pub(crate) fn in_operator_index_read_program(
    inner: &ConnectionInner,
    stmt: Option<&Stmt>,
    raw_sql: &str,
    n_param: usize,
    bound_values: Option<&[Value]>,
) -> Result<Option<Arc<Program>>> {
    use sqliters_syntax::{BinaryOp, Expr, SelectCore, TableOrSubquery};

    fn conjuncts<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
        match expr {
            Expr::Binary { left, op: BinaryOp::And, right } => {
                conjuncts(left, out);
                conjuncts(right, out);
            }
            other => out.push(other),
        }
    }
    let Some(Stmt::Select(select)) = stmt else { return Ok(None) };
    let SelectCore::Select { from: Some(from), selection: Some(selection), .. } = &select.body.head
    else {
        return Ok(None);
    };
    if !from.joins.is_empty() || !select.body.compounds.is_empty() {
        return Ok(None);
    }
    let TableOrSubquery::Table { name, table_args: None, alias, .. } = &from.head else { return Ok(None) };
    let Some((db_id, table)) = inner.db_set.find_user_table_in_set(name) else { return Ok(None) };
    let Some(slot) = inner.db_set.slot(db_id) else { return Ok(None) };
    let indexes = slot.schema.indexes_for_table(&table.name);
    let label = alias.as_deref().unwrap_or(&name.name);
    let drives_loop = |expr: &Expr| {
        let lhs = match expr {
            Expr::InSubquery { expr, negated: false, .. }
            | Expr::InTable { expr, negated: false, .. } => expr,
            Expr::InList { expr, list, negated: false } if list.len() > 1 => expr,
            _ => return false,
        };
        let Expr::Column(col) = lhs.as_ref() else { return false };
        if col.table.as_deref().is_some_and(|t| !t.eq_ignore_ascii_case(label)) {
            return false;
        }
        match table.columns.iter().position(|c| c.name.eq_ignore_ascii_case(&col.column)) {
            Some(pos) => {
                table.rowid_alias_col == Some(pos)
                    || (table.without_rowid && table.without_rowid_pk_cols.first().is_some_and(|ic| ic.col_idx == Some(pos)))
                    || indexes.iter().any(|idx| {
                        idx.where_clause.is_none()
                            && idx.columns.first().is_some_and(|ic| ic.col_idx == Some(pos))
                    })
            }
            None => {
                !table.without_rowid
                    && ["rowid", "oid", "_rowid_"].iter().any(|r| col.column.eq_ignore_ascii_case(r))
            }
        }
    };
    let mut terms = Vec::new();
    conjuncts(selection, &mut terms);
    if !terms.into_iter().any(drives_loop) {
        return Ok(None);
    }
    read_machine_program(inner, stmt, raw_sql, n_param, ReadMachineScope::Standard, bound_values, None)
}

/// A DISTINCT without ORDER BY asks where.c to order its loop by the result set
/// (sqlite3WhereBegin: WHERE_DISTINCTBY, pOrderBy = the result set), so the planner weighs a
/// scan of any index that might help with that order (indexMightHelpWithOrderBy: one of its
/// key columns, or the rowid, is a result column), covering or not, against the sorting cost
/// of the distinct set. The engine's planner has no such cost model; a DISTINCT read of one
/// table with such an index runs C's program.
pub(crate) fn distinct_order_read_program(
    inner: &ConnectionInner,
    stmt: Option<&Stmt>,
    raw_sql: &str,
    n_param: usize,
    bound_values: Option<&[Value]>,
) -> Result<Option<Arc<Program>>> {
    use sqliters_syntax::{Expr, ResultColumn, SelectCore, TableOrSubquery};

    let Some(Stmt::Select(select)) = stmt else { return Ok(None) };
    let SelectCore::Select { distinct: true, from: Some(from), projection, group_by, .. } =
        &select.body.head
    else {
        return Ok(None);
    };
    if !from.joins.is_empty() || !select.body.compounds.is_empty() || !select.order_by.is_empty()
        || !group_by.is_empty()
    {
        return Ok(None);
    }
    let TableOrSubquery::Table { name, table_args: None, alias, .. } = &from.head else { return Ok(None) };
    let Some((db_id, table)) = inner.db_set.find_user_table_in_set(name) else { return Ok(None) };
    let Some(slot) = inner.db_set.slot(db_id) else { return Ok(None) };
    let indexes = slot.schema.indexes_for_table(&table.name);
    let label = alias.as_deref().unwrap_or(&name.name);
    fn skip(mut e: &sqliters_syntax::Expr) -> &sqliters_syntax::Expr {
        while let sqliters_syntax::Expr::Collate { expr, .. } = e {
            e = expr;
        }
        e
    }
    let helps = projection.iter().any(|item| {
        let ResultColumn::Expr { expr, .. } = item else { return false };
        let Expr::Column(col) = skip(expr) else { return false };
        if col.table.as_deref().is_some_and(|t| !t.eq_ignore_ascii_case(label)) {
            return false;
        }
        match table.columns.iter().position(|c| c.name.eq_ignore_ascii_case(&col.column)) {
            Some(pos) => {
                table.rowid_alias_col == Some(pos)
                    || indexes.iter().any(|idx| {
                        idx.where_clause.is_none()
                            && idx.columns.iter().any(|ic| ic.col_idx == Some(pos))
                    })
            }
            None => {
                !table.without_rowid
                    && ["rowid", "oid", "_rowid_"].iter().any(|r| col.column.eq_ignore_ascii_case(r))
            }
        }
    });
    if !helps {
        return Ok(None);
    }
    read_machine_program(inner, stmt, raw_sql, n_param, ReadMachineScope::Standard, bound_values, None)
}

/// How many times, in which order and for which rows a function runs is C's code generator's
/// decision: WHERE terms are coded in where.c's order (terms on index columns before the
/// table row is read, the ones that cannot be used later), a result column that a GROUP BY
/// term names (by number, by alias or as the same expression: iOrderByCol) is coded as the
/// register holding that GROUP BY value (sqlite3ExprToRegister in sqlite3Select), and a
/// sub-select, view or CTE in FROM is flattened, run as a co-routine or materialized, with the
/// result columns its outer query does not use left out (disableUnusedSubqueryResultColumns).
/// The engine evaluates its own way, which shows only when a function that is not
/// deterministic runs (its calls and their results): a read from tables that calls one (in
/// the statement or in the views it reads) runs C's program.
pub(crate) fn volatile_read_program(
    inner: &ConnectionInner,
    stmt: Option<&Stmt>,
    raw_sql: &str,
    n_param: usize,
    bound_values: Option<&[Value]>,
) -> Result<Option<Arc<Program>>> {
    use sqliters_syntax::{Expr, SelectCore, SelectStmt, TableOrSubquery};
    use sqliters_types::FunctionFlags;

    struct Scan<'a> {
        inner: &'a ConnectionInner,
        volatile: bool,
        reads_tables: bool,
        depth: usize,
    }
    impl Scan<'_> {
        fn deterministic(&self, name: &str, n_arg: usize) -> bool {
            match self.inner.functions.find_scalar(name, n_arg) {
                Some(def) => def.flags.0 & FunctionFlags::DETERMINISTIC.0 != 0,
                None => sqliters_vdbe::builtin_scalar_flags(name, self.inner.runtime.enable_test_functions)
                    .is_none_or(|flags| flags.0 & FunctionFlags::DETERMINISTIC.0 != 0),
            }
        }
        fn select(&mut self, select: &SelectStmt) {
            if self.depth > 32 {
                return;
            }
            self.depth += 1;
                        let mut views = Vec::new();
            crate::dml_c::walk_select(select, &mut |expr| {
                if let Expr::FunctionCall { name, args, over: None, .. } = expr
                    && !self.deterministic(name, args.all_exprs().count())
                {
                    self.volatile = true;
                }
                crate::dml_c::Walk::Deep
            });
            let mut stack = vec![select];
            while let Some(sel) = stack.pop() {
                stack.extend(sel.ctes.iter().map(|cte| &cte.query));
                for core in std::iter::once(&sel.body.head).chain(sel.body.compounds.iter().map(|(_, c)| c)) {
                    let SelectCore::Select { from, .. } = core else { continue };
                    let Some(from) = from else { continue };
                    self.reads_tables = true;
                    for item in std::iter::once(&from.head).chain(from.joins.iter().map(|j| &j.right)) {
                        match item {
                            TableOrSubquery::Subquery { query, .. } => {
                                self.reads_tables = true;
                                stack.push(query);
                            }
                            TableOrSubquery::Table { name, table_args: None, .. } => {
                                if let Some((_, view)) = self.inner.db_set.find_view_in_set(name) {
                                    self.reads_tables = true;
                                    views.push(view.select.clone());
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            for view in views {
                self.select(&view);
            }
            self.depth -= 1;
        }
    }
    let Some(Stmt::Select(select)) = stmt else { return Ok(None) };
    let mut scan = Scan { inner, volatile: false, reads_tables: false, depth: 0 };
    scan.select(select);
    if !(scan.volatile && scan.reads_tables) {
        return Ok(None);
    }
    read_machine_program(inner, stmt, raw_sql, n_param, ReadMachineScope::Standard, bound_values, None)
}

/// where.c serves a WHERE term on an indexed expression, or on an indexed VIRTUAL generated
/// column, from the index: the value stored in the index entry is the one compared (and read,
/// sqlite3IndexedExprLookup), not the expression computed again from the row. The engine
/// computes the expression, which gives another answer when an index entry holds a different
/// value than its row computes (a real computed again, an entry written by another
/// expression): a read with such a term runs C's program.
pub(crate) fn computed_index_read_program(
    inner: &ConnectionInner,
    stmt: Option<&Stmt>,
    raw_sql: &str,
    n_param: usize,
    bound_values: Option<&[Value]>,
) -> Result<Option<Arc<Program>>> {
    let Some(Stmt::Select(select)) = stmt else { return Ok(None) };
    if !select_has_computed_index_term(select, &inner.db_set) {
        return Ok(None);
    }
    read_machine_program(inner, stmt, raw_sql, n_param, ReadMachineScope::Standard, bound_values, None)
}

fn select_has_computed_index_term(
    select: &sqliters_syntax::SelectStmt,
    db_set: &crate::db_set::DatabaseSet,
) -> bool {
    use sqliters_syntax::{BinaryOp, Expr, IndexHint, JoinConstraint, SelectCore, TableOrSubquery};

    fn conjuncts<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
        match expr {
            Expr::Binary { left, op: BinaryOp::And, right } => {
                conjuncts(left, out);
                conjuncts(right, out);
            }
            other => out.push(other),
        }
    }
    let mut found = select.ctes.iter().any(|cte| select_has_computed_index_term(&cte.query, db_set));
    let cores = std::iter::once(&select.body.head)
        .chain(select.body.compounds.iter().map(|(_, core)| core));
    for core in cores {
        if found {
            break;
        }
        let SelectCore::Select { from: Some(from), selection, .. } = core else { continue };
        let mut tables = Vec::new();
        let mut terms = Vec::new();
        if let Some(selection) = selection {
            conjuncts(selection, &mut terms);
        }
        let items = std::iter::once(&from.head).chain(from.joins.iter().map(|j| &j.right));
        for item in items {
            match item {
                TableOrSubquery::Table { name, alias, table_args: None, indexed_by } => {
                    if matches!(indexed_by, Some(IndexHint::NotIndexed)) {
                        continue;
                    }
                    let Some((db_id, table)) = db_set.find_user_table_in_set(name) else { continue };
                    let Some(slot) = db_set.slot(db_id) else { continue };
                    let indexes: Vec<_> = slot.schema.indexes_for_table(&table.name).into_iter()
                        .filter(|idx| idx.columns.iter().any(|ic| {
                            ic.expr.is_some()
                                || ic.col_idx.and_then(|c| table.columns.get(c)).is_some_and(|col| {
                                    col.generated.as_ref().is_some_and(|(_, stored)| !*stored)
                                })
                        }))
                        .collect();
                    if !indexes.is_empty() {
                        tables.push((table, slot.name.clone(), alias.clone().unwrap_or_else(|| name.name.clone()), indexes));
                    }
                }
                TableOrSubquery::Subquery { query, .. } => {
                    found |= select_has_computed_index_term(query, db_set);
                }
                _ => {}
            }
        }
        for join in &from.joins {
            if let Some(JoinConstraint::On(on)) = &join.constraint {
                conjuncts(on, &mut terms);
            }
        }
        let side_matches = |side: &Expr| {
            tables.iter().any(|(table, schema_name, label, indexes)| {
                indexes.iter().any(|idx| {
                    crate::compiler::index_slot_for_expr(idx, side, table, schema_name, Some(label)).is_some()
                        || matches!(side, Expr::Column(col)
                            if col.table.as_deref().is_none_or(|t| t.eq_ignore_ascii_case(label))
                                && table.columns.iter().position(|c| c.name.eq_ignore_ascii_case(&col.column))
                                    .is_some_and(|pos| table.columns[pos].generated.as_ref()
                                        .is_some_and(|(_, stored)| !*stored)
                                        && idx.columns.iter().any(|ic| ic.col_idx == Some(pos))))
                })
            })
        };
        found |= !tables.is_empty() && terms.iter().any(|term| match term {
            Expr::Binary { left, op: BinaryOp::Eq | BinaryOp::Is | BinaryOp::Lt | BinaryOp::Le
                | BinaryOp::Gt | BinaryOp::Ge, right } => side_matches(left) || side_matches(right),
            Expr::InList { expr, negated: false, .. }
            | Expr::InSubquery { expr, negated: false, .. }
            | Expr::Between { expr, negated: false, .. }
            | Expr::IsNull { expr, .. } => side_matches(expr),
            _ => false,
        });
    }
    if !found {
        crate::dml_c::walk_select_level(select, &mut |expr| {
            if !found
                && let Expr::Subquery(query)
                | Expr::Exists { subquery: query, .. }
                | Expr::InSubquery { subquery: query, .. } = expr
            {
                found = select_has_computed_index_term(query, db_set);
            }
            crate::dml_c::Walk::Shallow
        });
    }
    found
}

/// An ORDER BY term that names an application-defined collating sequence: whether an index
/// built with that sequence gives the order (and is scanned as it is, even when the
/// sequence has been redefined since and the index was not rebuilt) or the rows are sorted
/// by calling the sequence, is where.c's decision, for every attached database alike. The
/// engine's compiled read takes that order from an index of main or temp only, so a read of
/// a table in another attached database runs C's program.
pub(crate) fn app_collation_order_read_program(
    inner: &ConnectionInner,
    stmt: Option<&Stmt>,
    raw_sql: &str,
    n_param: usize,
    bound_values: Option<&[Value]>,
) -> Result<Option<Arc<Program>>> {
    use sqliters_syntax::Expr;

    let Some(Stmt::Select(select)) = stmt else { return Ok(None) };
    let names_app_collation = select.order_by.iter().any(|term| {
        let mut expr = &term.expr;
        while let Expr::Collate { expr: inner_expr, collation } = expr {
            if Collation::from_name(collation).is_none() && inner.collations.get_custom(collation).is_some() {
                return true;
            }
            expr = inner_expr;
        }
        false
    });
    let reads_attached = {
        use sqliters_syntax::{SelectCore, TableOrSubquery};
        matches!(&select.body.head, SelectCore::Select { from: Some(from), .. }
            if std::iter::once(&from.head).chain(from.joins.iter().map(|j| &j.right)).any(|item| {
                matches!(item, TableOrSubquery::Table { name, table_args: None, .. }
                    if inner.db_set.find_user_table_in_set(name)
                        .is_some_and(|(db_id, _)| db_id != DatabaseId::MAIN && db_id != DatabaseId::TEMP))
            }))
    };
    if !names_app_collation || !reads_attached {
        return Ok(None);
    }
    read_machine_program(inner, stmt, raw_sql, n_param, ReadMachineScope::Standard, bound_values, None)
}

/// A generated column of a table outside TEMP is resolved with NC_FromDDL where a query uses
/// it, so a function there tagged SQLITE_DIRECTONLY, or one not tagged SQLITE_INNOCUOUS
/// while trusted_schema is off, is an "unsafe use" (sqlite3ExprFunctionUsable) when, and
/// only when, the statement reads that column. A read from such a table runs C's program,
/// which decides it.
pub(crate) fn untrusted_generated_column_read_program(
    inner: &ConnectionInner,
    stmt: Option<&Stmt>,
    raw_sql: &str,
    n_param: usize,
    bound_values: Option<&[Value]>,
) -> Result<Option<Arc<Program>>> {
    use sqliters_syntax::{Expr, SelectCore, TableOrSubquery};
    use sqliters_types::FunctionFlags;

    let Some(Stmt::Select(select)) = stmt else { return Ok(None) };
    let trusted = inner.db_set.trusted_schema();
    let unsafe_call = |expr: &Expr| {
        let mut found = false;
        crate::dml_c::walk_expr(expr, &mut |e| {
            if let Expr::FunctionCall { name, args, .. } = e
                && let Some(def) = inner.functions.find_scalar(name, args.all_exprs().count())
                && (def.flags.contains(FunctionFlags::DIRECTONLY)
                    || (!trusted && !def.flags.contains(FunctionFlags::INNOCUOUS)))
            {
                found = true;
            }
            crate::dml_c::Walk::Deep
        });
        found
    };
    let mut stack = vec![select];
    let mut hit = false;
    while let Some(sel) = stack.pop() {
        stack.extend(sel.ctes.iter().map(|cte| &cte.query));
        for core in std::iter::once(&sel.body.head).chain(sel.body.compounds.iter().map(|(_, c)| c)) {
            let SelectCore::Select { from: Some(from), .. } = core else { continue };
            for item in std::iter::once(&from.head).chain(from.joins.iter().map(|j| &j.right)) {
                match item {
                    TableOrSubquery::Table { name, table_args: None, .. } => {
                        if let Some((db_id, table)) = inner.db_set.find_user_table_in_set(name)
                            && db_id != DatabaseId::TEMP
                            && table.columns.iter().any(|col| {
                                col.generated.as_ref().is_some_and(|(expr, _)| unsafe_call(expr))
                            })
                        {
                            hit = true;
                        }
                    }
                    TableOrSubquery::Subquery { query, .. } => stack.push(query),
                    _ => {}
                }
            }
        }
    }
    if !hit {
        return Ok(None);
    }
    read_machine_program(inner, stmt, raw_sql, n_param, ReadMachineScope::Standard, bound_values, None)
}

/// With both GROUP BY and ORDER BY, sqlite3Select gives each GROUP BY term the direction of
/// the ORDER BY term in its place, so the grouping loop may walk an index backwards (and the
/// rows of each group, an aggregate such as group_concat() sees them, come in that order);
/// the engine groups in ascending order. A grouped read with a DESC ORDER BY term runs C's
/// program.
pub(crate) fn grouped_descending_read_program(
    inner: &ConnectionInner,
    stmt: Option<&Stmt>,
    raw_sql: &str,
    n_param: usize,
    bound_values: Option<&[Value]>,
) -> Result<Option<Arc<Program>>> {
    use sqliters_syntax::SelectCore;

    let Some(Stmt::Select(select)) = stmt else { return Ok(None) };
    let grouped = matches!(&select.body.head, SelectCore::Select { group_by, .. } if !group_by.is_empty());
    if !grouped || !select.body.compounds.is_empty() || !select.order_by.iter().any(|term| term.desc) {
        return Ok(None);
    }
    read_machine_program(inner, stmt, raw_sql, n_param, ReadMachineScope::Standard, bound_values, None)
}

/// A direct rowid-table join must keep its two cursors between ResultRow and
/// the next step, so a write on the same connection can move either cursor.
#[allow(non_upper_case_globals)]
pub(crate) fn live_table_join_read_program(
    inner: &ConnectionInner,
    stmt: Option<&Stmt>,
    raw_sql: &str,
    n_param: usize,
    bound_values: Option<&[Value]>,
) -> Option<Arc<Program>> {
    use sqliters_syntax::{JoinType, SelectCore, TableOrSubquery};
    use sqliters_vdbe::opcodes::*;

    let Some(Stmt::Select(select)) = stmt else { return None };
    let SelectCore::Select { from: Some(from), distinct: false, .. } = &select.body.head
    else { return None };
    let [join] = from.joins.as_slice() else { return None };
    if !select.ctes.is_empty() || !select.body.compounds.is_empty()
        || !matches!(join.join_type, JoinType::Inner | JoinType::Cross)
        || join.natural || join.constraint.is_some()
    {
        return None;
    }
    let root = |source: &TableOrSubquery| {
        let TableOrSubquery::Table { name, table_args: None, .. } = source else { return None };
        let (db, table) = inner.db_set.find_user_table_in_set(name)?;
        (db == DatabaseId::MAIN && table.root_pgno > 1 && !table.without_rowid)
            .then_some(table.root_pgno as i32)
    };
    let left = root(&from.head)?;
    let right = root(&join.right)?;
    if left == right {
        return None;
    }
    let program = read_machine_program(
        inner, stmt, raw_sql, n_param, ReadMachineScope::LiveTableJoin, bound_values, None,
    ).ok()??;
    if program.btree_mask != 1 || !program.a_op.iter().all(|op| {
        matches!(op.opcode,
            OP_Init | OP_Halt | OP_Transaction | OP_Goto | OP_Noop | OP_OpenRead | OP_Close
            | OP_Rewind | OP_Last | OP_Next | OP_Prev | OP_Rowid | OP_Column | OP_RealAffinity
            | OP_ResultRow | OP_Integer | OP_Int64 | OP_Real | OP_String8 | OP_String | OP_Null
            | OP_Variable | OP_Copy | OP_SCopy | OP_Eq | OP_Ne | OP_Lt | OP_Le | OP_Gt | OP_Ge
            | OP_IsNull | OP_NotNull | OP_If | OP_IfNot)
        && !matches!(&op.p4, P4::CollSeq(coll) if inner.collations.get_custom(&coll.name).is_some())
    }) {
        return None;
    }
    let mut rows = program.a_op.iter().enumerate().filter(|(_, op)| op.opcode == OP_ResultRow);
    let (result_row, _) = rows.next()?;
    if rows.next().is_some() {
        return None;
    }
    let mut opens = program.a_op.iter().filter(|op| op.opcode == OP_OpenRead);
    let first = opens.next()?;
    let second = opens.next()?;
    let roots = (first.p2, second.p2);
    if opens.next().is_some() || first.p3 != 0 || second.p3 != 0 || first.p1 == second.p1
        || (roots != (left, right) && roots != (right, left))
    {
        return None;
    }
    [first, second].iter().all(|open| {
        program.a_op.iter().skip(result_row + 1).any(|op| {
            matches!(op.opcode, OP_Next | OP_Prev) && op.p1 == open.p1 && op.p2 as usize <= result_row
        })
    }).then_some(program)
}

fn read_codegen_blocker(_inner: &ConnectionInner) -> Option<&'static str> {
    None
}

fn read_machine_program(
    inner: &ConnectionInner, stmt: Option<&Stmt>, raw_sql: &str, n_param: usize, scope: ReadMachineScope, bound_values: Option<&[Value]>,
    precompiled: Option<Box<Program>>,
) -> Result<Option<Arc<Program>>> {
    // (a SELECT, or a pragma whose program only reads: integrity_check, page_count,
    // freelist_count, the header values, table_info, ...)
    let select = match stmt {
        Some(Stmt::Select(select)) => Some(select),
        Some(stmt @ Stmt::Pragma { .. })
            if crate::engine::classify_stmt_category(stmt) == crate::engine::StmtCategory::Read =>
        {
            None
        }
        _ => return Ok(None),
    };
    if let Some(blocker) = read_codegen_blocker(inner) {
        trace(blocker, raw_sql);
        return Ok(None);
    }
    if select.is_none()
        && ["BINARY", "NOCASE", "RTRIM"].iter().any(|name| inner.collations.get_custom(name).is_some())
    {
        // C compares the index keys of the pragma's program (integrity_check) with the
        // application's replacement of a built-in collating sequence; the machine binds the
        // three built-ins itself (docs/ACIK_MADDELER.md Y-01, F1.8)
        trace("fallback: application-defined built-in collation", raw_sql);
        return Ok(None);
    }
    if select.is_some_and(|select| crate::engine::schema_free_read_has_collation_override(select, &inner.collations)) {
        trace("fallback: registered scalar collation override", raw_sql);
        return Ok(None);
    }
    let prepared = if scope == ReadMachineScope::SchemaFree {
        match crate::cgen::c_prepare(inner, raw_sql).0 {
            PrepareResult::Program(p) if p.n_var as usize == n_param && empty_program_path(&p) => {
                trace("machine: empty schema-free path", raw_sql);
                return Ok(Some(Arc::new(*p)));
            }
            result => Some(result),
        }
    } else {
        precompiled.map(PrepareResult::Program)
    };
    match prepared.unwrap_or_else(|| match bound_values {
        Some(values) => crate::cgen::c_prepare_bound(inner, raw_sql, values).0,
        None => crate::cgen::c_prepare(inner, raw_sql).0,
    }) {
        PrepareResult::Program(mut p) => {
            if scope == ReadMachineScope::Like && !crate::cgen::program_has_like(&p) { return Ok(None); }
            if scope == ReadMachineScope::SchemaFree && p.btree_mask != 0 { return Ok(None); }
            if scope == ReadMachineScope::TextRegister && !crate::cgen::text_register_read(&p) {
                return Ok(None);
            }
            if matches!(scope, ReadMachineScope::RowCase | ReadMachineScope::LiveTableJoin)
                && !p.read_only
            {
                return Ok(None);
            }
            if p.explain != 0 {
                return Ok(None);
            }
            let mut table_scan = false;
            if let Some(Stmt::Select(select)) = stmt
                && let Some((table_root, index_root)) =
                    crate::engine::mixed_collation_table_scan(select, &inner.db_set, &inner.collations)
                && opens_main_root(&p, index_root, true)
            {
                let PrepareResult::Program(table_program) =
                    crate::cgen::c_prepare_table_scan(inner, raw_sql, bound_values, table_root)
                else {
                    trace("fallback: mixed index table scan", raw_sql);
                    return Ok(None);
                };
                if !opens_main_root(&table_program, table_root, false)
                    || opens_main_root(&table_program, index_root, true)
                {
                    trace("fallback: mixed index table scan", raw_sql);
                    return Ok(None);
                }
                p = table_program;
                table_scan = true;
            }
            let unsupported = if scope == ReadMachineScope::RowCase && inner.collations.get_custom("BINARY").is_none() {
                let grouped_case = matches!(stmt, Some(Stmt::Select(select))
                    if select.ctes.is_empty() && select.body.compounds.is_empty()
                        && matches!(&select.body.head, sqliters_syntax::SelectCore::Select { group_by, .. }
                            if !group_by.is_empty()));
                let distinct_case = matches!(stmt, Some(Stmt::Select(select))
                    if select.ctes.is_empty() && select.body.compounds.is_empty()
                        && matches!(&select.body.head, sqliters_syntax::SelectCore::Select { distinct: true, group_by, .. }
                            if group_by.is_empty()));
                let builtin_collations = inner.collations.get_custom("NOCASE").is_none()
                    && inner.collations.get_custom("RTRIM").is_none();
                sqliters_vdbe::vdbe::unsupported_reason_row_case_read(
                    &p, grouped_case, distinct_case, builtin_collations, inner.effective_encoding() as u8,
                )
            } else {
                unsupported_reason(&p)
            };
            if let Some(why) = unsupported {
                trace(&format!("fallback: {why}"), raw_sql);
                return Ok(None);
            }
            if p.n_var as usize != n_param {
                trace("fallback: parameter numbering", raw_sql);
                return Ok(None);
            }
            if matches!(stmt, Some(Stmt::Select(select)) if ordered_index_collation_mismatch(inner, select, &p)) {
                trace("fallback: index collation mismatch", raw_sql);
                return Ok(None);
            }
            trace(if table_scan { "machine: mixed index table scan" } else { "machine" }, raw_sql);
            Ok(Some(Arc::new(*p)))
        }
        PrepareResult::Error { code, message, offset } => {
            // A function the engine's library has and the generator's function table does not
            // (testfixture functions of `enable_test_functions`): the engine runs the statement.
            if let Some(name) = message.strip_prefix("no such function: ")
                && (inner.functions.has_scalar_name(name)
                    || inner.functions.has_aggregate_name(name)
                    || sqliters_vdbe::builtin_scalar_flags(name, inner.runtime.enable_test_functions).is_some())
            {
                trace(&format!("fallback: generator error: {message}"), raw_sql);
                return Ok(None);
            }
            trace(&format!("machine: C compile error: {message}"), raw_sql);
            let e = SqliteError::with_extended(code, message);
            Err(e.with_offset(if offset >= 0 { offset as usize } else { SqliteError::NO_OFFSET }))
        }
        PrepareResult::Unsupported(why) => {
            trace(&format!("fallback: generator: {why}"), raw_sql);
            Ok(None)
        }
    }
}

fn opens_main_root(program: &Program, root: u32, index: bool) -> bool {
    program.a_op.iter().any(|op| {
        op.opcode == sqliters_vdbe::opcodes::OP_OpenRead
            && op.p3 == DatabaseId::MAIN.index() as i32
            && op.p2 == root as i32
            && matches!(&op.p4, P4::KeyInfo(_)) == index
    })
}

/// Follow unconditional control flow and encoding-independent integer setup.
/// Any text, cursor, function, error
/// halt, invalid jump, or cycle leaves the ordinary machine guards in force.
#[allow(non_upper_case_globals)]
fn empty_program_path(program: &Program) -> bool {
    integer_program_path(program, false)
}

/// Acyclic, data-free integer results do not evaluate collations or text.
#[allow(non_upper_case_globals)]
pub(crate) fn integer_program_path(program: &Program, rows: bool) -> bool {
    use sqliters_vdbe::opcodes::{OP_Goto, OP_Halt, OP_Init, OP_Integer, OP_ResultRow};
    if program.explain != 0 || program.btree_mask != 0 { return false; }
    let mut pc = 0usize;
    for _ in 0..program.a_op.len() {
        let Some(op) = program.a_op.get(pc) else { return false; };
        match op.opcode {
            OP_Init | OP_Goto => {
                if (op.opcode == OP_Init && pc != 0) || op.p5 != 0 { return false; }
                let Ok(next) = usize::try_from(op.p2) else { return false; };
                pc = next;
            }
            OP_Halt => return op.p1 == 0,
            OP_Integer => pc += 1,
            OP_ResultRow if rows => pc += 1,
            _ => return false,
        }
    }
    false
}

/// What C's compile result decides for a statement that writes, with the switch on.
pub(crate) enum WriteRoute {
    /// The engine prepares and runs the statement (switch off, a statement kind or a
    /// connection state the generator / the machine does not support yet).
    Engine,
    /// C's program: the machine runs it inside the engine's write statement.
    Program(Arc<Program>),
    /// C's compile error (`sqlite3_prepare` fails): message and byte offset (-1: none).
    Error { code: i32, message: String, offset: i32 },
}

/// Plain rowid writes whose assignment can keep SQLite's raw text bytes in the VM.
pub(crate) fn text_register_write(stmt: Option<&Stmt>) -> bool {
    use sqliters_syntax::InsertSource;
    let (table, uses_register) = match stmt {
        Some(Stmt::Insert(insert)) if insert.ctes.is_empty() && insert.or_conflict.is_none()
            && insert.upsert_clauses.is_empty() && insert.returning.is_empty() => {
            let InsertSource::Values(rows) = &insert.source else { return false; };
            (&insert.table, rows.iter().flatten().any(text_register_expression))
        }
        Some(Stmt::Update(update)) if update.ctes.is_empty() && update.or_conflict.is_none()
            && update.from.is_none() && update.indexed_by.is_none() && update.returning.is_empty() => {
            (&update.table, update.assignments.iter().filter(|a| !a.row_value)
                .any(|a| text_register_expression(&a.expr)))
        }
        _ => return false,
    };
    uses_register && table.schema.as_ref().is_none_or(|schema| schema.eq_ignore_ascii_case("main"))
}

fn text_register_expression(expr: &sqliters_syntax::Expr) -> bool {
    use sqliters_syntax::{Expr, FunctionArgs};
    match expr {
        Expr::FunctionCall { name, args: FunctionArgs::Exprs(args), filter: None, over: None, .. } => {
            name.eq_ignore_ascii_case("unistr") || name.eq_ignore_ascii_case("char")
                || args.iter().any(text_register_expression)
        }
        Expr::Binary { left, right, .. } => text_register_expression(left) || text_register_expression(right),
        Expr::Collate { expr, .. } | Expr::Unary { expr, .. } => text_register_expression(expr),
        _ => false,
    }
}

/// Restrict the exception to the main rowid write program and original built-ins.
#[allow(non_upper_case_globals)]
fn text_register_write_program(prog: &Program, collations: &CollationRegistry) -> bool {
    use sqliters_vdbe::opcodes::*;
    use sqliters_codegen::consts::SQLITE_FUNC_BUILTIN;
    if prog.read_only || prog.btree_mask != 1 || !prog.p_program.is_empty()
        || prog.n_res_column != 0 || !prog.a_op.iter().any(|op| op.opcode == OP_Insert)
        || prog.a_op.iter().filter(|op| op.opcode == OP_OpenWrite).count() != 1
    {
        return false;
    }
    let mut has_producer = false;
    for op in &prog.a_op {
        if matches!(op.p4, P4::KeyInfo(_))
            || matches!(&op.p4, P4::CollSeq(coll) if collations.get_custom(&coll.name).is_some())
            || matches!(op.opcode, OP_VBegin | OP_VUpdate | OP_VOpen | OP_VFilter | OP_VColumn | OP_VNext | OP_RowCell)
        {
            return false;
        }
        if matches!(op.opcode, OP_Function | OP_PureFunc) {
            let P4::FuncCtx(ctx) = &op.p4 else { return false; };
            let func = &ctx.p_func;
            if func.func_flags & SQLITE_FUNC_BUILTIN == 0 {
                return false;
            }
            if func.name.eq_ignore_ascii_case("unistr") || func.name.eq_ignore_ascii_case("char") {
                has_producer = true;
            } else if !["hex", "length", "octet_length", "unicode", "quote", "unistr_quote",
                        "substr", "substring", "replace"].iter()
                .any(|name| func.name.eq_ignore_ascii_case(name))
            {
                return false;
            }
        }
    }
    has_producer
}

#[allow(non_upper_case_globals)]
fn plain_fk_action_chain(program: &Program) -> bool {
    use sqliters_vdbe::opcodes::{OP_Init, OP_Program};

    let mut caller = program.a_op.as_slice();
    // The generator stores SubPrograms in reverse allocation order.
    for action in program.p_program.iter().rev() {
        let mut calls = caller.iter().filter(|op| op.opcode == OP_Program);
        let Some(P4::SubProgram(callee)) = calls.next().map(|op| &op.p4) else {
            return false;
        };
        if calls.next().is_some()
            || !Arc::ptr_eq(action, callee)
            || !action.a_op.first().is_some_and(|op| op.opcode == OP_Init && !op.p4.is_used())
        {
            return false;
        }
        caller = &action.a_op;
    }
    caller.iter().all(|op| op.opcode != OP_Program)
}

#[allow(non_upper_case_globals)]
fn fk_actions_with_terminal_branches(program: &Program) -> bool {
    use sqliters_vdbe::opcodes::{OP_Init, OP_Program};

    let mut entries = program.a_op.iter().filter(|op| op.opcode == OP_Program);
    let (Some(first), Some(second), None) = (entries.next(), entries.next(), entries.next()) else {
        return false;
    };
    let mut expected = program.p_program.iter().rev();
    let mut action_of = |call: &VdbeOp| {
        let P4::SubProgram(callee) = &call.p4 else {
            return None;
        };
        let action = expected.next()?;
        (Arc::ptr_eq(action, callee)
            && action.a_op.first().is_some_and(|op| op.opcode == OP_Init && !op.p4.is_used()))
            .then_some(action)
    };
    // The root has two direct actions. Each action may call one
    // registered terminal subprogram.
    for entry in [first, second] {
        let Some(action) = action_of(entry) else {
            return false;
        };
        let mut calls = action.a_op.iter().filter(|op| op.opcode == OP_Program);
        if let Some(call) = calls.next() {
            let Some(nested) = action_of(call) else {
                return false;
            };
            if calls.next().is_some() || nested.a_op.iter().any(|op| op.opcode == OP_Program) {
                return false;
            }
        }
    }
    expected.next().is_none()
}

#[allow(non_upper_case_globals)]
fn parent_fk_counter_program(
    program: &Program,
    collations: &CollationRegistry,
    scope: crate::engine::ParentFkProgramScope,
) -> bool {
    use crate::engine::ParentFkProgramScope;
    use sqliters_vdbe::opcodes::*;
    let action_count = program.p_program.len();
    let matches_scope = match scope {
        ParentFkProgramScope::SingleRelation => action_count <= 1 || plain_fk_action_chain(program),
        ParentFkProgramScope::SiblingActions(count) => action_count == count
            || (count == 2
                && matches!(action_count, 3 | 4)
                && fk_actions_with_terminal_branches(program)),
    };
    if program.read_only || program.btree_mask != 1 || program.n_res_column != 0 || !matches_scope {
        return false;
    }
    let actions = program.p_program.iter();
    program.a_op.iter().any(|op| op.opcode == OP_FkCounter)
        && actions.clone().all(|action| action.a_op.iter().any(|op| op.opcode == OP_Param))
        && program.a_op.iter().chain(actions.flat_map(|action| &action.a_op)).all(|op| {
            !matches!(op.opcode, OP_VBegin | OP_VUpdate | OP_VOpen | OP_VFilter | OP_VColumn
                | OP_VNext | OP_RowCell | OP_Function | OP_PureFunc)
                && !matches!(&op.p4, P4::CollSeq(coll) if collations.get_custom(&coll.name).is_some())
        })
}

pub(crate) fn is_returning_dml(stmt: Option<&Stmt>) -> bool {
    match stmt {
        Some(Stmt::Insert(s)) => !s.returning.is_empty(),
        Some(Stmt::Update(s)) => !s.returning.is_empty(),
        Some(Stmt::Delete(s)) => !s.returning.is_empty(),
        _ => false,
    }
}

/// An INSERT whose rows come from a recursive common table expression: C's program inserts
/// each row as the recursion produces it (so an error or a write stops the recursion),
/// while the engine computes the whole source first, without end when the recursion has
/// none. Such a statement runs C's program.
pub(crate) fn insert_from_recursive_cte(stmt: Option<&Stmt>) -> bool {
    use sqliters_syntax::{InsertSource, SelectCore, TableOrSubquery};
    let Some(Stmt::Insert(ins)) = stmt else { return false };
    let names_itself = |cte: &sqliters_syntax::CommonTableExpr| {
        let body = &cte.query.body;
        !body.compounds.is_empty()
            && std::iter::once(&body.head).chain(body.compounds.iter().map(|(_, c)| c)).any(|core| {
                let SelectCore::Select { from: Some(from), .. } = core else { return false };
                std::iter::once(&from.head).chain(from.joins.iter().map(|j| &j.right)).any(|t| {
                    matches!(t, TableOrSubquery::Table { name, .. }
                        if name.schema.is_none() && name.name.eq_ignore_ascii_case(&cte.name))
                })
            })
    };
    let source_ctes = match &ins.source {
        InsertSource::Select(sel) => sel.ctes.as_slice(),
        _ => &[],
    };
    ins.ctes.iter().chain(source_ctes).any(names_itself)
}

/// An INSERT, UPDATE or DELETE the engine's validator refused: whether it is valid is decided
/// by C's code generator. A statement it compiles runs its program on the machine (UTF-8
/// databases, programs the machine runs); one it refuses fails with C's error; `None` leaves
/// the engine's error.
pub(crate) fn refused_write_program(
    inner: &ConnectionInner,
    stmt: Option<&Stmt>,
    raw_sql: &str,
) -> Result<Option<Arc<Program>>> {
    if !matches!(stmt, Some(Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_)))
        || inner.authorizer.is_some()
        || inner.effective_encoding() != TextEncoding::Utf8
        || inner.mutation_pipeline.is_trace_enabled()
        || !inner.db_set.open_blobs().is_empty()
    {
        return Ok(None);
    }
    match crate::cgen::c_prepare(inner, raw_sql).0 {
        PrepareResult::Program(p) => {
            if p.explain != 0 {
                return Ok(None);
            }
            if let Some(why) = sqliters_vdbe::vdbe::unsupported_reason_write(&p) {
                trace(&format!("fallback: {why}"), raw_sql);
                return Ok(None);
            }
            trace("machine: write the engine refused", raw_sql);
            Ok(Some(Arc::new(*p)))
        }
        PrepareResult::Error { code, message, offset } => {
            if let Some(name) = message.strip_prefix("no such function: ")
                && (inner.functions.has_scalar_name(name)
                    || inner.functions.has_aggregate_name(name)
                    || sqliters_vdbe::builtin_scalar_flags(name, inner.runtime.enable_test_functions).is_some())
            {
                return Ok(None);
            }
            Err(SqliteError::with_extended(code, message)
                .with_offset(usize::try_from(offset).unwrap_or(SqliteError::NO_OFFSET)))
        }
        PrepareResult::Unsupported(_) => Ok(None),
    }
}

/// A COLLATE clause of the statement names a collating sequence the connection does not
/// have: whether that is an error, and when, is the code generator's decision, since
/// sqlite3LocateCollSeq runs only where the sequence is used (a comparison, a compound
/// SELECT, an ORDER BY), not where it is named (an assigned value). Such a write is
/// compiled by C's code generator: its program runs, or its error is the prepare's.
pub(crate) fn names_unknown_collation(inner: &ConnectionInner, raw_sql: &str) -> bool {
    let Ok(tokens) = sqliters_syntax::tokenize(raw_sql) else { return false };
    tokens.windows(2).any(|pair| {
        pair[0].kind == sqliters_syntax::TokenKind::Collate
            && !inner.collations.has_collation(&sqliters_syntax::dequote(pair[1].text))
    })
}

/// The route of an INSERT / UPDATE / DELETE (also with a WITH prefix): C's compile result —
/// the program or C's error — decides before the engine's own prepare (diagnostic switch
/// `SQLITERS_VDBE_EXEC`). The second value: C's `sqlite3Init()` loaded the schemas during the
/// compilation.
/// `PRAGMA optimize`: pragma.c codes an OP_SqlExec of "ANALYZE ..." for each table that needs
/// it (after sqlite3BeginWriteOperation), so it runs as a write program
pub(crate) fn is_optimize_pragma(stmt: Option<&Stmt>) -> bool {
    matches!(stmt, Some(Stmt::Pragma { name, .. }) if name.eq_ignore_ascii_case("optimize"))
}

pub(crate) fn machine_write_program(
    inner: &ConnectionInner,
    stmt: Option<&Stmt>,
    raw_sql: &str,
    bound_partial: Option<(u32, PartialIndexBinding<'_>)>,
) -> (WriteRoute, bool) {
    let use_codegen_switch = exec_switch_on();
    let standard_write = use_codegen_switch;
    let returning_scope = is_returning_dml(stmt);
    let recursive_scope = !use_codegen_switch
        && inner.effective_encoding() == TextEncoding::Utf8
        && insert_from_recursive_cte(stmt);
    let scoped_text = !standard_write && text_register_write(stmt);
    let collation_scope = !use_codegen_switch
        && inner.effective_encoding() == TextEncoding::Utf8
        && names_unknown_collation(inner, raw_sql);
    let fk_scope = if !standard_write && inner.foreign_keys {
        crate::engine::parent_fk_counter_program_scope(stmt, &inner.db_set)
    } else {
        None
    };
    if !use_codegen_switch && !returning_scope && !scoped_text && fk_scope.is_none() && !recursive_scope
        && !collation_scope
    {
        return (WriteRoute::Engine, false);
    }
    if !matches!(
        stmt,
        Some(
            Stmt::Insert(_)
                | Stmt::Update(_)
                | Stmt::Delete(_)
                | Stmt::CreateIndex(_)
                | Stmt::CreateTable(_)
                | Stmt::DropTable { .. }
                | Stmt::DropIndex { .. }
                | Stmt::DropView { .. }
                | Stmt::DropTrigger { .. }
                | Stmt::CreateView(_)
                | Stmt::CreateTrigger(_)
                | Stmt::CreateTableAs { .. }
                | Stmt::CreateVirtualTable { .. }
                | Stmt::Analyze(_)
                | Stmt::Reindex(_)
                | Stmt::AlterTable { .. }
                | Stmt::Begin { .. }
                | Stmt::Commit
                | Stmt::Rollback { .. }
                | Stmt::Savepoint(_)
                | Stmt::Release(_)
        )
    ) && !is_optimize_pragma(stmt)
    {
        return (WriteRoute::Engine, false);
    }
    if stmt.and_then(|stmt| crate::engine::MixedIndexWrite::from_stmt(stmt, true)).is_some_and(|write| {
        crate::engine::mixed_index_write(write, &inner.db_set, &inner.collations)
    }) {
        trace("fallback: mixed index write snapshot", raw_sql);
        return (WriteRoute::Engine, false);
    }
    if inner.mutation_pipeline.is_trace_enabled() {
        // (the engine's own row-mutation trace, `Connection::set_mutation_trace_enabled`: not
        // a C feature; the machine does not record it)
        trace("fallback: mutation trace", raw_sql);
        return (WriteRoute::Engine, false);
    }
    if matches!(stmt, Some(Stmt::CreateIndex(_))) && inner.collations.get_custom("BINARY").is_some() {
        trace("fallback: application-defined BINARY collation", raw_sql);
        return (WriteRoute::Engine, false);
    }
    if matches!(stmt, Some(Stmt::Reindex(_)))
        && ["BINARY", "NOCASE", "RTRIM"].iter().any(|name| inner.collations.get_custom(name).is_some())
    {
        // (sqlite3RefillIndex sorts the keys with the application's replacement of a built-in
        // collating sequence; the machine binds the three built-ins itself - Y-01, F1.8)
        trace("fallback: application-defined built-in collation", raw_sql);
        return (WriteRoute::Engine, false);
    }
    if let Some(Stmt::Update(update)) = stmt
        && crate::engine::rowid_update_collation_operands(update, &inner.db_set, &inner.collations).is_some()
    {
        trace("fallback: registered UPDATE WHERE collation", raw_sql);
        return (WriteRoute::Engine, false);
    }
    let (r, _, loaded) = match bound_partial {
        Some((root, binding)) => crate::cgen::c_prepare_bound_partial_index(inner, raw_sql, root, binding),
        None => crate::cgen::c_prepare(inner, raw_sql),
    };
    let route = match r {
        PrepareResult::Program(p) => {
            let fk_program = fk_scope.is_some_and(|scope| {
                parent_fk_counter_program(&p, &inner.collations, scope)
            });
            let returning_program = returning_scope && has_parkable_returning_tail(&p);
            if p.explain != 0
                || !(standard_write
                    || recursive_scope
                    || collation_scope
                    || returning_program
                    || scoped_text && text_register_write_program(&p, &inner.collations)
                    || fk_program)
            {
                return (WriteRoute::Engine, loaded);
            }
            let unsupported = if fk_program {
                sqliters_vdbe::vdbe::unsupported_reason_fk_action_write(&p, inner.effective_encoding() as u8)
            } else if returning_program && !standard_write && !recursive_scope && !collation_scope {
                sqliters_vdbe::vdbe::unsupported_reason_returning_write(&p, inner.effective_encoding() as u8)
            } else {
                sqliters_vdbe::vdbe::unsupported_reason_write(&p)
            };
            if let Some(why) = unsupported {
                trace(&format!("fallback: {why}"), raw_sql);
                return (WriteRoute::Engine, loaded);
            }
            // (a virtual table the program scans gets C's idxNum / idxStr / argv through
            // VirtualCursor::filter_c: every module of the engine takes C's plan there, D35)
            if p.a_op.iter().any(|op| op.opcode == sqliters_vdbe::opcodes::OP_RowCell) {
                // insert.c xferOptimization: "#ifdef SQLITE_TEST sqlite3_xferopt_count++" (the
                // transfer is coded)
                inner.db_set.record_xferopt();
            }
            trace("machine", raw_sql);
            WriteRoute::Program(Arc::new(*p))
        }
        PrepareResult::Error { .. } if !standard_write && !recursive_scope && !collation_scope => {
            WriteRoute::Engine
        }
        PrepareResult::Error { code, message, offset } => {
            // A function the engine's library has and the generator's function table does not
            // (testfixture functions of `enable_test_functions`): the engine runs the statement.
            if let Some(name) = message.strip_prefix("no such function: ")
                && (inner.functions.has_scalar_name(name)
                    || inner.functions.has_aggregate_name(name)
                    || sqliters_vdbe::builtin_scalar_flags(name, inner.runtime.enable_test_functions).is_some())
            {
                trace(&format!("fallback: generator error: {message}"), raw_sql);
                return (WriteRoute::Engine, loaded);
            }
            trace(&format!("machine: C compile error: {message}"), raw_sql);
            WriteRoute::Error { code, message, offset }
        }
        PrepareResult::Unsupported(why) => {
            trace(&format!("fallback: generator: {why}"), raw_sql);
            WriteRoute::Engine
        }
    };
    (route, loaded)
}

/// The names of the result columns of `prog` (`sqlite3_column_name`), when it has them all.
pub(crate) fn column_names(prog: &Program) -> Option<Vec<String>> {
    let n = usize::from(prog.n_res_column);
    let alloc = usize::from(prog.n_res_alloc);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(prog.a_col_name.get(i + COLNAME_NAME * alloc)?.clone()?);
    }
    Some(out)
}

/// The declared types of the result columns (`COLNAME_DECLTYPE`, sqlite3_column_decltype).
pub(crate) fn column_decltypes(prog: &Program) -> Vec<Option<String>> {
    let n = usize::from(prog.n_res_column);
    let alloc = usize::from(prog.n_res_alloc);
    (0..n)
        .map(|i| {
            prog.a_col_name
                .get(i + sqliters_vdbe::vdbeaux::COLNAME_DECLTYPE * alloc)
                .cloned()
                .flatten()
        })
        .collect()
}

/// The connection as the machine sees it for one `sqlite3_step`.
/// The tables whose row estimate C's live table objects raised while an alter.c function
/// parsed a CREATE INDEX (`sqlite3DefaultRowEst()`): see `DbSlot::c_rowest_tables`.
fn note_rowest_tables(db_set: &mut DatabaseSet, rowest: Vec<(usize, String)>) {
    for (i_db, table) in rowest {
        if let Some(slot) = db_set.slot_mut(DatabaseId(i_db)) {
            slot.c_rowest_tables.insert(table);
        }
    }
}

pub(crate) struct MachineHost<'a> {
    inner: &'a mut ConnectionInner,
    prepared_functions: Option<&'a FunctionRegistry>,
    scoped_connection: Option<&'a Arc<crate::ConnectionShared>>,
    sort_worker_conn_id: Option<u64>,
    pub encoding: TextEncoding,
}

impl<'a> MachineHost<'a> {
    /// (rtreecheck() needs the connection's statement context: Program::needs_connection
    /// runs such a program on WriteHost)
    fn call_rtreecheck(&mut self, _args: &[RuntimeValue], marker: SqliteError) -> Result<RuntimeValue> {
        Err(marker)
    }

    pub(crate) fn new(inner: &'a mut ConnectionInner) -> MachineHost<'a> {
        let encoding = inner.effective_encoding();
        MachineHost {
            inner,
            prepared_functions: None,
            scoped_connection: None,
            sort_worker_conn_id: None,
            encoding,
        }
    }

    fn dbs(&mut self) -> &mut DatabaseSet {
        &mut self.inner.db_set
    }

    fn colls(&self) -> &CollationRegistry {
        &self.inner.collations
    }

    fn prog(&mut self) -> &mut ProgressTracker {
        &mut self.inner.progress
    }

    fn prog_ref(&self) -> &ProgressTracker {
        &self.inner.progress
    }

    fn intr(&self) -> &std::sync::atomic::AtomicBool {
        &self.inner.active_interrupt_flag
    }

    fn fts5_aux(&mut self, name: &str, _args: &[RuntimeValue]) -> Result<RuntimeValue> {
        // (a program with virtual tables runs on WriteHost)
        Err(SqliteError::new(ErrorCode::Error, format!("unable to use function {name} in the requested context")))
    }

    fn svc(&mut self) -> ExecutionContext<'_> {
        ExecutionContext {
            interrupt_flag: &self.inner.active_interrupt_flag,
            runtime: &self.inner.runtime,
            encoding: self.encoding,
            functions: self.prepared_functions.unwrap_or(&self.inner.functions),
            collations: &self.inner.collations,
            progress: &mut self.inner.progress,
            strict_subtype: self.inner.strict_subtype,
        }
    }

    fn call_scoped_function(
        &mut self, func: &FuncDef, args: &[RuntimeValue],
    ) -> Option<Result<RuntimeValue>> {
        let shared = self.scoped_connection?;
        if func.func_flags & sqliters_codegen::consts::SQLITE_FUNC_BUILTIN != 0 {
            return None;
        }
        let invocation = self.prepared_functions.unwrap_or(&self.inner.functions)
            .scoped_scalar(&func.name, args.len())?;
        crate::call_scoped_scalar_in_session(shared, self.inner, invocation, args)
    }
}

fn pure_datetime_location(context: u16) -> &'static str {
    use sqliters_codegen::consts::{NC_GenCol, NC_IsCheck};

    let context = i32::from(context);
    if context & NC_IsCheck != 0 {
        "a CHECK constraint"
    } else if context & NC_GenCol != 0 {
        "a generated column"
    } else {
        "an index"
    }
}

/// The methods of [`VdbeHost`] that are the same for a statement that reads
/// ([`MachineHost`]) and one that writes ([`WriteHost`]).
macro_rules! host_common {
    () => {
        fn get_meta(&mut self, i_db: usize, i_cookie: i32) -> Result<u32> {
            let Some(bt) = self.btree(i_db) else {
                return Ok(0);
            };
            let h = bt.pager().header();
            // "*pMeta = get4byte(&pBt->pPage1->aData[36 + idx*4])", BTREE_DATA_VERSION apart
            Ok(match i_cookie {
                0 => h.total_freelist_pages,
                1 => h.schema_cookie,
                2 => h.schema_format,
                3 => h.default_cache_size as u32,
                4 => h.largest_root_btree_page,
                5 => if h.text_encoding_unset {
                    0
                } else if h.text_encoding_stored != 0 {
                    h.text_encoding_stored
                } else {
                    h.text_encoding
                },
                6 => h.user_version as u32,
                7 => h.incremental_vacuum_mode,
                8 => h.application_id as u32,
                15 => bt.data_version(),
                _ => return Err(SqliteError::new(ErrorCode::Internal, "vdbe: OP_ReadCookie of this cookie is not ported")),
            })
        }

        fn btree_last_page(&mut self, i_db: usize) -> Result<u32> {
            // btreePagecount(p->pBt)
            Ok(self.btree(i_db).map_or(0, |bt| bt.pager().page_count()))
        }

        fn btree_max_page_count(&mut self, i_db: usize, mx_page: u32) -> Result<u32> {
            // sqlite3PagerMaxPageCount(): "if( mxPage>0 ) pPager->mxPgno = mxPage"
            let Some(slot) = self.dbs().slot_mut(DatabaseId(i_db)) else {
                return Ok(0);
            };
            if mx_page > 0 {
                slot.max_page_count = mx_page;
            }
            Ok(slot.max_page_count)
        }

        fn find_collation(&mut self, name: &str) -> Option<CollRt> {
            self.colls().get_custom(name).map(CollRt::from_custom)
        }

        fn call_function(&mut self, func: &FuncDef, args: &[RuntimeValue]) -> Result<RuntimeValue> {
            // SQLITE_FUNC_EPHEM: the FuncDef xFindFunction of a virtual table returned
            // (sqlite3VtabOverloadFunction); FTS5's auxiliary functions run on the cursor
            // their first argument names (fts5ApiCallback)
            if func.func_flags & 0x0010 != 0
                && self.dbs().vtab_registry().fts5_aux_registry().has_auxiliary(&func.name)
            {
                return self.fts5_aux(&func.name, args);
            }
            if let Some(result) = self.call_scoped_function(func, args) {
                return result;
            }
            if func.name.eq_ignore_ascii_case("like") {
                let svc = self.svc();
                if func.func_flags & sqliters_codegen::consts::SQLITE_FUNC_BUILTIN != 0 {
                    let values: Vec<Value> = args.iter().map(|v| v.value.clone()).collect();
                    return sqliters_vdbe::eval_registered_like(&values, svc.runtime, false).map(RuntimeValue::plain);
                }
                return svc.functions.call_scalar_bound(
                    &func.name, (func.n_arg >= 0).then_some(func.n_arg as usize),
                    args, svc.runtime, svc.strict_subtype,
                );
            }
            match self.svc().call_scalar(&func.name, args) {
                // rtreecheck(): rtreeCheckTable runs SQL of its own on the connection
                Err(e) if e.code == ErrorCode::Internal && e.message == "__sqliters_builtin_rtreecheck__" => {
                    self.call_rtreecheck(args, e)
                }
                r => r,
            }
        }

        fn call_pure_function(
            &mut self,
            func: &FuncDef,
            args: &[RuntimeValue],
            context: u16,
        ) -> Result<RuntimeValue> {
            let svc = self.svc();
            if func.func_flags & sqliters_codegen::consts::SQLITE_FUNC_BUILTIN != 0
                && svc.functions.find_scalar(&func.name, args.len()).is_none()
                && let Some(result) = sqliters_vdbe::functions::eval_pure_datetime(
                    &func.name, args, svc.runtime, pure_datetime_location(context),
                )
            {
                return result;
            }
            self.call_function(func, args)
        }

        fn call_function_with_auxiliary_data(
            &mut self,
            func: &FuncDef,
            args: &[RuntimeValue],
            pure_context: Option<u16>,
            auxiliary_data: &mut sqliters_vdbe::function_aux::FunctionAuxData<'_>,
        ) -> Result<RuntimeValue> {
            // json.c: jsonCacheInsert()/jsonCacheSearch() keep the parse cache in the
            // statement's auxdata under JSON_CACHE_ID.
            let json_cache = if func.func_flags & sqliters_codegen::consts::SQLITE_FUNC_BUILTIN != 0
                && sqliters_types::json::is_json_function_name(&func.name)
            {
                let (handle, stored) = match auxiliary_data.get_keyed::<sqliters_types::json::JsonCacheHandle>(
                    sqliters_types::json::JSON_CACHE_ID,
                ) {
                    Some(h) => (std::sync::Arc::clone(h), true),
                    None => (sqliters_types::json::JsonCacheHandle::default(), false),
                };
                Some((handle.clone(), stored, sqliters_types::json::JsonCacheScope::enter(handle)))
            } else {
                None
            };
            let svc = self.svc();
            if let Some(result) = svc.functions.call_scalar_with_auxiliary_data(
                &func.name, args, svc.strict_subtype, auxiliary_data,
            ) {
                return match result {
                    // rtreecheck(): rtreeCheckTable runs SQL of its own on the connection
                    Err(e) if e.code == ErrorCode::Internal && e.message == "__sqliters_builtin_rtreecheck__" => {
                        self.call_rtreecheck(args, e)
                    }
                    r => r,
                };
            }
            let r = match pure_context {
                Some(context) => self.call_pure_function(func, args, context),
                None => self.call_function(func, args),
            };
            if let Some((handle, stored, scope)) = json_cache {
                drop(scope);
                let used = !handle.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_empty();
                if !stored && used {
                    auxiliary_data.set_keyed(sqliters_types::json::JSON_CACHE_ID, handle);
                }
            }
            r
        }

        fn agg_open(&mut self, func: &FuncDef, n_arg: usize) -> Result<usize> {
            Ok(self.svc().agg_open(&func.name, n_arg)?.0)
        }

        fn agg_step(&mut self, id: usize, args: &[RuntimeValue]) -> Result<()> {
            self.svc().agg_step(AggregateStepId(id), args)
        }

        fn agg_inverse(&mut self, id: usize, args: &[RuntimeValue]) -> Result<()> {
            self.svc().agg_inverse(AggregateStepId(id), args)
        }

        fn agg_value(&mut self, id: usize) -> Result<RuntimeValue> {
            self.svc().agg_value(AggregateStepId(id))
        }

        fn agg_finalize(&mut self, id: usize) -> Result<RuntimeValue> {
            self.svc().agg_finalize(AggregateStepId(id))
        }

        fn open_ephemeral(&mut self) -> Result<Btree> {
            // BTREE_OMIT_JOURNAL | BTREE_SINGLE on a private pager. C keeps such a b-tree in
            // memory until its cache would spill to a temporary file; here it stays in memory.
            let opts = PagerOpenOptions {
                lock_geometry: Some(self.dbs().lock_geometry()),
                db_kind: Some(DatabaseKind::PrivateTemporary),
                temp_in_memory: true,
                ..PagerOpenOptions::default()
            };
            let mut bt = Btree::open_private_temporary(Arc::clone(self.dbs().disk_vfs()), opts)?;
            let _ = bt.pager_mut().set_locking_mode(LockingMode::Exclusive);
            bt.begin_write()?;
            Ok(bt)
        }

        fn check_interrupt(&mut self) -> Result<()> {
            if self.intr().load(std::sync::atomic::Ordering::SeqCst) {
                return Err(SqliteError::new(ErrorCode::Interrupt, "interrupted"));
            }
            Ok(())
        }

        fn interrupt_connection(&mut self) {
            self.intr().store(true, std::sync::atomic::Ordering::SeqCst);
        }

        fn progress_ops(&self) -> u64 {
            self.prog_ref().interval()
        }

        fn progress_invoke(&mut self) -> Result<bool> {
            self.prog().invoke()
        }

        fn table_info(&mut self, name: &str) -> Option<Arc<TableRt>> {
            // (the operand carries the name only: the table is looked up as sqlite3FindTable
            // does — TEMP before MAIN, then the attached databases; OP_TypeCheck is coded for
            // STRICT tables only)
            let n = self.dbs().slot_count();
            let order = [1usize, 0].into_iter().chain(2..n);
            for i in order {
                let Some(slot) = self.dbs().slot(DatabaseId(i)) else {
                    continue;
                };
                if slot.btree.is_none() {
                    continue;
                }
                if let Some(t) = slot.schema.tables.iter().find(|t| t.strict && t.name.eq_ignore_ascii_case(name)) {
                    let cols = t
                        .columns
                        .iter()
                        .map(|c| TableColRt {
                            name: c.name.clone(),
                            affinity: match c.affinity {
                                sqliters_types::TypeAffinity::Blob => 0x41,
                                sqliters_types::TypeAffinity::Text => 0x42,
                                sqliters_types::TypeAffinity::Numeric => 0x43,
                                sqliters_types::TypeAffinity::Integer => 0x44,
                                sqliters_types::TypeAffinity::Real => 0x45,
                            },
                            // sqlite3StdType[]: the standard type names of a STRICT table
                            e_ctype: match c.type_name.to_ascii_uppercase().as_str() {
                                "ANY" => COLTYPE_ANY,
                                "BLOB" => COLTYPE_BLOB,
                                "INT" => COLTYPE_INT,
                                "INTEGER" => COLTYPE_INTEGER,
                                "REAL" => COLTYPE_REAL,
                                "TEXT" => COLTYPE_TEXT,
                                _ => COLTYPE_CUSTOM,
                            },
                            generated: c.generated.is_some(),
                            is_virtual: c.generated.as_ref().is_some_and(|(_, stored)| !*stored),
                        })
                        .collect();
                    return Some(Arc::new(TableRt { name: t.name.clone(), cols }));
                }
            }
            None
        }

        fn index_expr_mask(&mut self, i_db: usize, name: &str) -> u64 {
            // sqlite3VdbeFindIndexKey: "for(ii=0; ii<MIN(pIdx->nColumn, BMS); ii++){ iCol =
            // pIdx->aiColumn[ii]; if( iCol==XN_EXPR || (iCol>=0 && (pIdx->pTable->aCol[iCol]
            // .colFlags & COLFLAG_VIRTUAL)) ) mask |= MASKBIT(ii); }" (the trailing rowid / PRIMARY
            // KEY columns of an index are never expressions or generated columns)
            let Some(slot) = self.dbs().slot(DatabaseId(i_db)) else {
                return 0;
            };
            let Some(ix) = slot.schema.indexes.iter().find(|ix| ix.name.eq_ignore_ascii_case(name)) else {
                return 0;
            };
            let tab = slot.schema.tables.iter().find(|t| t.name.eq_ignore_ascii_case(&ix.table_name));
            let mut mask = 0u64;
            for (ii, ic) in ix.columns.iter().enumerate().take(64) {
                let is_virtual = match ic.col_idx {
                    None => true,
                    Some(ci) => tab
                        .and_then(|t| t.columns.get(ci))
                        .is_some_and(|c| c.generated.as_ref().is_some_and(|(_, stored)| !*stored)),
                };
                if is_virtual {
                    mask |= 1u64 << ii;
                }
            }
            mask
        }

        fn sorter_vfs(&mut self) -> Option<Arc<dyn sqliters_vfs::Vfs>> {
            Some(Arc::clone(self.dbs().disk_vfs()))
        }

        fn sorter_spill_sink(&mut self) -> Option<Arc<std::sync::atomic::AtomicU64>> {
            Some(Arc::clone(&self.dbs().sorter_spill))
        }

        fn sorter_worker_threads(&mut self) -> i32 {
            if self.colls().get_custom("BINARY").is_some() {
                return 0;
            }
            self.dbs().worker_threads_limit
        }

        fn sorter_has_stock_collation(&self, name: &str) -> bool {
            has_stock_sorter_collation(self.colls(), name)
        }

        fn sorter_mmap_limit(&mut self) -> i32 {
            self.dbs().sorter_mmap_limit()
        }

        #[cfg(feature = "test-diagnostics")]
        fn take_window_sort_reserve_fault(&mut self) -> bool {
            self.dbs().take_window_sort_reserve_fault()
        }

        fn share_sorter_mmap_limit(&mut self) -> Option<Arc<AtomicI32>> {
            Some(self.dbs().share_sorter_mmap_limit())
        }

        fn sorter_config(&mut self) -> (i64, i64, bool) {
            let bt = self.dbs().main_btree();
            (i64::from(bt.pager().page_size()), i64::from(bt.cache_size()), self.dbs().temp_store().is_memory())
        }

        fn journal_mode_name(&mut self, i_db: usize) -> &'static str {
            self.btree(i_db).map_or("delete", |bt| bt.pager().journal_mode().as_str())
        }
    };
}

impl VdbeHost for MachineHost<'_> {
    /// alter.c's SQL functions on the connection's schema
    fn alter_function(&mut self, name: &str, args: &[sqliters_vdbe::vdbemem::Mem]) -> Result<sqliters_vdbe::vdbemem::Mem> {
        let inner = &*self.inner;
        let fk = &inner.deferred_fk_suspects;
        let misses = std::cell::RefCell::new(Vec::new());
        let (r, rowest) = crate::cgen::run_alter_function(
            &crate::cgen::DbState::of_inner(inner),
            &inner.functions,
            &inner.collations,
            fk.n_deferred_cons > 0 || fk.n_deferred_imm_cons > 0,
            name,
            args,
            &misses,
        );
        note_rowest_tables(&mut self.inner.db_set, rowest);
        r
    }

    /// `sqlite3ExpirePreparedStatements(db, iCode)` (OP_Expire with P1 0)
    fn expire_prepared_statements(&mut self, advisory: bool) {
        if advisory {
            self.inner.advisory_expire_generation += 1;
        } else {
            self.inner.db_set.c_expire_all();
        }
    }

    fn query_only(&self) -> bool {
        self.inner.db_set.c_query_only()
    }
    fn binary_sorter_worker_threads(&mut self) -> i32 {
        self.dbs().worker_threads_limit
    }

    fn find_worker_sort_collation(&mut self, name: &str) -> Option<CollRt> {
        let conn_id = self.sort_worker_conn_id?;
        let mut collation = self.inner.collations.get_custom(name)?;
        let compare = Arc::clone(&collation.comparator);
        collation.comparator = Arc::new(move |left, right| {
            // Keep the connection gate's callback rules on a PMA thread too.
            let _active = (!crate::is_conn_active_on_current_thread(conn_id))
                .then(|| crate::ActiveConnStackGuard::push(conn_id));
            compare(left, right)
        });
        Some(CollRt::from_custom(collation))
    }

    fn limit_length(&self) -> i32 {
        self.inner.runtime.effective_length_limit()
    }

    fn sorter_has_worker_table_key(&self, read: &VdbeOp, keys: &[VdbeOp]) -> bool {
        self.inner.db_set.main_slot().btree.as_ref()
            .is_some_and(|btree| btree.transaction_state() != TransactionState::Open)
            && has_worker_sort_table_key(&self.inner.db_set, self.encoding, read, keys)
    }

    fn sorter_has_declared_unique_key(&self, root: u32, keys: &[VdbeOp]) -> bool {
        self.inner.db_set.main_slot().btree.as_ref()
            .is_some_and(|btree| btree.transaction_state() != TransactionState::Open)
            && has_declared_unique_sort_key(&self.inner.db_set, root, keys)
    }

    fn open_limit_sort_index(&mut self) -> Result<Btree> {
        if self.inner.db_set.temp_store().is_memory() {
            return self.open_ephemeral();
        }
        let opts = PagerOpenOptions {
            lock_geometry: Some(self.inner.db_set.lock_geometry()),
            ..PagerOpenOptions::default()
        };
        let mut index = Btree::open_transient_index(Arc::clone(self.inner.db_set.disk_vfs()), opts)?;
        index.begin_write()?;
        Ok(index)
    }

    fn text_encoding(&self) -> TextEncoding { self.encoding }
    fn btree(&mut self, i_db: usize) -> Option<&mut Btree> {
        self.inner.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut())
    }

    fn begin_read_trans(&mut self, i_db: usize) -> Result<(u32, i32)> {
        let ahead = self.inner.db_set.c_cookie_ahead();
        let Some(slot) = self.inner.db_set.slot(DatabaseId(i_db)) else {
            return Err(SqliteError::new(ErrorCode::Error, format!("unknown database index {i_db}")));
        };
        // OP_Transaction: "rc = sqlite3BtreeBeginTrans(pBt, pOp->p2, &iMeta)". The step usually
        // began the read transactions before the program ran (then this is a no-op, as in C
        // when the b-tree is already in a transaction); one it did not begin is begun here,
        // and iMeta is then read from the file, so a schema another connection changed fails
        // the program's cookie check (SQLITE_SCHEMA).
        if slot.btree.as_ref().is_some_and(|bt| bt.transaction_state() == TransactionState::Open) {
            let inst = slot.schema_instance_id;
            let inner = &mut *self.inner;
            let bt = inner.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut()).expect("checked");
            inner.busy_policy.retry_btree(bt, |b| b.begin_read())?;
            inner.machine_lazy_reads.push(inst);
            let slot = inner.db_set.slot(DatabaseId(i_db)).expect("checked");
            let meta = slot.schema.schema_cookie + u32::from(ahead == Some(i_db));
            let file_cookie = slot.btree.as_ref()
                .filter(|_| slot.schema.loaded)
                .map(|bt| bt.pager().header().schema_cookie);
            return Ok(match file_cookie {
                Some(cookie) if ahead != Some(i_db) && cookie != meta => (cookie, slot.c_generation),
                _ => (meta, slot.c_generation),
            });
        }
        Ok((slot.schema.schema_cookie + u32::from(ahead == Some(i_db)), slot.c_generation))
    }

    host_common!();
}

/// The connection as the machine sees it for a statement that writes: the engine's write
/// statement context (`ExecContext`), whose transaction, statement-journal and commit logic
/// the machine uses as the engine's own executor does.
pub(crate) struct WriteHost<'a, 'c> {
    pub ctx: &'a mut ExecContext<'c>,
    pub encoding: TextEncoding,
    /// A transaction-control statement (`BEGIN`, `COMMIT`, `SAVEPOINT`, …): `OP_Transaction`
    /// skips a database whose b-tree is not open (`if( pBt )`: the TEMP database before its
    /// first use; C's DML opens it while it prepares, the engine at `ensure_write_db`).
    pub control: bool,
    /// The place in `ExecContext::savepoints` of the savepoint the running `OP_Savepoint`
    /// operates on (set by `savepoint_close`, read by `vtab_savepoint`).
    pub sp_pos: usize,
    /// A statement that reads (a SELECT with virtual tables): `OP_Transaction` finds the read
    /// transactions the engine's read step began, as [`MachineHost`] does.
    pub read_stmt: bool,
}

impl WriteHost<'_, '_> {
    /// `sqlite3_exec()` of a SELECT on the connection by the running statement: its rows, traced
    /// as a nested statement. `None` when the machine cannot run C's program of it.
    fn nested_select(&mut self, sql: &str) -> Result<Option<Vec<Vec<Value>>>> {
        let (res, _) = {
            let ctx = &*self.ctx;
            crate::cgen::prepare_nested(
                &crate::cgen::DbState::of_ctx(ctx),
                ctx.functions,
                ctx.collations,
                sql,
                false,
                None,
            )
        };
        let prog = match res {
            PrepareResult::Program(p) => p,
            PrepareResult::Error { code, message, .. } => return Err(SqliteError::with_extended(code, message)),
            PrepareResult::Unsupported(_) => return Ok(None),
        };
        if sqliters_vdbe::vdbe::unsupported_reason(&prog).is_some() {
            return Ok(None);
        }
        let mut vm = Vdbe::new(Arc::new(*prog));
        vm.rewind();
        let trace = nested_trace_start(self.ctx, sql)?;
        let mut rows = Vec::new();
        let r = (|| -> Result<()> {
            while vm.exec(self)? {
                rows.push(vm.result_row().iter().map(Mem::to_value).collect());
                nested_trace_row(self.ctx, &trace, sql)?;
            }
            Ok(())
        })();
        if vm.not_halted {
            vm.halt(self);
        }
        self.ctx.progress.add_ops(vm.n_vm_step);
        nested_trace_end(self.ctx, trace, sql)?;
        r?;
        Ok(Some(rows))
    }

    /// `OP_ParseSchema` with P4 NULL (ALTER TABLE, alter.c `renameReloadSchema()`):
    /// "sqlite3ExpireStmtsUsingSchema(db, iDb, p); sqlite3SchemaClear(db->aDb[iDb].pSchema);
    /// rc = sqlite3InitOne(db, iDb, &p->zErrMsg, pOp->p5); db->mDbFlags |=
    /// DBFLAG_SchemaChange; p->expired = 0;". The rows of the schema table are read and checked
    /// as C's load parses them (`p5`, INITFLAG_Alter*, words the error); then the
    /// connection's catalogue is loaded again.
    fn parse_schema_reload(&mut self, i_db: usize, p5: u16) -> Result<()> {
        let (db_name, mx_page) = {
            let slot = self
                .ctx
                .db_set
                .slot(DatabaseId(i_db))
                .ok_or_else(|| SqliteError::new(ErrorCode::Error, format!("unknown database index {i_db}")))?;
            let mx = slot.btree.as_ref().map_or(0, |bt| bt.pager().page_count());
            (slot.name.clone(), mx)
        };
        // "if( pDb->pBt==0 ){ assert( iDb==1 ); DbSetProperty(db, 1, DB_SchemaLoaded); rc =
        // SQLITE_OK; goto error_out; }": the temp database before it is opened
        let has_bt = self.ctx.db_set.slot(DatabaseId(i_db)).is_some_and(|s| s.btree.is_some());
        if !has_bt {
            self.ctx.db_set.c_reparse_one_schema(i_db);
            *self.ctx.schema_generation += 1;
            *self.ctx.v1_expire_generation += 1;
            *self.ctx.schema_changed_in_tx = true;
            return Ok(());
        }
        let escaped = db_name.replace('"', "\"\"");
        let z_sql = format!("SELECT*FROM\"{escaped}\".sqlite_master ORDER BY rowid");
        let rows = match self.read_schema_table(&z_sql) {
            Ok(rows) => rows,
            Err(e) => {
                self.ctx.db_set.c_reset_all_schemas();
                return Err(e);
            }
        };
        self.ctx.stmt_tx.c_reloaded_rows.extend(rows.iter().map(|r| (i_db, r.name.clone(), r.sql.clone())));
        let check = {
            let ctx = &*self.ctx;
            crate::cgen::run_init_check(
                &crate::cgen::DbState::of_ctx(ctx),
                ctx.functions,
                ctx.collations,
                i_db,
                rows,
                p5,
                mx_page,
            )
        };
        if let Some((rc, msg)) = check {
            // "if( rc ){ sqlite3ResetAllSchemasOfConnection(db); sqlite3ExpirePreparedStatements(db,
            // 0); ... goto abort_due_to_error; }"
            self.ctx.db_set.c_reset_all_schemas();
            let msg = msg.unwrap_or_else(|| ErrorCode::from_raw_primary(rc).as_str().to_owned());
            return Err(SqliteError::with_extended(rc, msg));
        }
        let reload_res = if i_db == 1 {
            self.ctx.db_set.reload_temp_schema_preserving_bindings()
        } else if let Some(slot) = self.ctx.db_set.slot_mut(DatabaseId(i_db)) {
            slot.reload_schema()
        } else {
            Ok(())
        };
        if let Err(e) = reload_res {
            self.ctx.db_set.c_reset_all_schemas();
            return Err(e);
        }
        self.ctx.db_set.c_reparse_one_schema(i_db);
        self.ctx.db_set.rebind_all_collations(self.ctx.collations);
        *self.ctx.schema_generation += 1;
        *self.ctx.v1_expire_generation += 1;
        *self.ctx.schema_changed_in_tx = true;
        Ok(())
    }

    /// The rows (type, name, tbl_name, rootpage, sql) the schema query `z_sql` returns, read
    /// with a program of C's generator (as `sqlite3_exec()` runs the query of
    /// `sqlite3InitOne()` / `OP_ParseSchema`).
    fn read_schema_table(&mut self, z_sql: &str) -> Result<Vec<sqliters_codegen::build_tab::SchemaRow>> {
        let no_host = sqliters_codegen::NoHost;
        let mut db = sqliters_codegen::Db::new(&no_host);
        db.enc = match self.encoding {
            TextEncoding::Utf8 => 1,
            TextEncoding::Utf16Le => 2,
            TextEncoding::Utf16Be => 3,
        };
        db.flags ^= self.ctx.db_set.c_flags_toggled();
        db.a_db = crate::cgen::database_infos(self.ctx.db_set);
        let prog = match sqliters_codegen::prepare_parse_schema_select(db, z_sql) {
            PrepareResult::Program(p) => p,
            PrepareResult::Error { code, message, .. } => return Err(SqliteError::with_extended(code, message)),
            PrepareResult::Unsupported(why) => {
                return Err(SqliteError::new(ErrorCode::Internal, format!("OP_ParseSchema: {why}")));
            }
        };
        let mut inner_vm = Vdbe::new(Arc::new(*prog));
        inner_vm.rewind();
        let mut rows = Vec::new();
        let step_res = (|| -> Result<()> {
            while inner_vm.exec(self)? {
                let row = inner_vm.result_row();
                let text = |i: usize| match row.get(i).map(Mem::to_value) {
                    Some(Value::Null) | None => None,
                    Some(Value::Text(t)) => Some(t),
                    Some(v) => Some(v.to_text_lossy()),
                };
                rows.push(sqliters_codegen::build_tab::SchemaRow {
                    ty: text(0).unwrap_or_default(),
                    name: text(1).unwrap_or_default(),
                    tbl_name: text(2).unwrap_or_default(),
                    rootpage: row.get(3).map(Mem::int_value).unwrap_or(0).clamp(0, i64::from(u32::MAX)) as u32,
                    sql: text(4),
                });
            }
            Ok(())
        })();
        self.ctx.progress.add_ops(inner_vm.n_vm_step);
        step_res.map(|()| rows)
    }

    /// rtreecheck(): `rtreeCheckTable` on the connection (rtree.c).
    fn call_rtreecheck(&mut self, args: &[RuntimeValue], _marker: SqliteError) -> Result<RuntimeValue> {
        crate::engine::eval_rtreecheck_in_engine(self.ctx, args)
    }

    /// The bookkeeping of C's in-memory schema history that the engine's DDL keeps
    /// (`DatabaseSet::c_note_tbl_hash_change`, `c_note_created`), for a schema change made by
    /// OP_ParseSchema (`created`: the new tables of database `i_db` came from a CREATE
    /// statement) or OP_DropTable / OP_DropIndex / OP_DropTrigger. `before` is
    /// `c_tbl_names()` before the in-memory schema changed.
    fn note_c_schema_change(&mut self, i_db: usize, before: &[Vec<String>], created: bool) {
        if created {
            let after = self.ctx.db_set.c_tbl_names();
            if let (Some(b), Some(a)) = (before.get(i_db), after.get(i_db)) {
                let old: std::collections::HashSet<String> = b.iter().map(|n| n.to_ascii_lowercase()).collect();
                let new: Vec<String> = a
                    .iter()
                    .filter(|n| !old.contains(&n.to_ascii_lowercase()))
                    .cloned()
                    .collect();
                for name in new {
                    self.ctx.db_set.c_note_created(i_db, &name);
                }
            }
        }
        self.ctx.db_set.c_note_tbl_hash_change(before);
    }

    fn dbs(&mut self) -> &mut DatabaseSet {
        self.ctx.db_set
    }

    fn colls(&self) -> &CollationRegistry {
        self.ctx.collations
    }

    fn prog(&mut self) -> &mut ProgressTracker {
        self.ctx.progress
    }

    fn prog_ref(&self) -> &ProgressTracker {
        self.ctx.progress
    }

    fn intr(&self) -> &std::sync::atomic::AtomicBool {
        self.ctx.interrupt_flag
    }

    fn call_scoped_function(
        &mut self, func: &FuncDef, args: &[RuntimeValue],
    ) -> Option<Result<RuntimeValue>> {
        if func.func_flags & sqliters_codegen::consts::SQLITE_FUNC_BUILTIN != 0 {
            return None;
        }
        let invocation = self.ctx.functions.scoped_scalar(&func.name, args.len())?;
        self.ctx.publish();
        let strict = self.ctx.strict_subtype;
        Some(invocation.call(args, strict, &mut crate::engine::EngineScopedSql { ctx: self.ctx }))
    }

    fn svc(&mut self) -> ExecutionContext<'_> {
        ExecutionContext {
            interrupt_flag: self.ctx.interrupt_flag,
            runtime: &*self.ctx.runtime,
            encoding: self.encoding,
            functions: self.ctx.functions,
            collations: self.ctx.collations,
            progress: &mut *self.ctx.progress,
            strict_subtype: self.ctx.strict_subtype,
        }
    }

    fn fts5_aux(&mut self, name: &str, args: &[RuntimeValue]) -> Result<RuntimeValue> {
        let vals: Vec<Value> = args.iter().map(|a| a.value.clone()).collect();
        crate::engine::call_fts5_aux(self.ctx, name, &vals).map(RuntimeValue::plain)
    }

    /// The database of the connected virtual table a `P4_VTAB` operand names.
    fn vtab_db(&self, vt: &P4Vtab) -> Result<String> {
        match self.ctx.db_set.vtab_registry().get_connected_by_id(&vt.name, vt.id) {
            Some(e) => Ok(e.db_name.clone()),
            // (C: "if( pVtab==0 ) rc = SQLITE_LOCKED")
            None => Err(SqliteError::new(ErrorCode::Locked, "database table is locked")),
        }
    }

    /// `(iMeta, pSchema->iGeneration)` of database `i_db` once its transaction has begun.
    fn meta_and_generation(&mut self, i_db: usize) -> Result<(u32, i32)> {
        let ahead = self.ctx.db_set.c_cookie_ahead();
        let Some(slot) = self.ctx.db_set.slot(DatabaseId(i_db)) else {
            return Err(SqliteError::new(ErrorCode::Error, format!("unknown database index {i_db}")));
        };
        let meta = slot.schema.schema_cookie + u32::from(ahead == Some(i_db));
        // iMeta is read from the file once the b-tree is in a transaction: a schema another
        // connection changed since this one loaded it fails the program's cookie check
        // (SQLITE_SCHEMA, and the statement is prepared again)
        let file_cookie = slot.btree.as_ref()
            .filter(|bt| slot.schema.loaded && bt.transaction_state() != TransactionState::Open)
            .map(|bt| bt.pager().header().schema_cookie);
        Ok(match file_cookie {
            Some(cookie) if ahead != Some(i_db) && cookie != meta => (cookie, slot.c_generation),
            _ => (meta, slot.c_generation),
        })
    }
}

impl WriteHost<'_, '_> {
    /// The statements of an OP_SqlExec (`sqlite3_exec()`): each one is prepared and run to
    /// its end by a VM of its own on this host; its rows are discarded.
    fn sql_exec_statements(&mut self, flags: i32, limit: i32, sql: &str) -> Result<()> {
        let mut rest = sql.to_owned();
        loop {
            if rest.trim().is_empty() {
                return Ok(());
            }
            let (res, tail) = {
                let ctx = &*self.ctx;
                crate::cgen::prepare_nested(
                    &crate::cgen::DbState::of_ctx(ctx),
                    ctx.functions,
                    ctx.collations,
                    &rest,
                    flags & 0x0001 != 0,
                    (flags & 0x0002 != 0).then_some(limit),
                )
            };
            let prog = match res {
                PrepareResult::Program(p) => p,
                PrepareResult::Error { code, message, .. } => return Err(SqliteError::with_extended(code, message)),
                PrepareResult::Unsupported(why) => {
                    return Err(SqliteError::new(ErrorCode::Internal, format!("OP_SqlExec: {why}")));
                }
            };
            let mut vm = Vdbe::new(Arc::new(*prog));
            vm.rewind();
            // (P1&1: "db->mTrace = 0" while the statements run)
            let stmt_sql = if tail == 0 || tail >= rest.len() { rest.clone() } else { rest[..tail].to_owned() };
            let trace = if flags & 0x0001 == 0 { Some(nested_trace_start(self.ctx, &stmt_sql)?) } else { None };
            let r = (|| -> Result<()> {
                while vm.exec(self)? {
                    if let Some(t) = &trace {
                        nested_trace_row(self.ctx, t, &stmt_sql)?;
                    }
                }
                Ok(())
            })();
            self.ctx.progress.add_ops(vm.n_vm_step);
            if let Some(t) = trace {
                nested_trace_end(self.ctx, t, &stmt_sql)?;
            }
            r?;
            if tail == 0 || tail >= rest.len() {
                return Ok(());
            }
            rest = rest[tail..].to_owned();
        }
    }

    /// alter.c `checkTypeFunc()` (3313), `sqlite_check_type(DB, TAB, COL, TYPE)`: 1 when
    /// the first row of DB.TAB holds a value of column COL whose typeof() is not TYPE, else
    /// NULL. The SELECT is prepared and stepped on the connection with the authorizer off
    /// (`db->xAuth = 0`); a prepare or finalize error is the function's error
    /// (`sqlite3_result_error(ctx, sqlite3_errmsg(db), -1); sqlite3_result_error_code(ctx, rc)`).
    fn check_type(&mut self, argv: &[sqliters_vdbe::vdbemem::Mem]) -> Result<sqliters_vdbe::vdbemem::Mem> {
        use sqliters_vdbe::attach_c::value_text;
        use sqliters_vdbe::vdbemem::Mem;
        let arg = |i: usize| argv.get(i).and_then(value_text);
        // "if( zDb==0 || zTab==0 || zCol==0 || zType==0 ) return;"
        let (Some(z_db), Some(z_tab), Some(z_col), Some(z_type)) = (arg(0), arg(1), arg(2), arg(3)) else {
            return Ok(Mem::null());
        };
        let w = |s: &str| s.replace('"', "\"\"");
        let sql = format!("SELECT typeof(\"{}\") FROM \"{}\".\"{}\" LIMIT 1", w(&z_col), w(&z_db), w(&z_tab));
        let (res, _) = {
            let ctx = &*self.ctx;
            crate::cgen::prepare_nested(
                &crate::cgen::DbState::of_ctx(ctx),
                ctx.functions,
                ctx.collations,
                &sql,
                true,
                None,
            )
        };
        let prog = match res {
            PrepareResult::Program(p) => p,
            PrepareResult::Error { code, message, .. } => return Err(SqliteError::with_extended(code, message)),
            PrepareResult::Unsupported(why) => {
                return Err(SqliteError::new(ErrorCode::Internal, format!("sqlite_check_type: {why}")));
            }
        };
        let mut vm = Vdbe::new(Arc::new(*prog));
        vm.rewind();
        let mut out = Mem::null();
        let trace = nested_trace_start(self.ctx, &sql)?;
        // "if( sqlite3_step(pStmt)==SQLITE_ROW ){ ... if( sqlite3_stricmp(zVal, zType)!=0 )
        // sqlite3_result_int(ctx, 1); }"
        let step = vm.exec(self);
        if let Ok(true) = step {
            nested_trace_row(self.ctx, &trace, &sql)?;
            let z_val = vm.result_row().first().and_then(value_text).unwrap_or_default();
            if !z_val.eq_ignore_ascii_case(&z_type) {
                out = Mem::from_value(&Value::Integer(1));
            }
        }
        // sqlite3_finalize(pStmt)
        if vm.not_halted {
            vm.halt(self);
        }
        self.ctx.progress.add_ops(vm.n_vm_step);
        nested_trace_end(self.ctx, trace, &sql)?;
        step?;
        Ok(out)
    }
}

impl VdbeHost for WriteHost<'_, '_> {
    /// `pSchema->file_format`: the schema format number of the file (offset 44), as
    /// sqlite3InitOne() read it and OP_SetCookie changed it
    fn schema_file_format(&self, i_db: usize) -> u8 {
        self.ctx
            .db_set
            .slot(DatabaseId(i_db))
            .and_then(|s| s.btree.as_ref())
            .map_or(0, |bt| bt.pager().header().schema_format as u8)
    }

    /// `OP_SqlExec`: `sqlite3_exec()` on the connection - each statement of `sql` is prepared
    /// and run to its end by a VM of its own on this host; its rows are discarded.
    fn sql_exec(&mut self, flags: i32, limit: i32, sql: &str) -> Result<()> {
        // "db->nSqlExec++; ... rc = sqlite3_exec(db, pOp->p4.z, 0, 0, &zErr); db->nSqlExec--;"
        self.ctx.stmt_tx.n_sql_exec += 1;
        let r = self.sql_exec_statements(flags, limit, sql);
        self.ctx.stmt_tx.n_sql_exec -= 1;
        r
    }

    /// `db->nVdbeRead>1`
    fn other_statement_reading(&self) -> bool {
        self.ctx.activity.other_readers > 0
    }

    /// `sqlite3VdbeOtherWriter(db, p, iRoot, iDb)`
    fn other_writer(&self, i_root: u32, i_db: usize) -> bool {
        self.ctx.stmt_tx.other_write_roots.contains(&(i_db, i_root))
    }

    /// alter.c's SQL functions on the connection's schema
    fn alter_function(&mut self, name: &str, args: &[sqliters_vdbe::vdbemem::Mem]) -> Result<sqliters_vdbe::vdbemem::Mem> {
        if name.eq_ignore_ascii_case("sqlite_check_type") {
            return self.check_type(args);
        }
        // (a virtual table the function needs that is not connected - OP_ParseSchema cleared
        // the schema - is connected as C's sqlite3VtabCallConnect() does, and the function
        // runs again)
        let mut connected: Vec<(usize, String)> = Vec::new();
        loop {
            let ctx = &*self.ctx;
            let fk = &ctx.deferred_fk_suspects;
            let pending = fk.n_deferred_cons > 0 || fk.n_deferred_imm_cons > 0;
            let misses = std::cell::RefCell::new(Vec::new());
            let (r, rowest) = crate::cgen::run_alter_function(
                &crate::cgen::DbState::of_ctx(ctx),
                ctx.functions,
                ctx.collations,
                pending,
                name,
                args,
                &misses,
            );
            let misses: Vec<(usize, String)> =
                misses.into_inner().into_iter().filter(|m| !connected.contains(m)).collect();
            if misses.is_empty() || !matches!(&r, Err(e) if e.code == ErrorCode::Internal) {
                note_rowest_tables(self.ctx.db_set, rowest);
                return r;
            }
            for (i_db, table) in misses {
                // (the generator asked for this virtual table, so an eponymous module of that
                // name is connected too, as resolving the name does in C:
                // sqlite3LocateTable() -> sqlite3VtabEponymousTableInit())
                crate::vtab::ensure_vtab_connected(self.ctx, DatabaseId(i_db), &table, true)?;
                connected.push((i_db, table));
            }
        }
    }

    fn limit_length(&self) -> i32 {
        self.ctx.runtime.effective_length_limit()
    }

    fn trace_subprogram(&mut self, text: Option<&str>) -> Result<()> {
        crate::engine::trace_subprogram(self.ctx, text)
    }

    fn text_encoding(&self) -> TextEncoding { self.encoding }
    fn btree(&mut self, i_db: usize) -> Option<&mut Btree> {
        self.ctx.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut())
    }

    fn begin_read_trans(&mut self, i_db: usize) -> Result<(u32, i32)> {
        if self.read_stmt {
            // (see MachineHost::begin_read_trans)
            let open = self
                .ctx
                .db_set
                .slot(DatabaseId(i_db))
                .and_then(|s| s.btree.as_ref())
                .is_some_and(|bt| bt.transaction_state() == TransactionState::Open);
            if open {
                return Err(SqliteError::new(ErrorCode::Schema, "database schema has changed"));
            }
            return self.meta_and_generation(i_db);
        }
        // sqlite3BtreeBeginTrans(pBt, 0, &iMeta)
        self.ctx.ensure_read_db(DatabaseId(i_db), false)?;
        self.meta_and_generation(i_db)
    }

    fn begin_write_trans(&mut self, i_db: usize, p2: i32) -> Result<(u32, i32)> {
        // sqlite3BtreeBeginTrans(pBt, p2, &iMeta); the statement transaction
        // (sqlite3BtreeBeginStmt) is opened with it when the statement has a statement
        // journal (`ExecContext::ensure_write_db`: `stmt_tx.stmt_sp_slot`, set by
        // `run_write` from `Program.uses_stmt_journal`).
        if self.control {
            // "pBt = pDb->pBt; if( pBt ){ ... }"
            let Some(bt) = self.ctx.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut()) else {
                return Ok((0, 0));
            };
            if p2 >= 2 && bt.transaction_state() != TransactionState::Write {
                // sqlite3BtreeBeginTrans(pBt, 2, ..): an EXCLUSIVE lock at once
                self.ctx.busy_policy.retry_btree(bt, |b| b.begin_exclusive())?;
            }
        }
        self.ctx.ensure_write_db(DatabaseId(i_db), false)?;
        self.meta_and_generation(i_db)
    }

    fn set_last_rowid(&mut self, rowid: i64) {
        self.ctx.runtime.last_insert_rowid = rowid;
    }

    fn set_changes(&mut self, n: i64) {
        let n = n.max(0) as u64;
        self.ctx.runtime.last_changes = n;
        self.ctx.runtime.total_changes += n;
        // (sqlite3_changes() from a function the program calls next reads db->nChange)
        self.ctx.publish();
    }

    fn last_rowid(&self) -> i64 {
        self.ctx.runtime.last_insert_rowid
    }

    fn db_changes(&self) -> i64 {
        self.ctx.runtime.last_changes as i64
    }

    fn set_db_changes(&mut self, n: i64) {
        self.ctx.runtime.last_changes = n.max(0) as u64;
        self.ctx.publish();
    }

    fn trigger_depth_limit(&self) -> usize {
        self.ctx.db_set.trigger_depth_limit()
    }

    fn defer_fks(&self) -> bool {
        self.ctx.db_set.c_defer_foreign_keys()
    }

    fn deferred_cons(&self) -> (i64, i64) {
        (self.ctx.deferred_fk_suspects.n_deferred_cons, self.ctx.deferred_fk_suspects.n_deferred_imm_cons)
    }

    fn add_deferred_cons(&mut self, imm: bool, n: i64) {
        self.ctx.deferred_fk_suspects.add_machine_count(imm, n, None, *self.ctx.schema_generation);
    }

    fn add_deferred_cons_for_table(&mut self, imm: bool, n: i64, table: Option<(i32, u32)>) {
        let origin = table.and_then(|(db, root)| {
            let db_id = DatabaseId(usize::try_from(db).ok()?);
            let slot = self.ctx.db_set.slot(db_id)?;
            (root > 1).then_some((slot.schema_instance_id, root))
        });
        self.ctx.deferred_fk_suspects.add_machine_count(imm, n, origin, *self.ctx.schema_generation);
    }

    fn randomness(&mut self) -> i64 {
        // sqlite3_randomness(sizeof(v), &v)
        sqliters_vfs::prng::random_i64()
    }

    fn writable_schema(&self) -> bool {
        *self.ctx.writable_schema
    }

    fn vtab_begin(&mut self, vt: &P4Vtab) -> Result<()> {
        let db = self.vtab_db(vt)?;
        crate::vtab::vtab_begin_if_needed(self.ctx, &db, &vt.name)
    }

    /// vdbe.c `OP_VRename` (8970): "isLegacy = (db->flags & SQLITE_LegacyAlter); db->flags |=
    /// SQLITE_LegacyAlter; rc = pVtab->pModule->xRename(pVtab, pName->z); if( isLegacy==0 )
    /// db->flags &= ~(u64)SQLITE_LegacyAlter;". The program has rewritten the catalogue by
    /// now (the nested UPDATEs of sqlite3AlterRenameTable), and the ALTER TABLE statements
    /// xRename runs read it again: the connected instance takes the new name first, so that
    /// they find the table under one name, and gets the old one back when xRename fails.
    fn vtab_rename(&mut self, vt: &P4Vtab, new_name: &str) -> Result<()> {
        let db = self.vtab_db(vt)?;
        let ctx = &mut *self.ctx;
        ctx.db_set.vtab_registry_mut().rename_connected(&db, &vt.name, new_name);
        let mut table = ctx.db_set.vtab_registry_mut().checkout_vtab_instance(&db, new_name)?;
        let was_legacy = *ctx.legacy_alter_table;
        *ctx.legacy_alter_table = true;
        let r = {
            let mut host_ctx = crate::vtab::CoreVTabHostContext::new(ctx, &db, new_name);
            crate::vtab::catch_callback_panic("virtual table rename", || {
                table.rename(&mut host_ctx, new_name)
            })
        };
        if !was_legacy {
            *ctx.legacy_alter_table = false;
        }
        ctx.db_set.vtab_registry_mut().restore_vtab(&db, new_name, table);
        if r.is_err() {
            ctx.db_set.vtab_registry_mut().rename_connected(&db, new_name, &vt.name);
        }
        r
    }

    fn vtab_update(&mut self, vt: &P4Vtab, args: &[Value], nochange: &[bool], on_conflict: u8) -> Result<i64> {
        use sqliters_types::{VTabConflictMode, VTabUpdateOperation};
        let db = self.vtab_db(vt)?;
        // xUpdate's argv: one argument = DELETE argv[0]; argv[0] NULL = INSERT; else UPDATE
        let op = if args.len() == 1 {
            VTabUpdateOperation::Delete { old_rowid: args[0].clone() }
        } else if matches!(args[0], Value::Null) {
            VTabUpdateOperation::Insert {
                new_rowid: if matches!(args[1], Value::Null) { None } else { Some(args[1].clone()) },
                values: args[2..].to_vec(),
            }
        } else {
            VTabUpdateOperation::Update {
                old_rowid: args[0].clone(),
                new_rowid: args[1].clone(),
                values: args[2..].to_vec(),
            }
        };
        let mode = match on_conflict {
            1 => VTabConflictMode::Rollback,
            3 => VTabConflictMode::Fail,
            4 => VTabConflictMode::Ignore,
            5 => VTabConflictMode::Replace,
            _ => VTabConflictMode::Abort,
        };
        let nochange_cols = if args.len() > 2 { nochange[2..].to_vec() } else { Vec::new() };
        let r = crate::vtab::vtab_perform_update_with_nochange(self.ctx, &db, &vt.name, op, mode, &nochange_cols)?;
        Ok(r.unwrap_or(0))
    }

    fn vtab_constraint_support(&self, vt: &P4Vtab) -> bool {
        self.ctx
            .db_set
            .vtab_registry()
            .get_connected_by_id(&vt.name, vt.id)
            .is_some_and(|e| e.declared.constraint_support)
    }

    fn vtab_open(&mut self, vt: &P4Vtab) -> Result<Box<dyn sqliters_types::VirtualCursor>> {
        let db = self.vtab_db(vt)?;
        let reg = self.ctx.db_set.vtab_registry_mut();
        // (the program holds the instance its `P4_VTAB` operand names)
        reg.note_stmt_ref_p4(vt.id);
        let table = reg.checkout_vtab_by_p4(&db, &vt.name, vt.id)?;
        let r = crate::vtab::catch_callback_panic("vtab xOpen", || table.open());
        self.ctx.db_set.vtab_registry_mut().restore_vtab(&db, &vt.name, table);
        let mut cur = r?;
        // (the machine asks for any column, row by row, as OP_VColumn / OP_VNext do)
        cur.set_fetch_mask(u64::MAX);
        let _ = cur.set_lazy(true);
        Ok(cur)
    }

    fn vtab_filter(
        &mut self,
        vt: &P4Vtab,
        cur: &mut dyn sqliters_types::VirtualCursor,
        idx_num: i32,
        idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        let db = self.vtab_db(vt)?;
        let mut host_ctx = crate::vtab::CoreVTabHostContext::new(self.ctx, &db, &vt.name);
        crate::vtab::catch_callback_panic("vtab xFilter", || cur.filter(&mut host_ctx, idx_num, idx_str, args))
    }

    fn vtab_filter_in(
        &mut self,
        vt: &P4Vtab,
        cur: &mut dyn sqliters_types::VirtualCursor,
        idx_num: i32,
        idx_str: Option<&str>,
        args: &[Value],
        in_lists: &[Option<Vec<Value>>],
    ) -> Result<()> {
        // OP_VFilter: "rc = pModule->xFilter(pVCur, iQuery, pOp->p4.z, nArg, apArg);" with the
        // plan of C's xBestIndex (VirtualCursor::filter_c)
        let db = self.vtab_db(vt)?;
        let mut host_ctx = crate::vtab::CoreVTabHostContext::new(self.ctx, &db, &vt.name);
        crate::vtab::catch_callback_panic("vtab xFilter", || cur.filter_c(&mut host_ctx, idx_num, idx_str, args, in_lists))
    }

    fn vtab_rowid(&mut self, vt: &P4Vtab, cur: &mut dyn sqliters_types::VirtualCursor) -> Result<i64> {
        let db = self.vtab_db(vt)?;
        let mut host_ctx = crate::vtab::CoreVTabHostContext::new(self.ctx, &db, &vt.name);
        crate::vtab::catch_callback_panic("vtab xRowid", || cur.rowid_ctx(&mut host_ctx))
    }

    fn vtab_integrity(&mut self, vt: &P4Vtab, schema: &str, is_quick: bool) -> Result<Option<String>> {
        // xIntegrity(pVtab, db->aDb[pOp->p1].zDbSName, pTab->zName, isQuick, &zErr)
        let db = match schema.parse::<usize>().ok().and_then(|i| self.ctx.db_set.slot(DatabaseId(i))) {
            Some(slot) => slot.name.clone(),
            None => return Ok(None),
        };
        if self.ctx.db_set.vtab_registry().get_connected(&db, &vt.name).is_none() {
            // "if( pTab->u.vtab.p==0 ) break;"
            return Ok(None);
        }
        let mut table = self.ctx.db_set.vtab_registry_mut().checkout_vtab_by_p4(&db, &vt.name, vt.id)?;
        let r = {
            let mut host_ctx = crate::vtab::CoreVTabHostContext::new(self.ctx, &db, &vt.name);
            crate::vtab::catch_callback_panic("vtab xIntegrity", || table.integrity(&mut host_ctx, &db, &vt.name, is_quick))
        };
        self.ctx.db_set.vtab_registry_mut().restore_vtab(&db, &vt.name, table);
        r
    }

    fn vtab_column(&mut self, vt: &P4Vtab, cur: &mut dyn sqliters_types::VirtualCursor, i_col: usize) -> Result<Value> {
        let db = self.vtab_db(vt)?;
        let mut host_ctx = crate::vtab::CoreVTabHostContext::new(self.ctx, &db, &vt.name);
        crate::vtab::catch_callback_panic("vtab xColumn", || cur.column_ctx(&mut host_ctx, i_col))
    }

    fn vtab_next(&mut self, vt: &P4Vtab, cur: &mut dyn sqliters_types::VirtualCursor) -> Result<()> {
        let db = self.vtab_db(vt)?;
        let mut host_ctx = crate::vtab::CoreVTabHostContext::new(self.ctx, &db, &vt.name);
        crate::vtab::catch_callback_panic("vtab xNext", || cur.next_ctx(&mut host_ctx))
    }

    fn vtab_column_skips_nochange(&self, vt: &P4Vtab, i_col: usize) -> bool {
        // fts5ColumnMethod: "if( !sqlite3_vtab_nochange(pCtx) && pConfig->eContent!=
        // FTS5_CONTENT_NONE )" for a column below nCol (the hidden table and rank columns are
        // always read); geopolyColumn: "if( i==0 && sqlite3_vtab_nochange(ctx) ) return".
        let Some(e) = self.ctx.db_set.vtab_registry().get_connected_by_id(&vt.name, vt.id) else {
            return false;
        };
        match e.module_name.to_ascii_lowercase().as_str() {
            "fts5" => !e.declared.hidden_cols.get(i_col).copied().unwrap_or(true),
            "geopoly" => i_col == 0,
            _ => false,
        }
    }

    fn has_update_hook(&self) -> bool {
        self.ctx.mutation_pipeline.has_update_hook()
    }

    fn max_page_count(&self, i_db: usize) -> Option<u32> {
        self.ctx.db_set.slot(DatabaseId(i_db)).map(|s| s.max_page_count)
    }

    fn update_hook(&mut self, op: i32, i_db: usize, table: &str, rowid: i64) -> Result<()> {
        let Some(slot) = self.ctx.db_set.slot(DatabaseId(i_db)) else {
            return Ok(());
        };
        if op == 9
            && slot.schema.tables.iter().any(|t| t.name.eq_ignore_ascii_case(table) && t.without_rowid)
        {
            // (HasRowid(pTab) is false)
            return Ok(());
        }
        let db_name = slot.name.clone();
        let op = match op {
            18 => sqliters_types::RowMutationOp::Insert,
            23 => sqliters_types::RowMutationOp::Update,
            _ => sqliters_types::RowMutationOp::Delete,
        };
        self.ctx.mutation_pipeline.invoke_update_hook(op, &db_name, table, rowid)
    }

    fn query_only(&self) -> bool {
        self.ctx.db_set.c_query_only()
    }
    fn corrupt_rdonly(&self) -> bool {
        self.ctx.db_set.corrupt_rdonly()
    }

    fn auto_commit(&self) -> bool {
        !*self.ctx.explicit_tx && !*self.ctx.implicit_savepoint_tx
    }

    fn set_auto_commit(&mut self, v: bool) {
        // db->autoCommit: the engine keeps it as two flags, `explicit_tx` (BEGIN) and
        // `implicit_savepoint_tx` (the transaction a SAVEPOINT opened in autocommit mode).
        if v {
            *self.ctx.explicit_tx = false;
            *self.ctx.implicit_savepoint_tx = false;
        } else {
            if self.ctx.savepoints.first().is_some_and(|sp| sp.is_transaction_savepoint) {
                *self.ctx.implicit_savepoint_tx = true;
            } else {
                *self.ctx.explicit_tx = true;
            }
            if self.ctx.db_set.slots().iter().any(|s| s.btree.as_ref().is_some_and(|bt| bt.transaction_state() != TransactionState::Open)) {
                *self.ctx.in_user_btree_tx = true;
            }
        }
        self.ctx.publish();
    }

    fn n_vdbe_write(&self) -> i32 {
        self.ctx.activity.other_writers as i32
    }

    fn fk_deferred_pending(&mut self) -> Result<bool> {
        // sqlite3VdbeCheckFkDeferred: "if( (db->nDeferredCons+db->nDeferredImmCons)==0 ) return
        // SQLITE_OK;" — and the rows a statement of the engine's own executor left suspect
        match crate::engine::check_deferred_fks(self.ctx) {
            Ok(()) => Ok(false),
            Err(e) if e.code == ErrorCode::Constraint => Ok(true),
            Err(e) => Err(e),
        }
    }

    fn rollback_all(&mut self) -> Result<()> {
        crate::engine::rollback_before_autocommit(self.ctx)
    }

    fn halt_transaction(&mut self, read_only: bool) -> Result<Option<SqliteError>> {
        halt_transaction(self.ctx, read_only)
    }

    fn close_savepoints(&mut self) {
        // sqlite3CloseSavepoints: "db->nSavepoint = 0; db->nStatement = 0;
        // db->isTransactionSavepoint = 0;" (db->autoCommit is left as it is)
        self.ctx.savepoints.clear();
        if *self.ctx.implicit_savepoint_tx {
            *self.ctx.implicit_savepoint_tx = false;
            *self.ctx.explicit_tx = true;
        }
        self.ctx.publish();
    }

    fn savepoint_find(&self, name: &str) -> Option<usize> {
        let n = self.ctx.savepoints.len();
        self.ctx.savepoints.iter().rposition(|sp| sp.name.eq_ignore_ascii_case(name)).map(|pos| n - 1 - pos)
    }

    fn savepoint_is_transaction(&self, k: usize) -> bool {
        // "pSavepoint->pNext==0 && db->isTransactionSavepoint"
        k + 1 == self.ctx.savepoints.len() && self.ctx.savepoints[0].is_transaction_savepoint && *self.ctx.implicit_savepoint_tx
    }

    fn set_transaction_savepoint(&mut self, v: bool) {
        if let Some(sp) = self.ctx.savepoints.first_mut() {
            sp.is_transaction_savepoint = v;
        }
    }

    fn vtab_savepoint(&mut self, op: i32, _k: usize) -> Result<()> {
        // sqlite3VtabSavepoint(db, op, iSavepoint): the engine's virtual-table layer numbers the
        // levels by `ExecContext::savepoints` (it subtracts the transaction savepoint itself).
        match op {
            sqliters_vdbe::vdbe::SAVEPOINT_BEGIN => {
                let idx = self.ctx.savepoints.len();
                crate::vtab::vtab_savepoint_all(self.ctx, idx)
            }
            sqliters_vdbe::vdbe::SAVEPOINT_RELEASE => {
                let idx = self.sp_pos;
                crate::vtab::vtab_release_all(self.ctx, idx)
            }
            _ => {
                let idx = self.sp_pos;
                crate::vtab::vtab_rollback_to_all(self.ctx, idx)
            }
        }
    }

    fn savepoint_open(&mut self, name: &str, transaction: bool) -> Result<()> {
        let slot_idx = self.ctx.savepoints.len();
        for db_slot in self.ctx.db_set.slots_mut() {
            if let Some(ref mut bt) = db_slot.btree {
                if slot_idx == 0 {
                    bt.pager_mut().set_transaction_savepoint(transaction);
                }
                if bt.transaction_state() == TransactionState::Write {
                    bt.pager_mut().ensure_subsavepoints(slot_idx + 1)?;
                }
            }
        }
        let schemas_at_open =
            self.ctx.db_set.slots().iter().filter(|s| s.btree.is_some()).map(|s| (s.schema_instance_id, s.schema.clone())).collect();
        self.ctx.savepoints.push(crate::engine::SqlSavepoint {
            name: name.to_owned(),
            subsavepoint_depth: slot_idx,
            is_transaction_savepoint: transaction,
            schemas_at_open,
            schema_gen_at_open: *self.ctx.schema_generation,
            v1_expire_gen_at_open: *self.ctx.v1_expire_generation,
            // pNew->nDeferredCons = db->nDeferredCons; pNew->nDeferredImmCons = db->nDeferredImmCons;
            deferred_fk_suspects: self.ctx.deferred_fk_suspects.clone(),
            mutation_len_at_open: self.ctx.mutation_pipeline.len(),
        });
        if transaction {
            // db->autoCommit = 0; db->isTransactionSavepoint = 1;
            *self.ctx.implicit_savepoint_tx = true;
            self.ctx.publish();
        }
        Ok(())
    }

    fn savepoint_schema_change(&self, _k: usize) -> bool {
        // "isSchemaChange = (db->mDbFlags & DBFLAG_SchemaChange)!=0" (set by DDL of the
        // transaction; the engine's schema generation also moves for other reasons)
        *self.ctx.schema_changed_in_tx
    }

    fn n_db(&self) -> usize {
        self.ctx.db_set.slot_count()
    }

    fn trip_all_cursors(&mut self, i_db: usize, write_only: bool) -> Result<()> {
        match self.ctx.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut()) {
            Some(bt) => bt.trip_cursors(sqliters_types::extended::SQLITE_ABORT_ROLLBACK, write_only),
            None => Ok(()),
        }
    }

    fn btree_savepoint(&mut self, i_db: usize, op: i32, k: usize) -> Result<()> {
        // sqlite3BtreeSavepoint: "if( p && p->inTrans==TRANS_WRITE ){ ... }"
        let depth = self.ctx.savepoints[self.ctx.savepoints.len() - 1 - k].subsavepoint_depth;
        let Some(bt) = self.ctx.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut()) else {
            return Ok(());
        };
        if bt.transaction_state() != TransactionState::Write {
            return Ok(());
        }
        if op == sqliters_vdbe::vdbe::SAVEPOINT_ROLLBACK {
            bt.rollback_to_subsavepoint(depth)
        } else {
            bt.pager_mut().release_subsavepoint(depth)
        }
    }

    fn savepoint_schema_reset(&mut self, k: usize) -> Result<()> {
        // sqlite3ExpirePreparedStatements(db, 0); sqlite3ResetAllSchemasOfConnection(db);
        // db->mDbFlags |= DBFLAG_SchemaChange; (the engine gives every database the schema it
        // had when the savepoint was opened)
        let pos = self.ctx.savepoints.len() - 1 - k;
        let schema_changed_since_sp = *self.ctx.schema_generation != self.ctx.savepoints[pos].schema_gen_at_open;
        if *self.ctx.schema_changed_in_tx {
            self.ctx.db_set.c_reset_all_schemas();
        }
        self.ctx.db_set.invalidate_all_blobs();
        if schema_changed_since_sp {
            let saved = self.ctx.savepoints[pos].schemas_at_open.clone();
            for db_slot in self.ctx.db_set.slots_mut() {
                if let Some((_, saved_schema)) = saved.iter().find(|(inst, _)| *inst == db_slot.schema_instance_id) {
                    db_slot.schema = saved_schema.clone();
                    db_slot.schema.rebind_collations(self.ctx.collations);
                } else if let Some(ref mut bt) = db_slot.btree {
                    db_slot.schema = crate::schema::Schema::load_for_schema(bt, Some(&db_slot.name))?;
                    db_slot.schema.rebind_collations(self.ctx.collations);
                }
            }
            self.ctx.db_set.sync_temp_trigger_bindings_from_schema();
        }
        *self.ctx.schema_generation += 1;
        *self.ctx.v1_expire_generation += 1;
        *self.ctx.schema_changed_in_tx = true;
        Ok(())
    }

    fn savepoint_close(&mut self, k: usize, release: bool) {
        let pos = self.ctx.savepoints.len() - 1 - k;
        self.sp_pos = pos;
        if release {
            self.ctx.savepoints.truncate(pos);
        } else {
            // db->nDeferredCons = pSavepoint->nDeferredCons; (and the engine's suspects, its
            // row-mutation log, the incremental blob handles that write)
            let sp = &self.ctx.savepoints[pos];
            *self.ctx.deferred_fk_suspects = sp.deferred_fk_suspects.clone();
            if *self.ctx.schema_changed_in_tx {
                self.ctx.deferred_fk_suspects.restore_machine_schema_generation(
                    sp.schema_gen_at_open, *self.ctx.schema_generation,
                );
            }
            let mlen = sp.mutation_len_at_open;
            self.ctx.mutation_pipeline.truncate(mlen);
            self.ctx.savepoints.truncate(pos + 1);
            self.ctx.db_set.expire_writable_blobs();
            *self.ctx.rollback_count += 1;
        }
        self.ctx.publish();
    }

    fn create_btree(&mut self, i_db: usize, flags: i32) -> Result<sqliters_types::Pgno> {
        let bt = self.btree(i_db).ok_or_else(|| SqliteError::misuse("database has no b-tree"))?;
        if flags == 1 {
            bt.create_table()
        } else {
            bt.create_index()
        }
    }

    fn set_cookie(&mut self, i_db: usize, i_cookie: i32, val: i32, p5: u16) -> Result<()> {
        let slot = self
            .ctx
            .db_set
            .slot_mut(DatabaseId(i_db))
            .ok_or_else(|| SqliteError::new(ErrorCode::Error, format!("unknown database index {i_db}")))?;
        let bt = slot.btree.as_mut().ok_or_else(|| SqliteError::misuse("database has no b-tree"))?;
        {
            let hdr = bt.pager_mut().header_mut()?;
            match i_cookie {
                1 => hdr.schema_cookie = val as u32,
                2 => hdr.schema_format = val as u32,
                3 => hdr.default_cache_size = val,
                4 => hdr.largest_root_btree_page = val as u32,
                // BTREE_TEXT_ENCODING: sqlite3BtreeUpdateMeta() stores the value as given
                // (sqlite3StartTable() stamps ENC(db) with the first table)
                5 => {
                    hdr.text_encoding_unset = false;
                    hdr.text_encoding_stored = if val as u32 == hdr.text_encoding { 0 } else { val as u32 };
                }
                6 => hdr.user_version = val,
                7 => hdr.incremental_vacuum_mode = val as u32,
                8 => hdr.application_id = val,
                _ => {
                    return Err(SqliteError::new(
                        ErrorCode::Internal,
                        "vdbe: OP_SetCookie of this cookie is not ported",
                    ));
                }
            }
        }
        if i_cookie == 7 && bt.auto_vacuum_mode() != sqliters_pager::AutoVacuumMode::None {
            // sqlite3BtreeUpdateMeta(): "if( idx==BTREE_INCR_VACUUM ){ pBt->incrVacuum =
            // (u8)iMeta; }"
            let _ = bt.set_configured_auto_vacuum(if val != 0 {
                sqliters_pager::AutoVacuumMode::Incremental
            } else {
                sqliters_pager::AutoVacuumMode::Full
            });
        }
        if i_cookie == 1 {
            slot.schema.schema_cookie = (val as u32).wrapping_sub(u32::from(p5));
            *self.ctx.schema_changed_in_tx = true;
        }
        if i_db == 1 {
            self.ctx.db_set.c_expire_all();
            self.ctx.stmt_tx.temp_ddl_expired = self.ctx.stmt_tx.exec_depth <= 1;
        }
        Ok(())
    }

    fn has_incrblob(&self) -> bool {
        !self.ctx.db_set.open_blobs().is_empty()
    }

    fn invalidate_incrblob(&mut self, i_db: usize, root: u32, row: i64, clear: bool) {
        let Some(slot) = self.ctx.db_set.slot(DatabaseId(i_db)) else { return };
        let instance = slot.schema_instance_id;
        let Some(table) = slot.schema.tables.iter().find(|t| t.root_pgno == root).map(|t| t.name.clone()) else {
            return;
        };
        if clear {
            self.ctx.db_set.expire_blobs_for_table_clear(instance, &table);
        } else {
            self.ctx.db_set.expire_blobs_for_row(instance, &table, row);
        }
    }

    fn attach(&mut self, z_file: &str, z_name: &str) -> Result<()> {
        crate::engine::attach_func(self.ctx, z_file, z_name)
    }

    fn detach(&mut self, z_name: &str) -> Result<()> {
        crate::engine::detach_func(self.ctx, z_name)
    }

    fn set_journal_mode(&mut self, i_db: usize, e_new: i32) -> Result<&'static str> {
        use sqliters_pager::JournalMode;
        // PAGER_JOURNALMODE_DELETE 0, PERSIST 1, OFF 2, TRUNCATE 3, MEMORY 4, WAL 5
        let target = match e_new {
            0 => JournalMode::Delete,
            1 => JournalMode::Persist,
            2 => JournalMode::Off,
            3 => JournalMode::Truncate,
            4 => JournalMode::Memory,
            _ => JournalMode::Wal,
        };
        let single_target = self.ctx.stmt_tx.journal_mode_single_target;
        crate::engine::apply_journal_mode_on_slot(self.ctx, DatabaseId(i_db), Some(target), single_target)
            .map(|mode| mode.as_str())
    }

    fn vacuum(&mut self, i_db: usize, into: Option<Value>) -> Result<()> {
        use crate::engine::{run_vacuum, VacuumFail, VacuumInto, VacuumTarget};
        match run_vacuum(self.ctx, VacuumTarget::Index(i_db), into.map(VacuumInto::Value)) {
            Ok(_) => Ok(()),
            Err(VacuumFail::Clean(e)) => Err(e),
            Err(VacuumFail::LockRecoveryPending(e)) => {
                self.ctx.stmt_tx.vacuum_fail = Some(1);
                Err(e)
            }
            Err(VacuumFail::Poison(e)) => {
                self.ctx.stmt_tx.vacuum_fail = Some(2);
                Err(e)
            }
        }
    }

    fn incr_vacuum(&mut self, i_db: usize) -> Result<bool> {
        let bt = self
            .btree(i_db)
            .ok_or_else(|| SqliteError::new(ErrorCode::Internal, "vdbe: OP_IncrVacuum without its btree"))?;
        bt.incremental_vacuum_step()
    }

    fn checkpoint(&mut self, i_db: usize, mode: i32) -> Result<(i64, i64, i64)> {
        use sqliters_pager::WalCheckpointMode;
        let mode = match mode {
            -1 => WalCheckpointMode::Noop,
            1 => WalCheckpointMode::Full,
            2 => WalCheckpointMode::Restart,
            3 => WalCheckpointMode::Truncate,
            _ => WalCheckpointMode::Passive,
        };
        // (iDb SQLITE_MAX_DB: every database)
        let i_db = (i_db < 12).then_some(DatabaseId(i_db));
        let res = crate::engine::sqlite3_checkpoint(self.ctx, i_db, mode)?;
        Ok((i64::from(res.busy), i64::from(res.n_log), i64::from(res.n_ckpt)))
    }

    fn destroy_btree(&mut self, i_db: usize, i_table: u32) -> Result<u32> {
        // "if( db->nVdbeRead > db->nVDestroy+1 ){ rc = SQLITE_LOCKED; p->errorAction = OE_Abort;"
        if self.ctx.activity.other_readers > 0 {
            let mut e = SqliteError::new(ErrorCode::Locked, "database table is locked");
            e.conflict_effect = sqliters_types::ConflictResolutionEffect::Abort;
            return Err(e);
        }
        let slot = self
            .ctx
            .db_set
            .slot_mut(DatabaseId(i_db))
            .ok_or_else(|| SqliteError::new(ErrorCode::Error, format!("unknown database index {i_db}")))?;
        let bt = slot.btree.as_mut().ok_or_else(|| SqliteError::misuse("database has no b-tree"))?;
        // sqlite3BtreeDropTable(db->aDb[iDb].pBt, pOp->p1, &iMoved)
        let Some(mv) = bt.drop_tree_relocating(i_table)? else {
            return Ok(0);
        };
        // sqlite3RootPageMoved(db, iDb, iMoved, pOp->p1): the tables and indexes of the
        // in-memory schema rooted at the moved page now root at the freed one (the codegen
        // updates the sqlite_schema rows itself, destroyRootPage()).
        for t in slot.schema.tables.iter_mut().filter(|t| t.root_pgno == mv.from) {
            t.root_pgno = mv.to;
        }
        for idx in slot.schema.indexes.iter_mut().filter(|i| i.root_pgno == mv.from) {
            idx.root_pgno = mv.to;
        }
        slot.note_c_schema_event(sqliters_codegen::sqliteint::SchemaEvent::RootMoved { from: mv.from, to: mv.to });
        let inst = slot.schema_instance_id;
        self.ctx.db_set.update_blob_root_page(inst, mv.from, mv.to);
        Ok(mv.from)
    }

    fn unlink_schema_object(&mut self, opcode: u8, i_db: usize, name: &str) -> Result<()> {
        // sqlite3UnlinkAndDeleteTable / Index / Trigger: the object leaves the in-memory schema
        // and DBFLAG_SchemaChange is set; the rest of the schema stays as it is.
        if opcode == sqliters_vdbe::opcodes::OP_DropTable
            && let Some(inst) = self.ctx.db_set.slot(DatabaseId(i_db)).map(|s| s.schema_instance_id)
        {
            self.ctx.db_set.invalidate_blobs_for_table(inst, name);
        }
        let tbl_before = self.ctx.db_set.c_tbl_names();
        let reload_res = if i_db == 1 {
            // (the TEMP schema keeps the bindings of its triggers to other databases)
            self.ctx.db_set.reload_temp_schema_preserving_bindings()
        } else if let Some(slot) = self.ctx.db_set.slot_mut(DatabaseId(i_db)) {
            let sc = &mut slot.schema;
            let is = |n: &str| n.eq_ignore_ascii_case(name);
            if opcode == sqliters_vdbe::opcodes::OP_DropTable {
                // sqlite3UnlinkAndDeleteTable(): the table leaves tblHash; deleteTable() frees
                // its indexes (idxHash) and with them their statistics.
                sc.tables.retain(|t| !is(&t.name));
                sc.views.retain(|v| !is(&v.name));
                sc.virtual_tables.retain(|v| !is(&v.name));
                sc.indexes.retain(|i| !is(&i.table_name));
                sc.stat1_rows.retain(|r| !is(&r.0));
            } else if opcode == sqliters_vdbe::opcodes::OP_DropIndex {
                // sqlite3UnlinkAndDeleteIndex()
                sc.indexes.retain(|i| !is(&i.name));
                sc.stat1_rows.retain(|r| r.1.as_deref().is_none_or(|i| !is(i)));
            } else {
                // sqlite3UnlinkAndDeleteTrigger()
                sc.triggers.retain(|t| !is(&t.name));
            }
            Ok(())
        } else {
            Ok(())
        };
        if let Err(e) = reload_res {
            self.ctx.db_set.c_reset_all_schemas();
            return Err(e);
        }
        self.note_c_schema_change(i_db, &tbl_before, false);
        if let Some(slot) = self.ctx.db_set.slot_mut(DatabaseId(i_db)) {
            slot.note_c_schema_event(sqliters_codegen::sqliteint::SchemaEvent::Unlink { opcode, name: name.to_owned() });
        }
        self.ctx.db_set.rebind_all_collations(self.ctx.collations);
        *self.ctx.schema_generation += 1;
        *self.ctx.v1_expire_generation += 1;
        *self.ctx.schema_changed_in_tx = true;
        Ok(())
    }

    fn vtab_create(&mut self, i_db: usize, name: &str) -> Result<()> {
        let tbl_before = self.ctx.db_set.c_tbl_names();
        crate::engine::vtab_call_create(self.ctx, DatabaseId(i_db), name)?;
        self.note_c_schema_change(i_db, &tbl_before, false);
        Ok(())
    }

    fn vtab_destroy(&mut self, i_db: usize, name: &str) -> Result<()> {
        let tbl_before = self.ctx.db_set.c_tbl_names();
        crate::engine::vtab_call_destroy(self.ctx, DatabaseId(i_db), name)?;
        self.note_c_schema_change(i_db, &tbl_before, false);
        Ok(())
    }

    fn load_analysis(&mut self, i_db: usize) -> Result<()> {
        // sqlite3AnalysisLoad(): the statistics of sqlite_stat1 replace those of the schema
        // objects, and the record of C's statistics state follows (c_note_stats)
        self.ctx.db_set.c_note_analyzed(i_db);
        // "Clear any prior statistics", then "if( (pStat1 = sqlite3FindTable(db,
        // "sqlite_stat1", sInfo.zDatabase)) && IsOrdinaryTable(pStat1) ){ zSql =
        // sqlite3MPrintf(db, "SELECT tbl,idx,stat FROM %Q.sqlite_stat1", sInfo.zDatabase); rc =
        // sqlite3_exec(db, zSql, analysisLoader, &sInfo, 0); }"
        let read = match self.ctx.db_set.slot_mut(DatabaseId(i_db)) {
            Some(slot) if slot.btree.is_some() => {
                slot.schema.clear_stat1_for_load().then(|| slot.name.replace('\'', "''"))
            }
            _ => None,
        };
        if let Some(z_db) = read {
            let sql = format!("SELECT tbl,idx,stat FROM '{z_db}'.sqlite_stat1");
            match self.nested_select(&sql)? {
                Some(mut rows) => {
                    // (under PRAGMA reverse_unordered_selects the scan returned the rows last
                    // first; the schema keeps them in table order and gives them to the
                    // generator reversed, DbSlot::c_stat_reverse)
                    if self.ctx.db_set.c_flags_toggled() & 0x1000 != 0 {
                        rows.reverse();
                    }
                    let rows: Vec<[Value; 3]> = rows
                        .into_iter()
                        .map(|r| {
                            let mut it = r.into_iter();
                            [it.next().unwrap_or(Value::Null), it.next().unwrap_or(Value::Null), it.next().unwrap_or(Value::Null)]
                        })
                        .collect();
                    if let Some(slot) = self.ctx.db_set.slot_mut(DatabaseId(i_db)) {
                        slot.schema.apply_stat1_rows(rows);
                    }
                }
                // (a statement the machine cannot run yet: the schema reads the table)
                None => {
                    if let Some(slot) = self.ctx.db_set.slot_mut(DatabaseId(i_db))
                        && let Some(ref mut bt) = slot.btree
                    {
                        slot.schema.reload_stat1(bt)?;
                    }
                }
            }
        }
        self.ctx.db_set.c_note_stats(true);
        // (the rows sqlite3AnalysisLoad() read, in the order it read them)
        if let Some(slot) = self.ctx.db_set.slot_mut(DatabaseId(i_db)) {
            let mut rows = slot.c_stat_rows.clone().unwrap_or_else(|| slot.schema.stat1_rows.clone());
            if slot.c_stat_reverse {
                rows.reverse();
            }
            slot.note_c_schema_event(sqliters_codegen::sqliteint::SchemaEvent::LoadAnalysis(rows));
        }
        *self.ctx.schema_generation = self.ctx.schema_generation.wrapping_add(1);
        *self.ctx.v1_expire_generation = self.ctx.v1_expire_generation.wrapping_add(1);
        Ok(())
    }

    fn reset_one_schema(&mut self, i_db: usize) {
        // sqlite3ResetOneSchema(): the schema of iDb and of TEMP is cleared
        for i in [i_db, 1] {
            if let Some(slot) = self.ctx.db_set.slot_mut(DatabaseId(i)) {
                slot.c_clear_schema();
            }
        }
    }

    fn expire_prepared_statements(&mut self, advisory: bool) {
        if advisory {
            self.ctx.stmt_tx.advisory_expired_all = true;
        } else {
            self.ctx.db_set.c_expire_all();
        }
    }

    fn parse_schema(&mut self, i_db: usize, z_where: Option<&str>, p5: u16) -> Result<()> {
        if !self.ctx.stmt_tx.c_parsed_schema_dbs.contains(&i_db) {
            self.ctx.stmt_tx.c_parsed_schema_dbs.push(i_db);
        }
        let Some(where_sql) = z_where else {
            return self.parse_schema_reload(i_db, p5);
        };
        if p5 != 0 {
            return Err(SqliteError::new(
                ErrorCode::Internal,
                "vdbe: OP_ParseSchema with P4 and p5!=0",
            ));
        }
        let (db_name, mx_page) = {
            let slot = self
                .ctx
                .db_set
                .slot(DatabaseId(i_db))
                .ok_or_else(|| SqliteError::new(ErrorCode::Error, format!("unknown database index {i_db}")))?;
            let mx = slot.btree.as_ref().map_or(0, |bt| bt.pager().page_count());
            (slot.name.clone(), mx)
        };
        let escaped = db_name.replace('"', "\"\"");
        let z_sql = format!("SELECT*FROM\"{escaped}\".sqlite_master WHERE {where_sql} ORDER BY rowid");
        let no_host = sqliters_codegen::NoHost;
        let mut db = sqliters_codegen::Db::new(&no_host);
        db.enc = match self.encoding {
            TextEncoding::Utf8 => 1,
            TextEncoding::Utf16Le => 2,
            TextEncoding::Utf16Be => 3,
        };
        db.flags ^= self.ctx.db_set.c_flags_toggled();
        db.a_db = crate::cgen::database_infos(self.ctx.db_set);
        let prog = match sqliters_codegen::prepare_parse_schema_select(db, &z_sql) {
            PrepareResult::Program(p) => p,
            PrepareResult::Error { code, message, .. } => {
                self.ctx.db_set.c_reset_all_schemas();
                return Err(SqliteError::with_extended(code, message));
            }
            PrepareResult::Unsupported(why) => {
                self.ctx.db_set.c_reset_all_schemas();
                return Err(SqliteError::new(ErrorCode::Internal, format!("OP_ParseSchema: {why}")));
            }
        };
        let mut inner_vm = Vdbe::new(Arc::new(*prog));
        inner_vm.rewind();
        let mut n_init_row = 0usize;
        // (the rows sqlite3InitCallback() parses into C's loaded schema)
        let mut init_rows: Vec<sqliters_codegen::build_tab::SchemaRow> = Vec::new();
        let step_res = (|| -> Result<()> {
            while inner_vm.exec(self)? {
                n_init_row += 1;
                let row = inner_vm.result_row();
                let text = |k: usize| row.get(k).and_then(sqliters_vdbe::attach_c::value_text);
                init_rows.push(sqliters_codegen::build_tab::SchemaRow {
                    ty: text(0).unwrap_or_default(),
                    name: text(1).unwrap_or_default(),
                    tbl_name: text(2).unwrap_or_default(),
                    rootpage: row.get(3).map_or(0, |m| m.int_value() as u32),
                    sql: text(4),
                });
                let root = row.get(3).map(Mem::int_value).unwrap_or(0);
                // sqlite3InitCallback(): "if( sqlite3GetUInt32(argv[3], &db->init.newTnum)==0
                // || (db->init.newTnum>pData->mxPage && pData->mxPage>0) )" - a view or a
                // trigger has rootpage 0
                if (root < 0 || root > i64::from(u32::MAX) || (mx_page > 0 && root as u32 > mx_page))
                    && crate::schema::extra_schema_checks()
                {
                    return Err(SqliteError::corrupt(
                        "malformed database schema (?) - invalid rootpage",
                    ));
                }
            }
            if n_init_row == 0 {
                return Err(SqliteError::corrupt("database disk image is malformed"));
            }
            Ok(())
        })();
        self.ctx.progress.add_ops(inner_vm.n_vm_step);
        if let Err(e) = step_res {
            self.ctx.db_set.c_reset_all_schemas();
            return Err(e);
        }
        let tbl_before = self.ctx.db_set.c_tbl_names();
        // sqlite3InitCallback() runs for the rows the WHERE clause selects only. The rows of a
        // CREATE TABLE ("tbl_name='%q' AND type!='trigger'", sqlite3EndTable()) are read into
        // the catalog incrementally; other rows make the whole schema be read again.
        let created_table = where_sql
            .strip_prefix("tbl_name='")
            .and_then(|rest| rest.strip_suffix("' AND type!='trigger'"))
            .filter(|q| !q.replace("''", "").contains('\''))
            .map(|q| q.replace("''", "'"));
        let reload_res = if i_db == 1 {
            self.ctx.db_set.reload_temp_schema_preserving_bindings()
        } else if let Some(slot) = self.ctx.db_set.slot_mut(DatabaseId(i_db)) {
            let incremental = match (&created_table, slot.btree.as_mut()) {
                (Some(tbl), Some(bt)) => slot.schema.parse_created_table(bt, tbl),
                _ => Ok(false),
            };
            match incremental {
                Ok(true) => Ok(()),
                Ok(false) => slot.reload_schema(),
                Err(e) => Err(e),
            }
        } else {
            Ok(())
        };
        if let Err(e) = reload_res {
            self.ctx.db_set.c_reset_all_schemas();
            return Err(e);
        }
        // sqlite3InitCallback(): "if( pX->tblHash.count + pX->idxHash.count +
        // pX->trigHash.count > db->aLimit[SQLITE_LIMIT_SCHEMA] )" stops the schema query with
        // "too many schema objects"; OP_ParseSchema then resets every schema
        let limit = self.ctx.db_set.c_limits[13];
        if let Some(e) = self
            .ctx
            .db_set
            .slot(DatabaseId(i_db))
            .and_then(|slot| crate::schema::c_schema_limit_error(slot.schema.c_object_count(), limit))
        {
            self.ctx.db_set.c_schema_load_failed = true;
            self.ctx.db_set.c_clear_all_schemas();
            return Err(e);
        }
        self.note_c_schema_change(i_db, &tbl_before, true);
        if let Some(slot) = self.ctx.db_set.slot_mut(DatabaseId(i_db)) {
            slot.note_c_schema_event(sqliters_codegen::sqliteint::SchemaEvent::Parse(init_rows));
        }
        self.ctx.db_set.rebind_all_collations(self.ctx.collations);
        *self.ctx.schema_generation += 1;
        *self.ctx.v1_expire_generation += 1;
        *self.ctx.schema_changed_in_tx = true;
        Ok(())
    }

    host_common!();
}

/// The part of `sqlite3VdbeHalt(p)` that ends the transaction, for a statement that ran
/// without error and changes no row itself (`OP_AutoCommit`, `OP_Savepoint` RELEASE of the
/// transaction savepoint). See [`VdbeHost::halt_transaction`].
pub(crate) fn halt_transaction(ctx: &mut ExecContext<'_>, read_only: bool) -> Result<Option<SqliteError>> {
    use crate::engine::CommitFailureDisposition;
    let auto_commit = !*ctx.explicit_tx && !*ctx.implicit_savepoint_tx;
    // "if( !sqlite3VtabInSync(db) && db->autoCommit && db->nVdbeWrite==(p->readOnly==0) )"
    // (this statement is the writer when it is not read-only; no statement of the connection
    // runs inside xSync when a transaction statement runs)
    let n_vdbe_write = ctx.activity.other_writers as i32 + i32::from(!read_only);
    if !(auto_commit && n_vdbe_write == i32::from(!read_only)) {
        // eStatementOp = SAVEPOINT_RELEASE: the statement has no statement transaction
        return Ok(None);
    }
    // "if( p->rc==SQLITE_OK || (p->errorAction==OE_Fail && !isSpecialError) )"
    let rc: Result<()> = match crate::engine::check_deferred_fks(ctx) {
        // ("if( NEVER(p->readOnly) ) return SQLITE_ERROR": OP_AutoCommit / OP_Savepoint checked)
        Err(e) if e.code == ErrorCode::Constraint => Err(sqliters_vdbe::vdbe::fk_error()),
        Err(e) => Err(e),
        Ok(()) if ctx.db_set.corrupt_rdonly() => {
            // "rc = SQLITE_CORRUPT; db->flags &= ~SQLITE_CorruptRdOnly;"
            ctx.db_set.set_corrupt_rdonly(false);
            Err(SqliteError::new(ErrorCode::Corrupt, "database disk image is malformed"))
        }
        Ok(()) => {
            // rc = vdbeCommit(db, p)
            let saved = ctx.savepoints.clone();
            match crate::engine::commit_all_databases(ctx) {
                Ok(()) => Ok(()),
                Err((e, CommitFailureDisposition::LeaveOpen)) if e.code == ErrorCode::Busy && read_only => {
                    // "if( rc==SQLITE_BUSY && p->readOnly ){ sqlite3VdbeLeave(p); return SQLITE_BUSY; }"
                    return Err(e);
                }
                Err((e, CommitFailureDisposition::LeaveOpen)) if e.code == ErrorCode::Busy => Err(e),
                Err((e, CommitFailureDisposition::LeaveOpen)) if e.code == ErrorCode::Constraint => Err(e),
                Err((e, CommitFailureDisposition::LeaveOpen)) => {
                    // An I/O error of the commit (two-phase commit): C rolls the transaction back
                    // ("sqlite3RollbackAll(db, SQLITE_OK)", autocommit 1; the pager is in its error
                    // state and the journal stays hot until the next access). The engine's pager has
                    // no error state: its transaction stays open as in the engine's own COMMIT
                    // (difference E28, `m3c/fault/fault.c`).
                    return Err(e);
                }
                Err((e, CommitFailureDisposition::RolledBack)) => {
                    // (the engine's coordinator rolled back already and cleared the transaction
                    // state; C keeps the savepoints and db->autoCommit as they are)
                    *ctx.savepoints = saved;
                    ctx.publish();
                    return Ok(Some(e));
                }
            }
        }
    };
    match rc {
        Err(e) => {
            // "sqlite3SystemError(db, rc); p->rc = rc; sqlite3RollbackAll(db, SQLITE_OK);
            //  p->nChange = 0;"
            let had_write_tx = ctx.db_set.any_in_write_transaction();
            let _ = crate::engine::rollback_all_databases_trip(ctx, true, 0);
            *ctx.rollback_count += 1;
            *ctx.in_user_btree_tx = false;
            *ctx.schema_changed_in_tx = false;
            ctx.deferred_fk_suspects.clear();
            ctx.mutation_pipeline.clear();
            ctx.publish();
            if had_write_tx {
                ctx.commit_hooks.invoke_rollback_hook()?;
            }
            Ok(Some(e))
        }
        Ok(()) => {
            // "db->nDeferredCons = 0; db->nDeferredImmCons = 0; db->flags &= ~SQLITE_DeferFKs;
            //  sqlite3CommitInternalChanges(db);"
            ctx.deferred_fk_suspects.clear();
            *ctx.schema_changed_in_tx = false;
            *ctx.in_user_btree_tx = false;
            ctx.mutation_pipeline.clear();
            ctx.publish();
            Ok(None)
        }
    }
}

/// Load text registers in the encoding from `bind`, including after a reprepare.
fn bind_machine_parameters(
    vm: &mut Vdbe,
    (values, text_encodings): (&[Value], &[Option<TextEncoding>]),
    current_encoding: TextEncoding,
) {
    debug_assert_eq!(values.len(), text_encodings.len());
    for (i, (value, encoding)) in values.iter().zip(text_encodings).enumerate() {
        let encoding = encoding.unwrap_or(current_encoding) as u8;
        vm.bind(i + 1, value);
        vm.a_var[i].change_encoding(encoding);
        vm.a_var[i].enc = encoding;
    }
}

/// Steps executed between the eager VM's successive RETURNING boundaries.
#[derive(Debug, Default)]
pub(crate) struct ReturningVmSteps {
    pub(crate) rows: std::collections::VecDeque<u32>,
    pub(crate) terminal: u32,
    /// The terminal result was an interruption from the VM itself.
    pub(crate) interrupted: bool,
}

impl ReturningVmSteps {
    pub(crate) fn next_row(&mut self) -> u32 {
        self.rows.pop_front().expect("one VM step delta per RETURNING row")
    }
}

/// A statement that writes, run by the machine to its end inside the engine's write
/// statement (`lib.rs`: the implicit transaction, the statement savepoint, the commit or
/// the abort of the statement are the engine's, as for its own executor). `prog` is the
/// program C generates for the statement.
///
/// What `sqlite3VdbeHalt` does with the counters: a statement that ends normally sets
/// `changes()` to its `nChange` and adds it to `total_changes()`.
pub(crate) fn run_write(
    ctx: &mut ExecContext<'_>,
    prog: &Arc<Program>,
    params: (&[Value], &[Option<TextEncoding>]),
    sql: &str,
    mut returning_steps: Option<&mut ReturningVmSteps>,
) -> Result<crate::engine::QueryOutput> {
    let mut vm = begin_write_vm(ctx, prog, params, sql)?;
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let res = with_write_host(ctx, |host| {
        let mut previous_steps = 0;
        let r = loop {
            let result = vm.exec(host);
            if let Some(steps) = returning_steps.as_deref_mut() {
                let current = vm.a_counter[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP];
                let delta = current.wrapping_sub(previous_steps);
                previous_steps = current;
                if matches!(result, Ok(true)) {
                    steps.rows.push_back(delta);
                } else {
                    steps.terminal = delta;
                    steps.interrupted = result.as_ref().is_err_and(|error| error.code == ErrorCode::Interrupt);
                }
            }
            match result {
                Ok(true) => rows.push(vm.result_row().iter().map(Mem::to_value).collect()),
                Ok(false) => break Ok(()),
                Err(e) => break Err(e),
            }
        };
        host.ctx.progress.add_ops(vm.n_vm_step);
        finish_write_vm(host, &mut vm, r, !rows.is_empty(), sql)
    });
    crate::engine::c_statement_halt(ctx);
    crate::engine::note_corrupt_in_transaction(ctx, &res);
    res.map(|()| crate::engine::QueryOutput { column_names: Vec::new(), rows })
}

pub(crate) fn begin_write_vm(
    ctx: &mut ExecContext<'_>,
    prog: &Arc<Program>,
    params: (&[Value], &[Option<TextEncoding>]),
    sql: &str,
) -> Result<Vdbe> {
    // `Vdbe.usesStmtJournal` (C: `isMultiWrite && mayAbort`): without it C opens no
    // statement transaction (see `engine::apply_stmt_journal_policy`).
    sqliters_types::dtrace!("TR|stmt|usj|v={}", u8::from(prog.uses_stmt_journal));
    if let Some(sp_slot) = ctx.stmt_tx.stmt_sp_slot {
        if prog.uses_stmt_journal {
            sqliters_types::dtrace!("TR|stmt|journal|open");
            // OP_Transaction: "rc = sqlite3VtabSavepoint(db, SAVEPOINT_BEGIN, p->iStatement-1)"
            if ctx.db_set.vtab_registry().has_any_in_tx() {
                crate::engine::vtab_savepoint_before_stmt(ctx, sp_slot)?;
            }
        } else {
            ctx.stmt_tx.stmt_sp_slot = None;
            ctx.stmt_tx.no_stmt_journal = true;
        }
    }
    let mut vm = Vdbe::new(Arc::clone(prog));
    vm.rewind();
    bind_machine_parameters(&mut vm, params, ctx.encoding());
    vm.trace_sql(sql);
    RUNS.with(|r| r.set(r.get() + 1));
    ctx.stmt_tx.exec_depth += 1;
    Ok(vm)
}

fn with_write_host<R>(
    ctx: &mut ExecContext<'_>,
    run: impl FnOnce(&mut WriteHost<'_, '_>) -> R,
) -> R {
    let encoding = ctx.encoding();
    // PRAGMA max_page_count: the pagers refuse a page past the limit when it is fetched
    // (getPageNormal), for every write of the statement
    let mx: Vec<(usize, u32)> = ctx
        .db_set
        .slots()
        .iter()
        .enumerate()
        .filter(|(_, s)| s.btree.is_some())
        .map(|(i, s)| (i, s.max_page_count))
        .collect();
    for &(i, m) in &mx {
        if let Some(bt) = ctx.db_set.slot_mut(DatabaseId(i)).and_then(|s| s.btree.as_mut()) {
            bt.pager_mut().set_mx_pgno(m);
        }
    }
    let result = run(&mut WriteHost { ctx, encoding, control: false, sp_pos: 0, read_stmt: false });
    for slot in ctx.db_set.slots_mut() {
        if let Some(bt) = slot.btree.as_mut() {
            bt.pager_mut().set_mx_pgno(u32::MAX);
        }
    }
    result
}

/// Runs C's program of a PRAGMA on the no-lock lease (PRAGMA journal_mode: OP_JournalMode for
/// each database it names, then OP_ResultRow) and returns its rows.
pub(crate) fn run_nolock_pragma_program(
    ctx: &mut ExecContext<'_>,
    prog: &Arc<Program>,
    params: (&[Value], &[Option<TextEncoding>]),
    sql: &str,
) -> Result<crate::engine::QueryOutput> {
    use sqliters_vdbe::opcodes::OP_JournalMode;
    // The engine's journal-mode change stages a change of several databases together
    // (`engine::apply_journal_mode_on_slot`): how many the program changes decides it.
    let targets: Vec<i32> = prog.a_op.iter().filter(|op| op.opcode == OP_JournalMode).map(|op| op.p3).collect();
    ctx.stmt_tx.journal_mode_single_target = targets.len() == 1;
    if targets.len() > 1
        && let Some(&mode) = targets.first()
        && mode >= 0
    {
        let target = match mode {
            0 => sqliters_pager::JournalMode::Delete,
            1 => sqliters_pager::JournalMode::Persist,
            2 => sqliters_pager::JournalMode::Off,
            3 => sqliters_pager::JournalMode::Truncate,
            4 => sqliters_pager::JournalMode::Memory,
            _ => sqliters_pager::JournalMode::Wal,
        };
        ctx.stmt_tx.coordinated_journal_mode = crate::engine::can_coordinate_journal_mode(ctx, target);
    }
    let encoding = ctx.encoding();
    let mut vm = Vdbe::new(Arc::clone(prog));
    vm.rewind();
    bind_machine_parameters(&mut vm, params, encoding);
    vm.trace_sql(sql);
    let mut host = WriteHost { ctx, encoding, control: false, sp_pos: 0, read_stmt: false };
    let mut rows = Vec::new();
    let r = loop {
        match vm.exec(&mut host) {
            Ok(true) => rows.push(vm.result_row().iter().map(Mem::to_value).collect()),
            Ok(false) => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    if vm.not_halted {
        vm.halt(&mut host);
    }
    host.ctx.progress.add_ops(vm.n_vm_step);
    if vm.expired_on_reset || vm.expired {
        *host.ctx.expire_self_only = true;
    }
    r.map(|()| crate::engine::QueryOutput { column_names: column_names(prog).unwrap_or_default(), rows })
}

/// Runs C's VACUUM program (sqlite3Vacuum: the INTO expression, then OP_Vacuum). The failure
/// keeps the kind `run_vacuum` gave it.
pub(crate) fn run_vacuum_program(
    ctx: &mut ExecContext<'_>,
    prog: &Arc<Program>,
    params: (&[Value], &[Option<TextEncoding>]),
    sql: &str,
) -> std::result::Result<crate::engine::QueryOutput, crate::engine::VacuumFail> {
    use crate::engine::VacuumFail;
    let encoding = ctx.encoding();
    let mut vm = Vdbe::new(Arc::clone(prog));
    vm.rewind();
    bind_machine_parameters(&mut vm, params, encoding);
    vm.trace_sql(sql);
    let mut host = WriteHost { ctx, encoding, control: false, sp_pos: 0, read_stmt: false };
    let r = loop {
        match vm.exec(&mut host) {
            Ok(true) => {}
            Ok(false) => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    if vm.not_halted {
        vm.halt(&mut host);
    }
    host.ctx.progress.add_ops(vm.n_vm_step);
    match r {
        Ok(()) => Ok(crate::engine::QueryOutput::default()),
        Err(e) => Err(match host.ctx.stmt_tx.vacuum_fail.take() {
            Some(1) => VacuumFail::LockRecoveryPending(e),
            Some(2) => VacuumFail::Poison(e),
            _ => VacuumFail::Clean(e),
        }),
    }
}

/// Step a nested point write while leaving the enclosing statement's journal
/// and transaction in its owner's hands.
pub(crate) fn run_shadow_write(
    ctx: &mut ExecContext<'_>,
    prog: Arc<Program>,
    params: &[Value],
) -> Result<()> {
    let encoding = ctx.encoding();
    let mut vm = Vdbe::new(prog);
    vm.rewind();
    for (index, value) in params.iter().enumerate() {
        vm.bind(index + 1, value);
    }
    let mut host = WriteHost { ctx, encoding, control: false, sp_pos: 0, read_stmt: false };
    let result = vm.exec(&mut host).map(|_| ());
    if vm.not_halted {
        vm.halt(&mut host);
    }
    host.ctx.progress.add_ops(vm.n_vm_step);
    if result.is_ok() {
        crate::engine::note_nested_statement_changes(host.ctx, vm.n_change as u64);
    } else {
        host.ctx.runtime.last_changes = 0;
    }
    result
}

/// Step the nested shadow lookup to its first row. The storage module resets a
/// successful lookup at SQLITE_ROW, so the read does not step through OP_Halt.
pub(crate) fn run_shadow_row_lookup(
    ctx: &mut ExecContext<'_>,
    prog: Arc<Program>,
    params: &[Value],
) -> Result<Option<Vec<Value>>> {
    run_shadow_query(ctx, prog, params, true).map(|mut rows| rows.pop())
}

/// A virtual-table module runs one statement of its own on the connection (C: the module's
/// sqlite3_prepare_v3() + sqlite3_step(), e.g. the shadow table statements of fts5 and rtree):
/// C's generator prepares it and the machine runs it to its end. Returns its result rows and
/// the rows it changed (`p->nChange`); `None` when the statement is not one statement or the
/// generator or the machine cannot run it (the caller runs it another way).
pub(crate) fn run_module_statement(
    ctx: &mut ExecContext<'_>,
    sql: &str,
    params: &[Value],
) -> Option<Result<(Vec<Vec<Value>>, u64)>> {
    // sqlite3_step(): "while( (rc = sqlite3Step(v))==SQLITE_SCHEMA && cnt++ <
    // SQLITE_MAX_SCHEMA_RETRY ){ ... rc2 = rc = sqlite3Reprepare(v); ... }"
    for _ in 0..crate::SQLITE_MAX_SCHEMA_RETRY {
        match run_module_statement_once(ctx, sql, params)? {
            Err(e) if e.code == ErrorCode::Schema => {
                // (OP_Transaction found the schema cookie changed: sqlite3ResetOneSchema(db,
                // iDb); sqlite3Reprepare() prepares the statement on the reloaded schema)
                if let Err(e) = reload_changed_schemas(ctx) {
                    return Some(Err(e));
                }
            }
            r => return Some(r),
        }
    }
    Some(Err(SqliteError::new(ErrorCode::Schema, "database schema has changed")))
}

/// The schemas whose cookie another connection changed are read again (sqlite3ResetOneSchema
/// and the load of sqlite3Reprepare's prepare).
fn reload_changed_schemas(ctx: &mut ExecContext<'_>) -> Result<()> {
    let mut changed = false;
    for i in 0..ctx.db_set.slot_count() {
        let Some(slot) = ctx.db_set.slots_mut().get_mut(i) else { continue };
        let name = slot.name.clone();
        let Some(bt) = slot.btree.as_mut() else { continue };
        let cookie = bt.pager().header().schema_cookie;
        if slot.schema.loaded && slot.schema.schema_cookie != cookie {
            slot.schema.ensure_fresh_in_tx_for_schema(bt, &name)?;
            ctx.db_set.c_vtab_schema_clear(i);
            changed = true;
        }
    }
    if changed {
        ctx.db_set.rebind_all_collations(ctx.collations);
        ctx.db_set.reconcile_temp_triggers()?;
        *ctx.schema_generation += 1;
    }
    Ok(())
}

/// One attempt of [`run_module_statement`].
fn run_module_statement_once(
    ctx: &mut ExecContext<'_>,
    sql: &str,
    params: &[Value],
) -> Option<Result<(Vec<Vec<Value>>, u64)>> {
    let key = {
        let ctx = &*ctx;
        crate::cgen::nested_prepare_key(
            &crate::cgen::DbState::of_ctx(ctx), ctx.current_functions, ctx.collations, *ctx.schema_generation,
        )
    };
    let prog = match ctx.db_set.vtab_registry().module_program(sql, key) {
        Some(prog) => prog,
        None => {
            let (res, tail) = {
                let ctx = &*ctx;
                crate::cgen::prepare_nested(
                    &crate::cgen::DbState::of_ctx(ctx),
                    ctx.current_functions,
                    ctx.collations,
                    sql,
                    // (the module's statements are not shown to the authorizer: C shows them
                    // once, when the module prepares the statement it keeps - F1.10)
                    true,
                    None,
                )
            };
            let prog = match res {
                PrepareResult::Program(p) => p,
                // (sqlite3_prepare of the statement failed: the module gets C's error)
                PrepareResult::Error { code, message, .. } => {
                    return Some(Err(SqliteError::with_extended(code, message)));
                }
                PrepareResult::Unsupported(_) => return None,
            };
            if tail < sql.len()
                && !sql[tail..].trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ';').is_empty()
            {
                return None;
            }
            let unsupported = if prog.read_only {
                sqliters_vdbe::vdbe::unsupported_reason(&prog)
            } else {
                sqliters_vdbe::vdbe::unsupported_reason_write(&prog)
            };
            if unsupported.is_some() {
                return None;
            }
            let prog = Arc::new(*prog);
            ctx.db_set.vtab_registry_mut().keep_module_program(sql, key, Arc::clone(&prog));
            prog
        }
    };
    let encoding = ctx.encoding();
    // sqlite3CodeVerifySchema(pParse, 1): a statement that verifies the TEMP schema (its
    // OP_Transaction on database 1) opens the TEMP database while it is prepared
    // (sqlite3OpenTempDatabase)
    if !ctx.db_set.is_temp_open()
        && prog.a_op.iter().any(|op| op.opcode == sqliters_vdbe::opcodes::OP_Transaction && op.p1 == 1)
    {
        let writable_schema = *ctx.writable_schema;
        if let Err(e) = ctx.db_set.ensure_temp_open(encoding, writable_schema) {
            return Some(Err(e));
        }
    }
    // OP_Transaction: "if( p->usesStmtJournal && pOp->p2 && (db->autoCommit==0 ||
    // db->nVdbeRead>1) ){ ... sqlite3BtreeBeginStmt(pBt, p->iStatement) }": the calling
    // statement is reading (nVdbeRead>1), so a statement that may abort opens a statement
    // transaction on each database it writes, unless the calling statement holds one.
    let mut stmt_journals: Vec<(DatabaseId, usize)> = Vec::new();
    if prog.uses_stmt_journal && ctx.stmt_tx.stmt_sp_slot.is_none() {
        let mut dbs: Vec<usize> = prog.a_op.iter()
            .filter(|op| op.opcode == sqliters_vdbe::opcodes::OP_Transaction && op.p2 != 0)
            .map(|op| op.p1 as usize)
            .collect();
        dbs.dedup();
        for i_db in dbs {
            let db_id = DatabaseId(i_db);
            if let Err(e) = ctx.ensure_write_db(db_id, false) {
                close_module_stmt_journals(ctx, &stmt_journals, false);
                return Some(Err(e));
            }
            let Some(bt) = ctx.db_set.slot_mut(db_id).and_then(|s| s.btree.as_mut()) else { continue };
            let depth = bt.pager().subsavepoint_depth();
            if let Err(e) = bt.pager_mut().ensure_subsavepoints(depth + 1) {
                close_module_stmt_journals(ctx, &stmt_journals, false);
                return Some(Err(e));
            }
            if bt.pager().subsavepoint_depth() == depth + 1 {
                stmt_journals.push((db_id, depth));
            }
        }
    }
    let mut vm = Vdbe::new(prog);
    vm.rewind();
    for (index, value) in params.iter().enumerate() {
        vm.bind(index + 1, value);
    }
    let mut host = WriteHost { ctx, encoding, control: false, sp_pos: 0, read_stmt: false };
    let result = (|| -> Result<Vec<Vec<Value>>> {
        let mut rows = Vec::new();
        while vm.exec(&mut host)? {
            rows.push(vm.result_row().iter().map(Mem::to_value).collect());
        }
        Ok(rows)
    })();
    if vm.not_halted {
        vm.halt(&mut host);
    }
    host.ctx.progress.add_ops(vm.n_vm_step);
    // (sqlite3VdbeCloseStatement: SAVEPOINT_RELEASE, or SAVEPOINT_ROLLBACK then RELEASE)
    close_module_stmt_journals(host.ctx, &stmt_journals, result.is_ok());
    if let Err(e) = &result
        && e.code == ErrorCode::Schema
    {
        host.ctx.db_set.vtab_registry_mut().forget_module_program(sql);
    }
    Some(result.map(|rows| (rows, vm.n_change as u64)))
}

/// Ends the statement transactions [`run_module_statement`] opened.
fn close_module_stmt_journals(ctx: &mut ExecContext<'_>, journals: &[(DatabaseId, usize)], ok: bool) {
    for &(db_id, depth) in journals.iter().rev() {
        if let Some(bt) = ctx.db_set.slot_mut(db_id).and_then(|s| s.btree.as_mut()) {
            if !ok {
                let _ = bt.rollback_to_subsavepoint(depth);
            }
            let _ = bt.pager_mut().release_subsavepoint(depth);
        }
    }
}

pub(crate) fn run_shadow_query(
    ctx: &mut ExecContext<'_>,
    prog: Arc<Program>,
    params: &[Value],
    first_row_only: bool,
) -> Result<Vec<Vec<Value>>> {
    let encoding = ctx.encoding();
    let mut vm = Vdbe::new(prog);
    vm.rewind();
    for (index, value) in params.iter().enumerate() {
        vm.bind(index + 1, value);
    }
    let mut host = WriteHost { ctx, encoding, control: false, sp_pos: 0, read_stmt: false };
    let result = (|| {
        let mut rows = Vec::new();
        while vm.exec(&mut host)? {
            rows.push(vm.result_row().iter().map(Mem::to_value).collect());
            if first_row_only {
                break;
            }
        }
        Ok(rows)
    })();
    if vm.not_halted {
        vm.halt(&mut host);
    }
    host.ctx.progress.add_ops(vm.n_vm_step);
    result
}

fn finish_write_vm(
    host: &mut WriteHost<'_, '_>,
    vm: &mut Vdbe,
    r: Result<()>,
    has_returned: bool,
    sql: &str,
) -> Result<()> {
    if r.is_err() && vm.not_halted {
        // (the engine's write statement does not repeat a busy OP_Transaction: it ends here)
        vm.halt(host);
    }
    if vm.expired_on_reset || vm.expired {
        // OP_Expire: "p->expired = pOp->p2+1" (or every statement, this one included); the
        // next sqlite3_step() of the statement prepares it again
        *host.ctx.expire_self_only = true;
    }
    // sqlite3VdbeHalt: "if( p->rc==SQLITE_OK || (p->errorAction==OE_Fail && !isSpecialError) )
    //   (void)sqlite3VdbeCheckFkImmediate(p);" (rc = SQLITE_CONSTRAINT_FOREIGNKEY, OE_Abort)
    let r = match r {
        Ok(()) if vm.n_fk_constraint != 0 => Err(sqliters_vdbe::vdbe::fk_error()),
        Err(e)
            if vm.n_fk_constraint != 0
                && e.conflict_effect == sqliters_types::ConflictResolutionEffect::Fail
                && !matches!(e.code, ErrorCode::NoMem | ErrorCode::IoErr | ErrorCode::Interrupt | ErrorCode::Full | ErrorCode::TooBig) =>
        {
            Err(sqliters_vdbe::vdbe::fk_error())
        }
        r => r,
    };
    if r.is_ok() {
        // sqlite3VdbeHalt: "if( p->changeCntOn ) sqlite3VdbeSetChanges(db, p->nChange)" —
        // when the statement halts: after its last row, which the caller returns later
        if vm.prog.change_cnt_on {
            let n = vm.n_change;
            if !has_returned {
                host.set_changes(n);
            } else {
                host.ctx.stmt_tx.pending_changes = Some(n);
            }
        }
    } else {
        if r.as_ref().is_err_and(|error| error.extended_code == sqliters_types::extended::SQLITE_CONSTRAINT_FOREIGNKEY)
            && vm.failed_opcode() == Some(sqliters_vdbe::opcodes::OP_FkCheck)
        {
            host.ctx.stmt_tx.fk_check_before_result = true;
        }
        if let Some(path) = std::env::var_os("SQLITERS_VDBE_ERRLOG") {
            use std::io::Write;
            if let (Err(e), Ok(mut f)) = (&r, std::fs::OpenOptions::new().create(true).append(true).open(path)) {
                let _ = writeln!(f, "pc={} op={} err={} :: {}", vm.pc, vm.failed_op(), e.message, sql);
            }
        }
        // sqlite3VdbeHalt: a statement stopped by OE_Fail keeps what it did
        // ("eStatementOp = SAVEPOINT_RELEASE", `sqlite3VdbeSetChanges(db, p->nChange)`);
        // one that is rolled back — the statement or the transaction — counts nothing
        // (the abort of the engine's write statement sets `changes()` to 0).
        if vm.prog.change_cnt_on
            && let Err(e) = &r
            && e.conflict_effect == sqliters_types::ConflictResolutionEffect::Fail
            && !matches!(e.code, ErrorCode::NoMem | ErrorCode::IoErr | ErrorCode::Interrupt | ErrorCode::Full | ErrorCode::TooBig)
        {
            let n = vm.n_change;
            host.set_changes(n);
        }
    }
    r
}

/// The write VM can suspend in C's private temporary RETURNING loop.
pub(crate) fn has_parkable_returning_tail(program: &Program) -> bool {
    use sqliters_vdbe::opcodes::{
        OP_Column, OP_FkCheck, OP_Halt, OP_Next, OP_OpenEphemeral, OP_ResultRow, OP_Rewind,
    };

    if program.read_only {
        return false;
    }
    let n_col = program.n_res_column as usize;
    let mut results = program.a_op.iter().enumerate().filter(|(_, op)| op.opcode == OP_ResultRow);
    let Some((row, result)) = results.next() else { return false; };
    let Some(rewind_at) = row.checked_sub(n_col + 1) else { return false; };
    let Some(fk_at) = rewind_at.checked_sub(1) else { return false; };
    let Some(after) = program.a_op.get(row + 1..=row + 2) else { return false; };
    let rewind = &program.a_op[rewind_at];
    let next = &after[0];
    let halt = &after[1];
    n_col > 0
        && results.next().is_none()
        && program.a_op.iter().any(|op| op.opcode == OP_OpenEphemeral
            && op.p1 == rewind.p1 && op.p2 as usize == n_col)
        && program.a_op[fk_at].opcode == OP_FkCheck
        && rewind.opcode == OP_Rewind && rewind.p2 as usize == row + 2
        && result.p2 as usize == n_col
        && program.a_op[rewind_at + 1..row].iter().enumerate().all(|(i, op)| {
            op.opcode == OP_Column && op.p1 == rewind.p1
                && op.p2 as usize == i && op.p3 == result.p1 + i as i32
        })
        && next.opcode == OP_Next && next.p1 == rewind.p1 && next.p2 as usize == rewind_at + 1
        && halt.opcode == OP_Halt && halt.p1 == 0
}

pub(crate) fn step_parked_write(
    ctx: &mut ExecContext<'_>,
    vm: &mut Vdbe,
    had_row: bool,
    sql: &str,
) -> Result<Option<Vec<Value>>> {
    let res = with_write_host(ctx, |host| {
        let previous = vm.n_vm_step;
        let r = vm.exec_defer_done_progress(host);
        host.ctx.progress.add_ops(vm.n_vm_step.wrapping_sub(previous));
        match r {
            Ok(true) => Ok(Some(vm.result_row().iter().map(Mem::to_value).collect())),
            terminal => finish_write_vm(host, vm, terminal.map(|_| ()), had_row, sql).map(|()| None),
        }
    });
    if !matches!(&res, Ok(Some(_))) {
        crate::engine::c_statement_halt(ctx);
        crate::engine::note_corrupt_in_transaction(ctx, &res);
    }
    res
}

pub(crate) fn halt_parked_write(ctx: &mut ExecContext<'_>, vm: &mut Vdbe) {
    let encoding = ctx.encoding();
    vm.halt(&mut WriteHost { ctx, encoding, control: false, sp_pos: 0, read_stmt: false });
    crate::engine::c_statement_halt(ctx);
}

pub(crate) fn complete_parked_write_progress(inner: &mut ConnectionInner, vm: &mut Vdbe) -> Result<()> {
    vm.complete_done_progress(&mut MachineHost::new(inner))
}

/// A transaction-control statement (`BEGIN`, `COMMIT`, `END`, `ROLLBACK`, `SAVEPOINT`,
/// `RELEASE`, `ROLLBACK TO`) run by the machine: C's program (`OP_Transaction`,
/// `OP_AutoCommit`, `OP_Savepoint`) decides, the engine's transaction state is what it acts
/// on. `start`: the first step (`sqlite3VdbeRewind`); otherwise `vm` repeats the instruction
/// that returned `SQLITE_BUSY`. After an error, `vm.not_halted` tells that the statement is
/// still running (C's `goto vdbe_return`).
pub(crate) fn run_control(ctx: &mut ExecContext<'_>, vm: &mut Vdbe, start: bool, sql: &str) -> Result<()> {
    if start {
        vm.rewind();
        vm.trace_sql(sql);
        RUNS.with(|r| r.set(r.get() + 1));
    }
    let encoding = ctx.encoding();
    let mut host = WriteHost { ctx, encoding, control: true, sp_pos: 0, read_stmt: false };
    let steps_before = vm.n_vm_step;
    let r = vm.exec(&mut host);
    host.ctx.progress.add_ops(vm.n_vm_step - steps_before);
    if let Err(e) = &r
        && let Some(path) = std::env::var_os("SQLITERS_VDBE_ERRLOG")
    {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "pc={} op={} err={} :: {}", vm.pc, vm.failed_op(), e.message, sql);
        }
    }
    r.map(|_| ())
}

/// `sqlite3_reset` / `sqlite3_finalize` of a transaction-control statement that stopped at
/// `SQLITE_BUSY` or at a deferred foreign key violation without halting: `sqlite3VdbeHalt`
/// with `p->rc` set. A statement that is not read-only (`BEGIN IMMEDIATE` / `EXCLUSIVE`
/// whose `OP_Transaction` was busy) is then the writer of an autocommit connection: "else{
/// sqlite3RollbackAll(db, SQLITE_OK); }".
pub(crate) fn halt_control(ctx: &mut ExecContext<'_>, vm: &mut Vdbe) {
    let encoding = ctx.encoding();
    let read_only = vm.prog.read_only;
    {
        let mut host = WriteHost { ctx, encoding, control: true, sp_pos: 0, read_stmt: false };
        vm.halt(&mut host);
    }
    let auto_commit = !*ctx.explicit_tx && !*ctx.implicit_savepoint_tx;
    if !read_only && auto_commit && ctx.activity.other_writers == 0 && ctx.db_set.any_in_write_transaction() {
        let had_write_tx = ctx.db_set.any_in_write_transaction();
        let _ = crate::engine::rollback_all_databases_trip(ctx, true, 0);
        *ctx.rollback_count += 1;
        *ctx.in_user_btree_tx = false;
        ctx.deferred_fk_suspects.clear();
        ctx.publish();
        if had_write_tx {
            let _ = ctx.commit_hooks.invoke_rollback_hook();
        }
    }
}

/// `sqlite3_step` of a statement the machine runs: the next row, or `None` at the end
/// (`SQLITE_DONE`; the statement has halted). `start`: the first step of an execution
/// (`sqlite3VdbeRewind`, the parameters are bound).
pub(crate) fn step(
    inner: &mut ConnectionInner,
    shared: &Arc<crate::ConnectionShared>,
    hid: crate::HandleId,
    vm: &mut Vdbe,
    params: (&[Value], &[Option<TextEncoding>]),
    start: bool,
    sql: &str,
    function_generation: u64,
) -> (Result<Option<Vec<Value>>>, Option<usize>) {
    if start {
        vm.rewind();
        bind_machine_parameters(vm, params, inner.effective_encoding());
        vm.trace_sql(sql);
        vm.expire_seq = inner.db_set.c_expire_seq();
        RUNS.with(|r| r.set(r.get() + 1));
    } else if vm.expire_seq != inner.db_set.c_expire_seq() {
        // sqlite3ExpirePreparedStatements(db, 0) ran since the execution started
        vm.expired = true;
    }
    // 'now' is the same within one step (`p->iCurrentTime = 0` at every sqlite3VdbeExec)
    let prev_ts = inner.runtime.stmt_timestamp_ms;
    if prev_ts.is_none() {
        inner.runtime.stmt_timestamp_ms = Some(inner.db_set.main_btree().pager().vfs().current_unix_millis());
    }
    let mut pragma_schema_error_offset = None;
    let res = if vm.prog.needs_connection() {
        // Virtual tables: their methods run SQL of their own and reach the connection through
        // the engine's statement context (`ExecContext`), as in a statement that writes.
        let summary = inner.activity.summary_excluding(hid, &inner.db_set);
        let encoding = inner.effective_encoding();
        let mut stmt_tx = crate::engine::StmtTxTracker {
            prepared_function_generation: Some(function_generation), ..Default::default()
        };
        let mut expire_self_only = false;
        let result = inner.with_exec_ctx(shared, summary, &mut stmt_tx, &mut expire_self_only, |ctx| {
            let steps_before = vm.n_vm_step;
            let mut host = WriteHost { ctx, encoding, control: false, sp_pos: 0, read_stmt: true };
            let r = vm.exec(&mut host);
            host.ctx.progress.add_ops(vm.n_vm_step - steps_before);
            r
        });
        // attachFunc -> sqlite3Init: the column CollSeq entries of every catalog survive a later
        // DETACH
        for name in std::mem::take(&mut stmt_tx.c_collation_entries) {
            inner.collations.note_entry(&name);
        }
        pragma_schema_error_offset = stmt_tx.pragma_schema_error_offset;
        result
    } else {
        let steps_before = vm.n_vm_step;
        let prepared_functions = inner.functions.function_registry_at(function_generation);
        let mut host = MachineHost::new(inner);
        host.sort_worker_conn_id = vm.prog.worker_file_sort.then_some(shared.conn_id);
        host.prepared_functions = prepared_functions.as_ref();
        {
            // A function of this statement may run SQL on the connection (sqlite3_exec from
            // an xFunc): the machine's cursors and transaction stay its own, and the host
            // lends the whole connection while the function runs.
            host.scoped_connection = Some(shared);
        }
        let r = vm.exec(&mut host);
        // (the engine's tick counter, `Connection::progress_op_count`)
        host.prog().add_ops(vm.n_vm_step - steps_before);
        // the read transactions OP_Transaction began belong to this statement
        if !inner.machine_lazy_reads.is_empty() {
            let lazy = std::mem::take(&mut inner.machine_lazy_reads);
            inner.activity.update_instances(hid, &lazy, &[]);
        }
        r
    };
    inner.runtime.stmt_timestamp_ms = prev_ts;
    // abort_due_to_error: "if( rc==SQLITE_CORRUPT && db->autoCommit==0 ){ db->flags |=
    // SQLITE_CorruptRdOnly; }"
    if let Err(e) = &res
        && e.code == ErrorCode::Corrupt
        && e.extended_code == ErrorCode::Corrupt as i32
        && !vm.has_sort_callback_error()
        && !inner.is_autocommit()
    {
        inner.db_set.set_corrupt_rdonly(true);
    }
    let row = match res {
        Ok(true) => Ok(Some(vm.result_row().iter().map(Mem::to_value).collect())),
        Ok(false) => Ok(None),
        Err(e) => {
            if let Some(path) = std::env::var_os("SQLITERS_VDBE_ERRLOG") {
                // Port aid: where a statement run by the machine failed.
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                    let _ = writeln!(f, "pc={} op={} err={} :: {}", vm.pc, vm.failed_op(), e.message, sql);
                }
            }
            Err(e)
        }
    };
    (row, pragma_schema_error_offset)
}

/// The keys (`engine::vtab_cursor_key`) of positioned cursors that need the host's write guard.
pub(crate) fn positioned_vtab_keys(inner: &ConnectionInner, vm: &Vdbe) -> Vec<u64> {
    let reg = inner.db_set.vtab_registry();
    vm.positioned_vtabs_needing_write_guard()
        .filter_map(|vt| reg.get_connected_by_id(&vt.name, vt.id).map(|e| crate::engine::vtab_cursor_key(&e.db_name, &vt.name)))
        .collect()
}

/// `sqlite3VdbeHalt` of a statement that is reset or finalized before its end: its cursors
/// are closed.
pub(crate) fn halt(inner: &mut ConnectionInner, vm: &mut Vdbe) {
    // (closing a virtual-table cursor needs no statement context: the cursor is dropped)
    let mut host = MachineHost::new(inner);
    vm.halt(&mut host);
}

/// Instruction costs of a generated single-cursor scan with one optional rejection branch.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ReadScanVmSteps {
    pub(crate) virtual_table: bool,
    start: u32,
    test: u32,
    emit: u32,
    advance: u32,
    halt: u32,
}

impl ReadScanVmSteps {
    pub(crate) fn prepare(
        inner: &ConnectionInner, stmt: Option<&sqliters_syntax::Stmt>, sql: &str,
    ) -> Option<Self> {
        use sqliters_syntax::{
            BinaryOp, Expr, FunctionArgs, ResultColumn, SelectCore, Stmt, TableOrSubquery, UnaryOp,
        };
        use sqliters_vdbe::opcodes::*;

        let Some(Stmt::Select(select)) = stmt else { return None };
        let SelectCore::Select {
            distinct: false, from: Some(from), selection: Some(selection), projection,
            group_by, having: None, windows,
        } = &select.body.head else { return None };
        if inner.authorizer.is_some()
            || !select.ctes.is_empty()
            || !select.body.compounds.is_empty()
            || !select.order_by.is_empty()
            || select.limit.is_some()
            || !from.joins.is_empty()
            || !group_by.is_empty()
            || !windows.is_empty()
            || projection.iter().any(|column| {
                matches!(column, ResultColumn::Expr { expr, .. } if !matches!(expr, Expr::Column(_)))
            })
        {
            return None;
        }
        let TableOrSubquery::Table { name, table_args: None, indexed_by: None, .. } = &from.head
        else { return None };
        let (virtual_table, ordinary_source, expected_branch) = if let Some((_, _, entry)) =
            inner.db_set.find_connected_vtab_entry_in_set(name, false)
        {
            if !entry.module_name.eq_ignore_ascii_case("rtree")
                && !entry.module_name.eq_ignore_ascii_case("rtree_i32")
            {
                return None;
            }
            let Expr::Binary { left, op: BinaryOp::Eq, right } = selection else { return None };
            let classify_rowid = |expr: &Expr| {
                let (operand, unary_plus) = match expr {
                    Expr::Unary { op: UnaryOp::Plus, expr } => (expr.as_ref(), true),
                    _ => (expr, false),
                };
                matches!(operand, Expr::Column(column)
                    if entry.declared.table_schema.is_implicit_rowid_name(&column.column))
                    .then_some(unary_plus)
            };
            let unary_plus = if matches!(right.as_ref(), Expr::Integer(_) | Expr::Bind(_)) {
                classify_rowid(left)?
            } else if matches!(left.as_ref(), Expr::Integer(_) | Expr::Bind(_)) {
                classify_rowid(right)?
            } else {
                return None;
            };
            (true, None, unary_plus.then_some(OP_Ne))
        } else {
            let Expr::FunctionCall {
                args: FunctionArgs::Exprs(args), distinct: false, filter: None, over: None, ..
            } = selection else { return None };
            let literal = |expr: &Expr| matches!(expr,
                Expr::Integer(_) | Expr::Float(_) | Expr::String(_) | Expr::Blob(_)
                | Expr::Bool(_) | Expr::Null | Expr::Bind(_)
            );
            if !args.iter().all(|arg| {
                literal(arg) || matches!(arg, Expr::Column(_))
                    || matches!(arg, Expr::Unary { op: UnaryOp::Negate | UnaryOp::Plus, expr }
                        if literal(expr))
            }) {
                return None;
            }
            let (db, table) = inner.db_set.find_user_table_in_set(name)?;
            if table.without_rowid {
                return None;
            }
            (false, Some((db, table.root_pgno)), Some(OP_IfNot))
        };

        let (PrepareResult::Program(program), _, _) = crate::cgen::c_prepare_quiet(inner, sql)
        else { return None };
        let ops = &program.a_op;
        let init = ops.first()?;
        let init_tail = usize::try_from(init.p2).ok()?;
        let halt = init_tail.checked_sub(1)?;
        let advance = halt.checked_sub(1)?;
        let (open_code, entry_code, advance_code) = if virtual_table {
            (OP_VOpen, OP_VFilter, OP_VNext)
        } else {
            (OP_OpenRead, OP_Rewind, OP_Next)
        };
        let entry = ops.iter().position(|op| op.opcode == entry_code)?;
        let body = entry + 1;
        let open = ops.get(1)?;
        let step_loop = ops.get(advance)?;
        let init_end = ops.last()?;
        if init.opcode != OP_Init || init_tail >= ops.len() || body >= advance
            || open.opcode != open_code || open.p1 != ops[entry].p1
            || ordinary_source.is_some_and(|(db, root)| {
                open.p2 != root as i32 || open.p3 != db.index() as i32
            })
            || ops[entry].p2 != halt as i32 || ops[halt].opcode != OP_Halt
            || step_loop.opcode != advance_code || step_loop.p1 != open.p1
            || step_loop.p2 != body as i32
            || init_end.opcode != OP_Goto || init_end.p2 != 1
        {
            return None;
        }
        let load = |opcode| matches!(opcode,
            OP_Integer | OP_Int64 | OP_Real | OP_Null | OP_String8 | OP_String | OP_Blob
            | OP_Variable | OP_Cast | OP_Explain | OP_ReleaseReg | OP_Noop
        );
        if !ops[2..entry].iter().all(|op| load(op.opcode))
            || !ops[init_tail..ops.len() - 1].iter()
                .all(|op| op.opcode == OP_Transaction || load(op.opcode))
        {
            return None;
        }

        let accepted = if let Some(branch) = expected_branch {
            let check = body + ops[body..advance].iter().position(|op| op.opcode == branch)?;
            if ops[check].p2 != advance as i32 || !ops[body..check].iter().all(|op| {
                load(op.opcode) || matches!(op.opcode,
                    OP_Column | OP_Rowid | OP_RealAffinity | OP_Copy | OP_SCopy | OP_Function
                )
            }) {
                return None;
            }
            check + 1
        } else {
            body
        };
        let result = advance - 1;
        if accepted > result || ops[result].opcode != OP_ResultRow
            || !ops[accepted..result].iter().all(|op| {
                load(op.opcode) || matches!(op.opcode,
                    OP_Column | OP_VColumn | OP_Rowid | OP_RealAffinity | OP_Copy | OP_SCopy
                )
            })
        {
            return None;
        }
        Some(Self {
            virtual_table,
            start: (1 + ops.len() - init_tail + entry) as u32,
            test: (accepted - body) as u32,
            emit: (advance - accepted) as u32,
            advance: (halt - advance) as u32,
            halt: (init_tail - halt) as u32,
        })
    }
}

/// Operations visited since the previous result of a SELECT scan.
#[derive(Debug, Clone)]
pub(crate) struct ReadScanVm {
    steps: ReadScanVmSteps,
    pending: u32,
}

impl ReadScanVm {
    pub(crate) fn new(steps: ReadScanVmSteps) -> Self {
        Self { steps, pending: steps.start }
    }

    /// Check that the legacy reader has the same visit and rejection loop.
    pub(crate) fn for_legacy(
        steps: Option<ReadScanVmSteps>, program: &sqliters_vdbe::VdbeProgram,
    ) -> Option<Self> {
        use sqliters_vdbe::Opcode;

        let steps = steps.filter(|steps| !steps.virtual_table)?;
        let ops = &program.ops;
        let one = |opcode| {
            let mut found = ops.iter().enumerate().filter(|(_, op)| op.opcode == opcode);
            let first = found.next()?;
            found.next().is_none().then_some(first)
        };
        let (rewind, entry) = one(Opcode::Rewind)?;
        let (test, reject) = one(Opcode::JumpIfFalse)?;
        let (row, _) = one(Opcode::ResultRow)?;
        let (next, advance) = one(Opcode::Next)?;
        (rewind < test && test < row && row < next
            && entry.p2 == next as i32 + 1
            && reject.p2 == next as i32
            && advance.p2 == rewind as i32 + 1
            && advance.p1 == entry.p1)
            .then(|| Self::new(steps))
    }

    pub(crate) fn record(&mut self, events: sqliters_vdbe::ReadScanEvents) {
        self.pending = self.pending
            .wrapping_add(self.steps.test.wrapping_mul(events.tests))
            .wrapping_add(self.steps.advance.wrapping_mul(events.advances));
    }

    pub(crate) fn tested(&mut self) {
        self.pending = self.pending.wrapping_add(self.steps.test);
    }

    pub(crate) fn emitted(&mut self) {
        self.pending = self.pending.wrapping_add(self.steps.emit);
    }

    pub(crate) fn advanced(&mut self) {
        self.pending = self.pending.wrapping_add(self.steps.advance);
    }

    pub(crate) fn halted(&mut self) {
        self.pending = self.pending.wrapping_add(self.steps.halt);
    }

    pub(crate) fn take(&mut self) -> u32 {
        std::mem::take(&mut self.pending)
    }
}

/// Exact per-call `nVmStep` and `nProgressLimit` tracker matching `sqlite3VdbeExec`
/// (`sqlite/src/vdbe.c:939-943, 1135-1155, 9532-9541`) for `Engine`-executed writes
/// (`CREATE INDEX` and `Engine` fallback `RETURNING`).
#[derive(Debug, Clone)]
pub(crate) struct EngineVmTracker {
    i_prior: u32,
    call_steps: u64,
    period: u64,
    limit: u64,
    pub interrupted: bool,
}

impl EngineVmTracker {
    pub fn new(i_prior: u32, period: u64) -> Self {
        let limit = if period == 0 {
            u64::MAX
        } else {
            period - (u64::from(i_prior) % period)
        };
        Self {
            i_prior,
            call_steps: 0,
            period,
            limit,
            interrupted: false,
        }
    }

    /// Starts a subsequent `sqlite3_step` call on the same active execution (`VdbeExec` entry).
    pub fn begin_next_step_call(&mut self, period: u64) {
        self.i_prior = self.total_counter();
        self.call_steps = 0;
        self.period = period;
        self.limit = if period == 0 {
            u64::MAX
        } else {
            period - (u64::from(self.i_prior) % period)
        };
        self.interrupted = false;
    }

    #[inline]
    pub fn total_counter(&self) -> u32 {
        self.i_prior.wrapping_add(self.call_steps as u32)
    }

    pub fn advance(
        &mut self,
        progress: &mut ProgressTracker,
        ops: u64,
        check_interrupt: bool,
    ) -> Result<()> {
        self.call_steps = self.call_steps.saturating_add(ops);
        progress.add_ops(ops);
        if check_interrupt && self.period != 0 {
            while self.call_steps >= self.limit {
                self.limit = self.limit.saturating_add(self.period);
                if progress.invoke()? {
                    self.interrupted = true;
                    return Err(SqliteError::new(ErrorCode::Interrupt, "interrupted"));
                }
            }
        }
        Ok(())
    }

    /// Runs C's `vdbe_return:` tail progress check (`while (nVmStep >= nProgressLimit)`).
    pub fn finish_return(&mut self, progress: &mut ProgressTracker) -> Result<()> {
        if self.period != 0 {
            while self.call_steps >= self.limit {
                self.limit = self.limit.saturating_add(self.period);
                if progress.invoke()? {
                    self.interrupted = true;
                    return Err(SqliteError::new(ErrorCode::Interrupt, "interrupted"));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CreateIndexSteps {
    pub(crate) entry: u64,
    pub(crate) setup: u64,
    pub(crate) scan: Option<CreateIndexScanSteps>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CreateIndexScanSteps {
    pub(crate) visit: u64,
    pub(crate) accepted_extra: u64,
}

#[allow(non_upper_case_globals)]
fn is_straight_line_op(op: &VdbeOp) -> bool {
    use sqliters_vdbe::opcodes::*;

    OPCODE_PROPERTY[op.opcode as usize] & OPFLG_JUMP == 0
        && !matches!(op.opcode, OP_Halt | OP_Return | OP_Program)
}

#[allow(non_upper_case_globals)]
fn rejects_row_at(op: &VdbeOp, target: usize) -> bool {
    use sqliters_vdbe::opcodes::*;

    op.p2 == target as i32
        && matches!(
            op.opcode,
            OP_Eq | OP_Ne | OP_Lt | OP_Le | OP_Gt | OP_Ge | OP_If | OP_IfNot | OP_IsNull | OP_NotNull
        )
}

/// Counts the preparation and straight-line index scan of the generated program.
#[allow(non_upper_case_globals)]
pub(crate) fn engine_create_index_steps(inner: &ConnectionInner, sql: &str) -> Option<CreateIndexSteps> {
    use sqliters_vdbe::opcodes::*;

    let PrepareResult::Program(program) = crate::cgen::c_prepare_no_auth_quiet(inner, sql) else {
        return None;
    };
    let ops = &program.a_op;
    let init = ops.first()?;
    if init.opcode != OP_Init {
        return None;
    }
    let init_at = usize::try_from(init.p2).ok()?;
    let (goto, startup) = ops.get(init_at..)?.split_last()?;
    if goto.opcode != OP_Goto || startup.first()?.opcode != OP_Transaction {
        return None;
    }
    let setup_at = usize::try_from(goto.p2).ok()?;
    let setup = ops.get(setup_at..init_at)?;
    let sorter = setup.iter().position(|op| op.opcode == OP_SorterOpen)?;
    let [open_read, rewind] = setup.get(sorter + 1..=sorter + 2)? else {
        return None;
    };
    if open_read.opcode != OP_OpenRead || rewind.opcode != OP_Rewind || rewind.p1 != open_read.p1 {
        return None;
    }
    if !startup.iter().chain(&setup[..=sorter + 1]).all(is_straight_line_op) {
        return None;
    }
    let setup_steps = sorter + 3;
    Some(CreateIndexSteps {
        entry: (startup.len() + 2) as u64,
        setup: setup_steps as u64,
        scan: create_index_scan_steps(ops, setup_at + setup_steps, rewind, setup[sorter].p1),
    })
}

#[allow(non_upper_case_globals)]
fn create_index_scan_steps(
    ops: &[VdbeOp],
    start: usize,
    rewind: &VdbeOp,
    sorter_cursor: i32,
) -> Option<CreateIndexScanSteps> {
    use sqliters_vdbe::opcodes::*;

    let end = usize::try_from(rewind.p2).ok()?;
    let (next, body) = ops.get(start..end)?.split_last()?;
    if next.opcode != OP_Next || next.p1 != rewind.p1 || next.p2 != start as i32 {
        return None;
    }
    // An unfiltered scan, including an optimized constant-true predicate, starts with the key.
    let filter = body.iter().position(|op| rejects_row_at(op, end - 1)).map_or(0, |pc| pc + 1);
    let accepted = &body[filter..];
    let insert = accepted.last()?;
    if insert.opcode != OP_SorterInsert || insert.p1 != sorter_cursor
        || !body[..filter.saturating_sub(1)].iter().chain(accepted).all(is_straight_line_op)
    {
        return None;
    }
    Some(CreateIndexScanSteps {
        // Predicate evaluation through the reject jump, plus Next for either outcome.
        visit: (filter + 1) as u64,
        accepted_extra: accepted.len() as u64,
    })
}

/// Runs C's inner `OP_ParseSchema` catalog scan on a fresh inner `Vdbe` when a progress
/// handler is installed (`build.c:366` / `vdbe.c:6483`), so progress callbacks and interrupts
/// during `CREATE INDEX`'s `OP_ParseSchema` fire at exact C boundaries before commit.
pub(crate) fn run_parse_schema_progress(
    inner_ctx: &mut ExecContext<'_>,
    db_id: DatabaseId,
    index_name: &str,
) -> Result<()> {
    if inner_ctx.progress.interval() == 0 {
        return Ok(());
    }
    let Some(slot_name) = inner_ctx.db_set.slot(db_id).map(|s| s.name.clone()) else {
        return Ok(());
    };
    let escaped_db = slot_name.replace('"', "\"\"");
    let escaped_idx = index_name.replace('\'', "''");
    let z_sql = format!(
        "SELECT*FROM\"{escaped_db}\".sqlite_master WHERE name='{escaped_idx}' AND type='index' ORDER BY rowid"
    );
    let no_host = sqliters_codegen::NoHost;
    let mut db = sqliters_codegen::Db::new(&no_host);
    db.enc = match inner_ctx.encoding() {
        TextEncoding::Utf8 => 1,
        TextEncoding::Utf16Le => 2,
        TextEncoding::Utf16Be => 3,
    };
    db.flags ^= inner_ctx.db_set.c_flags_toggled();
    db.a_db = crate::cgen::database_infos(inner_ctx.db_set);
    let PrepareResult::Program(prog) = sqliters_codegen::prepare_parse_schema_select(db, &z_sql) else {
        return Ok(());
    };
    let mut inner_vm = Vdbe::new(Arc::new(*prog));
    inner_vm.rewind();
    with_write_host(inner_ctx, |host| {
        let mut read_host = WriteHost {
            ctx: host.ctx,
            encoding: host.encoding,
            control: false,
            sp_pos: 0,
            read_stmt: true,
        };
        loop {
            match inner_vm.exec(&mut read_host) {
                Ok(true) => continue,
                Ok(false) => break Ok(()),
                Err(e) => {
                    inner_vm.halt(&mut read_host);
                    break Err(e);
                }
            }
        }
    })
}

#[derive(Clone, Copy)]
enum ReturningScanSource {
    Update,
    InsertSelect,
}

/// Returns the instructions executed for every visit in a full scan with one reject jump.
#[allow(non_upper_case_globals)]
fn returning_filter_scan_ops(
    ops: &[VdbeOp],
    start: usize,
    end: usize,
    source: ReturningScanSource,
) -> Option<usize> {
    use sqliters_vdbe::opcodes::*;
    use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_FULLSCAN_STEP;

    let [body @ .., next] = ops.get(start..=end)? else {
        return None;
    };
    let rewind_at = start.checked_sub(1)?;
    let rewind = &ops[rewind_at];
    if next.opcode != OP_Next
        || next.p5 != SQLITE_STMTSTATUS_FULLSCAN_STEP as u16
        || rewind.opcode != OP_Rewind
        || rewind.p1 != next.p1
        || rewind.p2 != (end + 1) as i32
    {
        return None;
    }
    let rejects_row = |op: &VdbeOp| rejects_row_at(op, end);
    let startup = ops.get(1..rewind_at)?;
    let (startup, filter) = match source {
        ReturningScanSource::Update => {
            let [filter @ .., rowid, insert] = body else {
                return None;
            };
            if rowid.opcode != OP_Rowid
                || rowid.p1 != next.p1
                || insert.opcode != OP_Insert
                || insert.p1 == next.p1
                || insert.p3 != rowid.p2
            {
                return None;
            }
            (startup, filter)
        }
        ReturningScanSource::InsertSelect => {
            let [init, startup @ ..] = startup else {
                return None;
            };
            let [projection @ .., output] = body else {
                return None;
            };
            let [finish, open_temp, read] = ops.get(end + 1..=end + 3)? else {
                return None;
            };
            // The INSERT first consumes the SELECT coroutine into a temporary table.
            if init.opcode != OP_InitCoroutine
                || init.p2 != (end + 2) as i32
                || init.p3 != 2
                || output.opcode != OP_Yield
                || output.p1 != init.p1
                || finish.opcode != OP_EndCoroutine
                || finish.p1 != init.p1
                || open_temp.opcode != OP_OpenEphemeral
                || read.opcode != OP_Yield
                || read.p1 != init.p1
            {
                return None;
            }
            let filter_end = projection.iter().position(rejects_row)? + 1;
            if !projection[filter_end..].iter().all(is_straight_line_op) {
                return None;
            }
            (startup, &projection[..filter_end])
        }
    };
    let (reject, setup) = filter.split_last()?;
    // Startup cannot bypass the scan, and only the final filter instruction can reject.
    let visits_filter = rejects_row(reject) && startup.iter().chain(setup).all(is_straight_line_op);
    visits_filter.then_some(filter.len() + 1)
}

/// Estimates the first-step (`ROW1`, empty `DONE`, or runtime abort) instruction count for an
/// `Engine`-routed `RETURNING` DML statement (`authorizer`, custom collation, `mutation_trace`,
/// or `open_blobs`), matching C's generated `Program` structure when available.
pub(crate) fn estimate_engine_returning_step0(
    inner: &ConnectionInner,
    raw_sql: &str,
    n_rows: usize,
    n_cols: usize,
    aborted: bool,
    stmt_tx: &crate::engine::StmtTxTracker,
) -> u64 {
    use sqliters_vdbe::opcodes::*;
    if let PrepareResult::Program(p) = crate::cgen::c_prepare_no_auth_quiet(inner, raw_sql)
        && has_parkable_returning_tail(&p)
    {
        let row_op = p.a_op.iter().position(|op| op.opcode == OP_ResultRow).unwrap_or(0);
        let rewind_at = row_op.saturating_sub(n_cols + 1);
        let fk_at = rewind_at.saturating_sub(1);
        let init_p2 = p.a_op.first().map_or(0, |op| op.p2.max(0) as usize);
        let init_tail = p.a_op.len().saturating_sub(init_p2);

        let is_skipped_in_loop = |ops: &[VdbeOp], idx: usize| {
            let op = &ops[idx];
            if (op.opcode == OP_Halt && op.p1 != 0) || (op.opcode == OP_FkCounter && op.p2 > 0) {
                return true;
            }
            // Explicit PK rowid skips `NewRowid` after `NotNull r, pc+2`.
            if op.opcode == OP_NewRowid
                && idx > 0
                && ops[idx - 1].opcode == OP_NotNull
                && (ops[idx - 1].p2 as usize) > idx
            {
                return true;
            }
            false
        };

        // Collect all non-overlapping backward loops `(loop_start, loop_end)` inside `1..fk_at`.
        let mut raw_loops: Vec<(usize, usize)> = Vec::new();
        for (pc, op) in p.a_op.iter().enumerate().take(fk_at).skip(1) {
            if op.opcode == OP_Goto || op.opcode == OP_Next {
                let target = op.p2.max(0) as usize;
                if target >= 1 && target < pc {
                    raw_loops.push((target, pc));
                }
            }
        }
        raw_loops.sort_by_key(|&(s, e)| (s, std::cmp::Reverse(e)));
        let mut loops: Vec<(usize, usize)> = Vec::new();
        for (s, e) in raw_loops {
            if loops.last().is_none_or(|&(_, prev_e)| s > prev_e) {
                loops.push((s, e));
            }
        }

        let scan_counts = stmt_tx
            .update_scan_counts
            .map(|scan| (scan, ReturningScanSource::Update))
            .or_else(|| {
                stmt_tx.insert_select_scan_counts
                    .map(|scan| (scan, ReturningScanSource::InsertSelect))
            });
        let mut pre_tail = 1 + init_tail; // `OP_Init` at 0 + `init_p2..len`
        let mut cursor = 1usize;
        for (ls, le) in loops {
            for idx in cursor..ls {
                if !is_skipped_in_loop(&p.a_op, idx) && p.a_op[idx].opcode != OP_Halt {
                    pre_tail += 1;
                }
            }
            let mut loop_active = 0usize;
            for idx in ls..=le {
                if !is_skipped_in_loop(&p.a_op, idx) {
                    loop_active += 1;
                }
            }
            let extra_eof = usize::from(p.a_op[ls].opcode == OP_Yield);
            if !aborted
                && let Some((scan, source)) = scan_counts
                && loop_active == le - ls + 1
                && let Some(scan_ops) = returning_filter_scan_ops(&p.a_op, ls, le, source)
            {
                pre_tail += scan.visited * scan_ops + scan.matched * (loop_active - scan_ops);
            } else {
                pre_tail += n_rows * loop_active + extra_eof;
            }
            if !aborted && let Some(visits) = stmt_tx.update_case_visits.as_ref() {
                for block in &p.update_case_blocks {
                    if block.ops.start < ls || block.ops.end > le + 1 {
                        continue;
                    }
                    let Some(column) = visits.get(&block.column) else {
                        continue;
                    };
                    // The existing estimate weights this loop by the returned row count.
                    // Apply arm counts only when the recorded evaluations match that count.
                    if column.evaluations == n_rows && let Some(&taken) = column.taken.get(block.arm) {
                        let arm_ops = block.ops.clone()
                            .filter(|&pc| !is_skipped_in_loop(&p.a_op, pc))
                            .count();
                        pre_tail -= (n_rows - taken) * arm_ops;
                    }
                }
            }
            cursor = le + 1;
        }
        for idx in cursor..fk_at {
            if !is_skipped_in_loop(&p.a_op, idx) && p.a_op[idx].opcode != OP_Halt {
                pre_tail += 1;
            }
        }

        if aborted {
            return pre_tail as u64;
        }
        let tail = if n_rows > 0 { 2 + n_cols + 1 } else { 3 };
        return (pre_tail + tail) as u64;
    }
    let per_row = (16 + n_cols as u64).max(18);
    if aborted {
        18 + (n_rows.max(1) as u64) * per_row
    } else if n_rows > 0 {
        19 + (n_rows as u64) * per_row + (n_cols as u64) + 1
    } else {
        23
    }
}

/// A statement that a running statement prepares and steps on the connection
/// (`sqlite3_prepare` + `sqlite3_step`: the statements of OP_SqlExec, of alter.c's
/// checkTypeFunc, of a pragma table): its `sqlite3_stmt` number in trace_v2 events and the
/// start time of its SQLITE_TRACE_PROFILE / xProfile event.
pub(crate) struct NestedTrace {
    id: u64,
    start: Option<std::time::Instant>,
}

/// vdbe.c `OP_Init` of a nested statement ("db->nVdbeExec>1") and sqlite3Step's startTime:
/// the legacy callback gets `sqlite3VdbeExpandSql()` with each line commented out ("-- "),
/// the trace_v2 callback SQLITE_TRACE_STMT with "-- %s".
pub(crate) fn nested_trace_start(ctx: &mut ExecContext<'_>, sql: &str) -> Result<NestedTrace> {
    use crate::execution_context::{catch_infallible_callback_panic, TraceStmtText};
    let id = *ctx.next_handle_id;
    *ctx.next_handle_id += 1;
    if ctx.trace_legacy {
        if let Some(cb) = ctx.trace_hook.as_mut() {
            let z = crate::expand_sql(sql, &[], &std::collections::HashMap::new(), true);
            catch_infallible_callback_panic("trace_hook", || cb(&z))?;
        }
    } else {
        let z = format!("-- {sql}");
        if let Some(cb) = ctx.trace_hook.as_mut() {
            catch_infallible_callback_panic("trace_hook", || cb(&z))?;
        }
        if let Some((mask, cb)) = ctx.trace_v2.as_mut()
            && *mask & crate::TRACE_STMT != 0
        {
            let event = crate::TraceV2Event::Stmt { stmt: id, sql: &z, text: TraceStmtText { sql, expanded: sql } };
            catch_infallible_callback_panic("trace_v2", || cb(event))?;
        }
    }
    let profiled = ctx.trace_xprofile
        || ctx.trace_v2.as_ref().is_some_and(|(mask, _)| mask & crate::TRACE_PROFILE != 0);
    Ok(NestedTrace { id, start: profiled.then(std::time::Instant::now) })
}

/// OP_ResultRow of a nested statement: "if( db->mTrace & SQLITE_TRACE_ROW )
/// db->trace.xV2(SQLITE_TRACE_ROW, db->pTraceArg, p, 0);"
pub(crate) fn nested_trace_row(ctx: &mut ExecContext<'_>, t: &NestedTrace, sql: &str) -> Result<()> {
    use crate::execution_context::{catch_infallible_callback_panic, TraceStmtText};
    if let Some((mask, cb)) = ctx.trace_v2.as_mut()
        && *mask & crate::TRACE_ROW != 0
    {
        let event = crate::TraceV2Event::Row { stmt: t.id, text: TraceStmtText { sql, expanded: sql } };
        catch_infallible_callback_panic("trace_v2", || cb(event))?;
    }
    Ok(())
}

/// The finalize of a nested statement (sqlite3VdbeReset -> invokeProfileCallback):
/// db->xProfile, then SQLITE_TRACE_PROFILE.
pub(crate) fn nested_trace_end(ctx: &mut ExecContext<'_>, t: NestedTrace, sql: &str) -> Result<()> {
    use crate::execution_context::{catch_infallible_callback_panic, TraceStmtText};
    let Some(start) = t.start else { return Ok(()) };
    let nanos = i64::try_from(start.elapsed().as_nanos()).unwrap_or(i64::MAX);
    if let Some(cb) = ctx.profile_hook.as_mut() {
        catch_infallible_callback_panic("profile_hook", || cb(sql, nanos))?;
    }
    if let Some((mask, cb)) = ctx.trace_v2.as_mut()
        && *mask & crate::TRACE_PROFILE != 0
    {
        let event = crate::TraceV2Event::Profile { stmt: t.id, nanos, text: TraceStmtText { sql, expanded: sql } };
        catch_infallible_callback_panic("trace_v2", || cb(event))?;
    }
    Ok(())
}
