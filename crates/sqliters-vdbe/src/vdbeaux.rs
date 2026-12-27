//! VDBE program representation and the program-building half of `vdbeaux.c` (SQLite 3.54.1).
//!
//! This module is the contract between the code generator (`sqliters-codegen`, a port of
//! `build.c` / `select.c` / `expr.c` / …) and the virtual machine (a port of `vdbe.c`):
//!
//! * [`VdbeOp`] / [`P4`] — one instruction, exactly the fields of C's `struct VdbeOp`
//!   (`opcode`, `p1`, `p2`, `p3`, `p4` + `p4type`, `p5`).
//! * [`Vdbe`] — a program under construction (`Vdbe` in `VDBE_INIT_STATE`): the
//!   `sqlite3VdbeAddOp*` family, labels, `sqlite3VdbeChangeP*`, `sqlite3VdbeJumpHere`, …
//! * [`Program`] — the finished program (`sqlite3VdbeMakeReady`): resolved jump targets and the
//!   sizing (`n_mem`, `n_cursor`, `n_var`, …) the machine allocates from.
//! * [`SubProgram`] — a trigger sub-program (`OP_Program` P4).
//! * [`Program::list`] — `sqlite3VdbeList()`: the rows of `EXPLAIN`.
//!
//! Function and field names follow C (in Rust spelling) so that the C source can be read next
//! to this file. Opcode numbers are in [`crate::opcodes`].
//!
//! Differences in placement only (no behavioural difference): C keeps the label table in
//! `Parse` (`Parse.nLabel`, `Parse.aLabel`); here it lives in [`Vdbe`] because the builder must
//! not depend on the code generator's `Parse`.
#![forbid(unsafe_code)]
#![allow(non_upper_case_globals)]

use std::sync::Arc;

use sqliters_types::{VTabScalarFunction, Value};

use crate::opcodes::*;

// ---------------------------------------------------------------------------------------------
// P4 operand kinds
// ---------------------------------------------------------------------------------------------

/// Text encodings (`SQLITE_UTF8` …) as stored in `CollSeq.enc` / `KeyInfo.enc`.
pub const SQLITE_UTF8: u8 = 1;
pub const SQLITE_UTF16LE: u8 = 2;
pub const SQLITE_UTF16BE: u8 = 3;

/// `KeyInfo.aSortFlags[]` bits.
pub const KEYINFO_ORDER_DESC: u8 = 0x01; // DESC sort order
pub const KEYINFO_ORDER_BIGNULL: u8 = 0x02; // NULL is larger than any other value

/// `struct CollSeq`: a collating sequence. The machine finds the comparison function by
/// `name` in the connection's collation registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollSeq {
    /// `zName`
    pub name: String,
    /// `enc`: `SQLITE_UTF8`, `SQLITE_UTF16LE` or `SQLITE_UTF16BE`
    pub enc: u8,
    /// `xCmp` is the application's (`sqlite3_create_collation`), not one of the built-in
    /// comparisons (`binCollFunc`, `nocaseCollatingFunc`, `rtrimCollFunc`): always for a
    /// collation the application defined, and for BINARY / NOCASE / RTRIM once the
    /// application replaced them (createCollation() changes the existing CollSeq's `xCmp`).
    pub app_cmp: bool,
}

/// `struct KeyInfo`: describes the key of an index / sorter / ephemeral table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyInfo {
    /// `enc`
    pub enc: u8,
    /// `nKeyField`: number of key columns
    pub n_key_field: u16,
    /// `nAllField`: total columns, key plus others
    pub n_all_field: u16,
    /// `aSortFlags[]`, one per key field (`KEYINFO_ORDER_*`)
    pub a_sort_flags: Vec<u8>,
    /// `aColl[]`, one per key field; `None` is C's NULL (= BINARY)
    pub a_coll: Vec<Option<Arc<CollSeq>>>,
}

impl KeyInfo {
    /// `sqlite3KeyInfoAlloc(db, N, X)`: `N` key fields, `X` extra fields, everything zeroed.
    pub fn alloc(enc: u8, n: usize, x: usize) -> KeyInfo {
        KeyInfo {
            enc,
            n_key_field: n as u16,
            n_all_field: (n + x) as u16,
            a_sort_flags: vec![0; n + x],
            a_coll: vec![None; n + x],
        }
    }
}

/// `struct FuncDef` as far as a program needs it: identity, flags, and any scalar implementation
/// selected by a virtual table. Ordinary calls use the connection's function registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuncDef {
    /// `nArg`: number of arguments, -1 for any number
    pub n_arg: i16,
    /// `funcFlags`: `SQLITE_FUNC_*`
    pub func_flags: u32,
    /// `zName`
    pub name: String,
    /// `SQLITE_PTR_TO_INT(pUserData)`: the `INLINEFUNC_*` id of in-line functions, the
    /// like/glob/case flags of LIKE-style functions, 0/1/2 of some built-ins; 0 otherwise
    /// (-1 when C stores a real pointer).
    pub user_data: i64,
    /// `xFinalize!=0`: an aggregate (or window) function
    pub x_finalize: bool,
    /// `xValue!=0` (and `xInverse!=0`): usable as a window function
    pub x_value: bool,
    /// The ephemeral implementation returned by the resolved table's `xFindFunction`.
    pub vtab_scalar: Option<VTabScalarFunction>,
}

/// `struct sqlite3_context` as allocated by `sqlite3VdbeAddFunctionCall()` (`P4_FUNCCTX`).
#[derive(Debug, Clone, PartialEq)]
pub struct FuncCtx {
    /// `pFunc`
    pub p_func: Arc<FuncDef>,
    /// `argc`
    pub argc: u16,
    /// `iOp`: address of the instruction this context belongs to
    pub i_op: i32,
}

/// `struct SubrtnSig`: signature of a reusable subroutine materializing the RHS of an IN
/// operator (`P4_SUBRTNSIG` on `OP_BeginSubrtn`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubrtnSig {
    /// `selId`: SELECT-id of the SELECT on the RHS
    pub sel_id: i32,
    /// `bComplete`: fully coded and available for reuse
    pub b_complete: bool,
    /// `zAff`: affinity of the overall IN expression
    pub z_aff: String,
    /// `iTable`: ephemeral table generated by the subroutine
    pub i_table: i32,
    /// `iAddr`: subroutine entry address
    pub i_addr: i32,
    /// `regReturn`: register holding the return address
    pub reg_return: i32,
}

/// What a program needs to know about a table named by a `P4_TABLE` operand
/// (`OP_Insert`, `OP_Delete`, `OP_TypeCheck`, `OP_VCheck`, …). Later code-generator steps
/// extend this as the machine needs more of C's `Table`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct P4Table {
    /// `zName`
    pub name: String,
    /// `aCol==0`: the stand-in `Table` analyze.c builds for `sqlite_stat1` under
    /// SQLITE_ENABLE_PREUPDATE_HOOK (`nCol = 3`, no columns); the post-update hook does not
    /// run for it (vdbe.c OP_Insert: "pTab->aCol==0")
    pub no_cols: bool,
    /// The columns of the `Table` the pre-update functions read (SQLITE_ENABLE_PREUPDATE_HOOK);
    /// `None` when the feature is off.
    pub pre: Option<Arc<sqliters_types::PreUpdateTable>>,
}

/// What a program needs to know about an index named by a `P4_INDEX` operand.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct P4Index {
    /// `zName`
    pub name: String,
    /// `nColumn`: the number of columns in the index, the rowid / PRIMARY KEY ones included
    pub n_column: u16,
}

/// A virtual-table instance named by a `P4_VTAB` operand. `id` identifies the connected
/// instance in the core; `EXPLAIN` prints `vtab:<module_name>` for it (vdbeaux.c:2019;
/// trunk b3b5265).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct P4Vtab {
    pub id: u64,
    pub name: String,
    pub module_name: String,
}

/// Expression tree stored in `P4::Expr` for `OP_CursorHint` (`SQLITE_ENABLE_CURSOR_HINTS`,
/// `wherecode.c:1163`, `vdbeaux.c:1895`).
#[cfg(feature = "cursor-hints")]
#[derive(Debug, Clone, PartialEq)]
pub enum CursorHintExpr {
    /// `TK_STRING` (`%Q`)
    String(String),
    /// `TK_INTEGER` (`%d`)
    Integer(i32),
    /// `TK_NULL` (`NULL`)
    Null,
    /// `TK_REGISTER` (`r[N]`)
    Register(i32),
    /// `TK_COLUMN` (`rowid` if `< 0`, else `cN`)
    Column(i16),
    /// Unary operator (`OP(left)`)
    Unary { op: &'static str, left: Box<CursorHintExpr> },
    /// Binary operator (`OP(left,right)`)
    Binary { op: &'static str, left: Box<CursorHintExpr>, right: Box<CursorHintExpr> },
    /// Any other expression node (`expr`)
    Other,
}

/// The P4 operand of an instruction: `p4type` and the `p4` union of C's `struct VdbeOp`.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum P4 {
    /// `P4_NOTUSED`
    #[default]
    NotUsed,
    /// Child-table identity for the deferred counter. SQLite exposes a NULL P4.
    FkCounterTable {
        db: i32,
        root: u32,
        #[cfg(feature = "x-detailed-fk-errors")]
        detail: Option<Box<str>>,
    },
    /// `P4_STATIC`: a string with static lifetime
    Static(&'static str),
    /// `P4_DYNAMIC` (and `P4_TRANSIENT`, which C copies into a dynamic string): a C string, or
    /// for `OP_Blob` the blob bytes (the length is in P1)
    Dynamic(Vec<u8>),
    /// `P4_COLLSEQ`
    CollSeq(Arc<CollSeq>),
    /// `P4_INT32`
    Int32(i32),
    /// `P4_SUBPROGRAM`
    SubProgram(Arc<SubProgram>),
    /// `P4_TABLE` / `P4_TABLEREF`
    Table(Arc<P4Table>),
    /// `P4_INDEX`
    Index(Arc<P4Index>),
    /// `P4_FUNCDEF`
    FuncDef(Arc<FuncDef>),
    /// `P4_KEYINFO`
    KeyInfo(Arc<KeyInfo>),
    /// `P4_MEM` (boxed to keep `sizeof(P4)` compact for instruction cache density)
    Mem(Box<Value>),
    /// `P4_VTAB`
    Vtab(Arc<P4Vtab>),
    /// `P4_INTARRAY`: the elements (C stores the count in front; here it is the length)
    IntArray(Vec<u32>),
    /// `P4_FUNCCTX`
    FuncCtx(Box<FuncCtx>),
    /// `P4_SUBRTNSIG`
    SubrtnSig(Box<SubrtnSig>),
    /// `P4_EXPR` (`SQLITE_ENABLE_CURSOR_HINTS`)
    #[cfg(feature = "cursor-hints")]
    Expr(Box<CursorHintExpr>),
}

impl P4 {
    /// A dynamic C-string operand (`sqlite3VdbeAddOp4(..., z, 0)` / `P4_DYNAMIC`).
    pub fn dynamic(z: &str) -> P4 {
        P4::Dynamic(z.as_bytes().to_vec())
    }

    /// `pOp->p4type != P4_NOTUSED`
    #[inline]
    pub fn is_used(&self) -> bool {
        !matches!(self, P4::NotUsed | P4::FkCounterTable { .. })
    }
}

/// `struct VdbeOp`: a single instruction of the virtual machine.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct VdbeOp {
    /// What operation to perform (`OP_*` of [`crate::opcodes`])
    pub opcode: u8,
    /// Fifth parameter, an unsigned 16-bit integer
    pub p5: u16,
    /// First operand
    pub p1: i32,
    /// Second parameter (often the jump destination)
    pub p2: i32,
    /// Third parameter
    pub p3: i32,
    /// Fourth parameter
    pub p4: P4,
}

/// `struct VdbeOpList`: the compact form used by [`Vdbe::add_op_list`].
#[derive(Debug, Clone, Copy)]
pub struct VdbeOpList {
    pub opcode: u8,
    pub p1: i8,
    pub p2: i8,
    pub p3: i8,
}

/// `struct SubProgram`: a sub-routine implementing a trigger program.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SubProgram {
    /// `aOp` / `nOp`
    pub a_op: Vec<VdbeOp>,
    /// Side-table of EXPLAIN comments `(addr, comment)` (`SQLITE_ENABLE_EXPLAIN_COMMENTS`),
    /// kept out of `VdbeOp` so `aOp[]` stays compact when comments are disabled.
    pub op_comments: Vec<(u32, Box<str>)>,
    /// `nMem`: number of memory cells required
    pub n_mem: i32,
    /// `nCsr`: number of cursors required
    pub n_csr: i32,
    /// Number of `OP_Once` flags (`aOnce` is allocated at run time by the machine)
    pub n_once: i32,
    /// `token`: id usable to detect recursive invocation of the same trigger
    pub token: u64,
}

impl SubProgram {
    /// A reference to a sub-program that contains the instruction naming it (a recursive
    /// trigger: `Arc` cannot express the cycle). A stub has no instructions and
    /// `n_mem == -1`; `n_csr` is the index of the sub-program in `Program.p_program`, `token`
    /// its token. The machine runs `Program.p_program[n_csr]`.
    pub fn is_stub(&self) -> bool {
        self.a_op.is_empty() && self.n_mem == -1
    }
}

/// `INT32_TO_64(a,b)`: combine two int32 values into an int64, least significant first.
#[inline]
pub fn int32_to_64(a: i32, b: i32) -> i64 {
    (((b as u32 as u64) << 32) | (a as u32 as u64)) as i64
}
/// `LOWER32(x)`
#[inline]
pub fn lower32(x: i64) -> i32 {
    ((x as u64) & 0xffff_ffff) as u32 as i32
}
/// `UPPER32(x)`
#[inline]
pub fn upper32(x: i64) -> i32 {
    ((x as u64) >> 32) as u32 as i32
}

/// `ADDR(X)`: index into the label table of label `X` (labels are negative numbers).
#[inline]
fn addr(x: i32) -> usize {
    (!x) as usize
}

/// Column-name slots (`COLNAME_*`).
pub const COLNAME_NAME: usize = 0;
pub const COLNAME_DECLTYPE: usize = 1;
pub const COLNAME_DATABASE: usize = 2;
pub const COLNAME_TABLE: usize = 3;
pub const COLNAME_COLUMN: usize = 4;
/// Number of `COLNAME_*` slots kept per result column (5 with `SQLITE_ENABLE_COLUMN_METADATA`,
/// 2 without: NAME and DECLTYPE).
#[cfg(feature = "column-metadata")]
pub const COLNAME_N: usize = 5;
#[cfg(not(feature = "column-metadata"))]
pub const COLNAME_N: usize = 2;

/// `VList`: the names of the SQL parameters (`sqlite3VListAdd` / `sqlite3VListNumToName` /
/// `sqlite3VListNameToNum`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VList {
    /// (name, parameter number) in the order the names were added
    pub a: Vec<(String, i32)>,
}

impl VList {
    /// `sqlite3VListAdd(db, pIn, zName, nName, iVal)`
    pub fn add(&mut self, name: &str, i_val: i32) {
        self.a.push((name.to_owned(), i_val));
    }
    /// `sqlite3VListNumToName(pIn, iVal)`
    pub fn num_to_name(&self, i_val: i32) -> Option<&str> {
        self.a.iter().find(|(_, v)| *v == i_val).map(|(n, _)| n.as_str())
    }
    /// `sqlite3VListNameToNum(pIn, zName, nName)`; 0 if there is no such name.
    pub fn name_to_num(&self, name: &str) -> i32 {
        self.a.iter().find(|(n, _)| n == name).map_or(0, |(_, v)| *v)
    }
}

// ---------------------------------------------------------------------------------------------
// Vdbe: a program under construction
// ---------------------------------------------------------------------------------------------

/// Instructions emitted for a direct UPDATE SET CASE result arm.
#[derive(Debug, Clone, PartialEq)]
pub struct UpdateCaseBlock {
    pub column: usize,
    /// THEN arms in source order, followed by the ELSE or implicit NULL arm.
    pub arm: usize,
    pub ops: std::ops::Range<usize>,
}

/// A prepared statement under construction (C's `Vdbe` in `VDBE_INIT_STATE`).
#[derive(Debug, Clone, Default)]
pub struct Vdbe {
    /// `aOp` / `nOp`
    pub a_op: Vec<VdbeOp>,
    /// Side-table of EXPLAIN comments `(addr, comment)` (`SQLITE_ENABLE_EXPLAIN_COMMENTS`).
    /// Empty (`0` heap bytes) unless `explain_comments_enabled()` is true.
    pub op_comments: Vec<(u32, Box<str>)>,
    pub update_case_blocks: Vec<UpdateCaseBlock>,
    /// `Parse.nLabel`: the *negative* of the number of labels issued
    pub n_label: i32,
    /// `Parse.aLabel[]`: address each label resolves to (-1 while unresolved)
    pub a_label: Vec<i32>,
    /// `btreeMask`: bitmask of `db->aDb[]` entries referenced
    pub btree_mask: u32,
    /// `lockMask`: subset of `btree_mask` that requires a lock (shared-cache btrees)
    pub lock_mask: u32,
    /// `pProgram`: all sub-programs used by the VM, most recently linked first
    pub p_program: Vec<Arc<SubProgram>>,
    /// `minWriteFileFormat`
    pub min_write_file_format: u8,
    /// `aColName` (`COLNAME_N` slots per result column) / `nResColumn` / `nResAlloc`
    pub a_col_name: Vec<Option<String>>,
    pub n_res_column: u16,
    pub n_res_alloc: u16,
    /// `prepFlags`
    pub prep_flags: u8,
    /// `changeCntOn`: set by `sqlite3VdbeCountChanges()` for top-level DML.
    pub change_cnt_on: bool,
    #[cfg(feature = "test-diagnostics")]
    pub window_input_sorters: Vec<i32>,
    /// `Parse.nTempReg` / `Parse.nRangeReg` are reset by [`Vdbe::end_coroutine`]; the code
    /// generator reads this flag after the call and clears its pools (C does it through
    /// `v->pParse`).
    pub coroutine_ended: bool,
    /// `nOpAlloc`: the size `growOpArray()` gave the op array (see [`set_op_limit`]).
    pub n_op_alloc: i64,
    /// `pDblStr` (`vdbeInt.h:535`, `SQLITE_ENABLE_NORMALIZE`): double-quoted identifiers
    /// resolved as string literals during compilation.
    pub dblquote_strs: Vec<String>,
    /// `aScan` (`vdbeInt.h:544`, `SQLITE_ENABLE_STMT_SCANSTATUS`): query element scan status
    /// records for `sqlite3_stmt_scanstatus_v2()`.
    #[cfg(feature = "stmt-scanstatus")]
    pub a_scan: Vec<ScanStatus>,
    /// Shared per-opcode runtime `nExec`/`nCycle` counters (`SQLITE_ENABLE_STMT_SCANSTATUS`).
    #[cfg(feature = "stmt-scanstatus")]
    pub scan_counters: Arc<ScanCounters>,
}

/// `struct ScanStatus` (`vdbeInt.h:544-552`, `SQLITE_ENABLE_STMT_SCANSTATUS`): one query
/// element entry managed by `sqlite3_stmt_scanstatus_v2()`.
#[cfg(feature = "stmt-scanstatus")]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScanStatus {
    /// `addrExplain`: Address of OP_Explain (or 0)
    pub addr_explain: i32,
    /// `aAddrRange[6]`: Up to 3 pairs of `(start, end)` instruction ranges (or `(-1, iCsr)`)
    pub a_addr_range: [i32; 6],
    /// `addrLoop`: Address of loop counter
    pub addr_loop: i32,
    /// `addrVisit`: Address of rows visited counter
    pub addr_visit: i32,
    /// `nEst`: Estimated number of output rows (`LogEst`)
    pub n_est: i16,
    /// `zName`: Name of table or index being scanned (`None` = skipped without COMPLEX flag)
    pub z_name: Option<String>,
}

/// Per-instruction runtime `nExec` / `nCycle` counters (`vdbe.h:88-90`,
/// `SQLITE_ENABLE_STMT_SCANSTATUS`). Shared via `Arc` between a prepared `Statement`, its
/// running `Vdbe`, `trace_v2` callbacks, and `bytecode()` virtual table cursors.
#[cfg(feature = "stmt-scanstatus")]
#[derive(Debug)]
pub struct ScanCounters {
    pub n_exec: Vec<std::sync::atomic::AtomicI64>,
    pub n_cycle: Vec<std::sync::atomic::AtomicI64>,
}

#[cfg(feature = "stmt-scanstatus")]
impl PartialEq for ScanCounters {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

/// `SQLITE_SCANSTAT_*` metric IDs (`sqlite.h.in:10945-10954`).
#[cfg(feature = "stmt-scanstatus")]
pub const SQLITE_SCANSTAT_NLOOP: i32 = 0;
#[cfg(feature = "stmt-scanstatus")]
pub const SQLITE_SCANSTAT_NVISIT: i32 = 1;
#[cfg(feature = "stmt-scanstatus")]
pub const SQLITE_SCANSTAT_EST: i32 = 2;
#[cfg(feature = "stmt-scanstatus")]
pub const SQLITE_SCANSTAT_NAME: i32 = 3;
#[cfg(feature = "stmt-scanstatus")]
pub const SQLITE_SCANSTAT_EXPLAIN: i32 = 4;
#[cfg(feature = "stmt-scanstatus")]
pub const SQLITE_SCANSTAT_SELECTID: i32 = 5;
#[cfg(feature = "stmt-scanstatus")]
pub const SQLITE_SCANSTAT_PARENTID: i32 = 6;
#[cfg(feature = "stmt-scanstatus")]
pub const SQLITE_SCANSTAT_NCYCLE: i32 = 7;
/// `SQLITE_SCANSTAT_COMPLEX` (`sqlite.h.in:10988`).
#[cfg(feature = "stmt-scanstatus")]
pub const SQLITE_SCANSTAT_COMPLEX: i32 = 0x0001;

/// Result value returned by `Program::scanstatus_v2` (`vdbeapi.c:2624-2771`).
#[cfg(feature = "stmt-scanstatus")]
#[derive(Debug, Clone, PartialEq)]
pub enum ScanStatusValue {
    Int64(i64),
    Float(f64),
    Text(Option<String>),
    Int32(i32),
}

#[cfg(feature = "stmt-scanstatus")]
impl Default for ScanCounters {
    fn default() -> Self {
        Self::new(0)
    }
}

#[cfg(feature = "stmt-scanstatus")]
impl ScanCounters {
    pub fn new(n_op: usize) -> Self {
        Self {
            n_exec: (0..n_op).map(|_| std::sync::atomic::AtomicI64::new(0)).collect(),
            n_cycle: (0..n_op).map(|_| std::sync::atomic::AtomicI64::new(0)).collect(),
        }
    }

    /// `sqlite3_stmt_scanstatus_reset()` (`vdbeapi.c:2788-2796`).
    pub fn reset(&self) {
        for c in &self.n_exec {
            c.store(0, std::sync::atomic::Ordering::Relaxed);
        }
        for c in &self.n_cycle {
            c.store(0, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn exec_at(&self, addr: i32) -> i64 {
        usize::try_from(addr)
            .ok()
            .and_then(|i| self.n_exec.get(i))
            .map_or(0, |c| c.load(std::sync::atomic::Ordering::Relaxed))
    }

    #[inline]
    pub fn cycle_at(&self, addr: i32) -> i64 {
        usize::try_from(addr)
            .ok()
            .and_then(|i| self.n_cycle.get(i))
            .map_or(0, |c| c.load(std::sync::atomic::Ordering::Relaxed))
    }

    pub fn total_cycles(&self) -> i64 {
        self.n_cycle
            .iter()
            .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
            .fold(0i64, i64::wrapping_add)
    }
}

/// `1024/sizeof(Op)`: the first size of the op array. `sizeof(Op)` is 32 in the reference
/// build (SQLITE_DEBUG adds `zComment` to the 24 bytes of a release build).
const FIRST_OP_ALLOC: i64 = 1024 / 32;

thread_local! {
    /// `db->aLimit[SQLITE_LIMIT_VDBE_OP]` of the statement being prepared, and whether an op
    /// array had to grow past it (C's `sqlite3OomFault()` in `growOpArray()`).
    static OP_LIMIT: std::cell::Cell<(i64, bool)> = const { std::cell::Cell::new((250_000_000, false)) };
    /// `db->aLimit[SQLITE_LIMIT_LENGTH]` of the statement being prepared, and whether a
    /// string longer than that was stored (`sqlite3VdbeMemSetStr()` reports SQLITE_TOOBIG to
    /// the parser).
    static LENGTH_LIMIT: std::cell::Cell<(i64, bool)> = const { std::cell::Cell::new((1_000_000_000, false)) };
}

/// Starts the preparation of a statement under `SQLITE_LIMIT_VDBE_OP` = `limit`.
pub fn set_op_limit(limit: i32) {
    OP_LIMIT.with(|c| c.set((i64::from(limit), false)));
}

/// Starts the preparation of a statement under `SQLITE_LIMIT_LENGTH` = `limit`.
pub fn set_length_limit(limit: i32) {
    LENGTH_LIMIT.with(|c| c.set((i64::from(limit), false)));
}

/// Whether the statement being prepared stored a string above SQLITE_LIMIT_LENGTH.
pub fn take_length_limit_hit() -> bool {
    LENGTH_LIMIT.with(|c| {
        let (limit, hit) = c.get();
        c.set((limit, false));
        hit
    })
}

/// Whether an op array of the statement being prepared outgrew SQLITE_LIMIT_VDBE_OP (C runs
/// out of memory: SQLITE_NOMEM).
pub fn take_op_limit_hit() -> bool {
    OP_LIMIT.with(|c| {
        let (limit, hit) = c.get();
        c.set((limit, false));
        hit
    })
}

impl Vdbe {
    /// `growOpArray(v, nOp)` as `sqlite3VdbeAddOp3()` / `sqlite3VdbeAddOpList()` call it
    /// when the array is full: double it (or allocate the first 1KB), unless the new size
    /// is above SQLITE_LIMIT_VDBE_OP. (The op is added all the same: the statement fails.)
    fn grow_op_array(&mut self, n_op: usize) {
        if self.a_op.len() + n_op <= self.n_op_alloc as usize {
            return;
        }
        let n_new = if self.n_op_alloc > 0 { 2 * self.n_op_alloc } else { FIRST_OP_ALLOC };
        let limit = OP_LIMIT.with(|c| c.get().0);
        if n_new > limit {
            OP_LIMIT.with(|c| c.set((limit, true)));
            return;
        }
        self.n_op_alloc = n_new;
    }

    /// `sqlite3VdbeCreate(pParse)`: a new, empty program. (C adds `OP_Init` here as well; it
    /// is added by the caller, `sqlite3GetVdbe`, to keep this type free of `Parse`.)
    pub fn new() -> Vdbe {
        Vdbe { min_write_file_format: 255, ..Vdbe::default() }
    }

    /// `sqlite3VdbeAddDblquoteStr(db, p, z)` (`vdbeaux.c:79`, `SQLITE_ENABLE_NORMALIZE`):
    /// record a double-quoted identifier that was resolved as a string literal.
    pub fn add_dblquote_str(&mut self, z: &str) {
        self.dblquote_strs.push(z.to_owned());
    }

    /// `sqlite3VdbeScanStatus()` (`vdbeaux.c:1240-1263`, `SQLITE_ENABLE_STMT_SCANSTATUS`).
    #[cfg(feature = "stmt-scanstatus")]
    pub fn scan_status(
        &mut self,
        addr_explain: i32,
        addr_loop: i32,
        addr_visit: i32,
        n_est: i16,
        z_name: Option<&str>,
    ) {
        self.a_scan.push(ScanStatus {
            addr_explain,
            a_addr_range: [0; 6],
            addr_loop,
            addr_visit,
            n_est,
            z_name: z_name.map(str::to_owned),
        });
    }

    /// `sqlite3VdbeScanStatusRange()` (`vdbeaux.c:1272-1297`, `SQLITE_ENABLE_STMT_SCANSTATUS`).
    #[cfg(feature = "stmt-scanstatus")]
    pub fn scan_status_range(&mut self, addr_explain: i32, addr_start: i32, mut addr_end: i32) {
        if addr_end < 0 {
            addr_end = self.current_addr() - 1;
        }
        if let Some(scan) = self.a_scan.iter_mut().rev().find(|s| s.addr_explain == addr_explain) {
            for ii in (0..scan.a_addr_range.len()).step_by(2) {
                if scan.a_addr_range[ii] == 0 {
                    scan.a_addr_range[ii] = addr_start;
                    scan.a_addr_range[ii + 1] = addr_end;
                    break;
                }
            }
        }
    }

    /// `sqlite3VdbeScanStatusCounters()` (`vdbeaux.c:1304-1323`, `SQLITE_ENABLE_STMT_SCANSTATUS`).
    #[cfg(feature = "stmt-scanstatus")]
    pub fn scan_status_counters(&mut self, addr_explain: i32, addr_loop: i32, addr_visit: i32) {
        if let Some(scan) = self.a_scan.iter_mut().rev().find(|s| s.addr_explain == addr_explain) {
            if addr_loop > 0 {
                scan.addr_loop = addr_loop;
            }
            if addr_visit > 0 {
                scan.addr_visit = addr_visit;
            }
        }
    }

    /// `p->nOp`
    #[inline]
    pub fn n_op(&self) -> i32 {
        self.a_op.len() as i32
    }

    /// `sqlite3VdbeAddOp0(p, op)`
    #[inline]
    pub fn add_op0(&mut self, op: u8) -> i32 {
        self.add_op3(op, 0, 0, 0)
    }
    /// `sqlite3VdbeAddOp1(p, op, p1)`
    #[inline]
    pub fn add_op1(&mut self, op: u8, p1: i32) -> i32 {
        self.add_op3(op, p1, 0, 0)
    }
    /// `sqlite3VdbeAddOp2(p, op, p1, p2)`
    #[inline]
    pub fn add_op2(&mut self, op: u8, p1: i32, p2: i32) -> i32 {
        self.add_op3(op, p1, p2, 0)
    }
    /// `sqlite3VdbeAddOp3(p, op, p1, p2, p3)`: append an instruction, return its address.
    pub fn add_op3(&mut self, op: u8, p1: i32, p2: i32, p3: i32) -> i32 {
        self.grow_op_array(1);
        let i = self.a_op.len() as i32;
        self.a_op.push(VdbeOp { opcode: op, p5: 0, p1, p2, p3, p4: P4::NotUsed });
        i
    }
    /// `sqlite3VdbeAddOp4Int(p, op, p1, p2, p3, p4)`
    pub fn add_op4_int(&mut self, op: u8, p1: i32, p2: i32, p3: i32, p4: i32) -> i32 {
        self.grow_op_array(1);
        let i = self.a_op.len() as i32;
        self.a_op.push(VdbeOp { opcode: op, p5: 0, p1, p2, p3, p4: P4::Int32(p4) });
        i
    }
    /// `sqlite3VdbeComment()` (`vdbeaux.c:1693-1706`, `SQLITE_ENABLE_EXPLAIN_COMMENTS`):
    /// attach a comment to the most recently added instruction when explain comments are enabled.
    #[inline]
    pub fn comment(&mut self, msg: impl Into<String>) {
        if sqliters_types::explain_comments_enabled() && !self.a_op.is_empty() {
            let addr = (self.a_op.len() - 1) as u32;
            let text: Box<str> = msg.into().into_boxed_str();
            if let Some(last) = self.op_comments.last_mut()
                && last.0 == addr
            {
                last.1 = text;
            } else {
                self.op_comments.push((addr, text));
            }
        }
    }
    /// `sqlite3VdbeNoopComment()` (`vdbeaux.c:1707-1715`, `SQLITE_ENABLE_EXPLAIN_COMMENTS`):
    /// emit an `OP_Noop` carrying a comment when debug or explain comments are enabled.
    #[inline]
    pub fn noop_comment(&mut self, msg: impl Into<String>) {
        if sqliters_types::explain_comments_enabled() || sqliters_types::debug_enabled() {
            self.add_op0(OP_Noop);
            self.comment(msg);
        }
    }
    /// `sqlite3VdbeAddInt64(p, iDest, iVal)`: load a 64-bit integer into register `iDest`.
    pub fn add_int64(&mut self, i_dest: i32, i_val: i64) -> i32 {
        self.add_op3(OP_Int64, lower32(i_val), i_dest, upper32(i_val))
    }
    /// `sqlite3VdbeAddDouble(p, iDest, rVal)`: load a 64-bit float into register `iDest`.
    pub fn add_double(&mut self, i_dest: i32, r_val: f64) -> i32 {
        let i_val = r_val.to_bits() as i64;
        self.add_op3(OP_Real, lower32(i_val), i_dest, upper32(i_val))
    }
    /// `sqlite3VdbeGoto(p, iDest)`
    pub fn goto(&mut self, i_dest: i32) -> i32 {
        self.add_op3(OP_Goto, 0, i_dest, 0)
    }
    /// `sqlite3VdbeLoadString(p, iDest, zStr)`
    pub fn load_string(&mut self, i_dest: i32, z_str: &str) -> i32 {
        self.add_op4(OP_String8, 0, i_dest, 0, P4::dynamic(z_str))
    }
    /// `sqlite3VdbeAddOp4(p, op, p1, p2, p3, zP4, p4type)`
    pub fn add_op4(&mut self, op: u8, p1: i32, p2: i32, p3: i32, p4: P4) -> i32 {
        let a = self.add_op3(op, p1, p2, p3);
        self.change_p4(a, p4);
        a
    }
    /// `sqlite3VdbeAddFunctionCall(pParse, p1, p2, p3, nArg, pFunc, eCallCtx)`: add an
    /// `OP_Function` or `OP_PureFunc` opcode. `nc_self_ref` is `NC_SelfRef`. The caller does
    /// `sqlite3MayAbort(pParse)` afterwards, as C does inside this function.
    #[allow(clippy::too_many_arguments)]
    pub fn add_function_call(
        &mut self,
        p1: i32,
        p2: i32,
        p3: i32,
        n_arg: i32,
        p_func: Arc<FuncDef>,
        e_call_ctx: i32,
        nc_self_ref: i32,
    ) -> i32 {
        let ctx = FuncCtx { p_func, argc: n_arg as u16, i_op: self.current_addr() };
        let a = self.add_op4(
            if e_call_ctx != 0 { OP_PureFunc } else { OP_Function },
            p1,
            p2,
            p3,
            P4::FuncCtx(Box::new(ctx)),
        );
        self.change_p5((e_call_ctx & nc_self_ref) as u16);
        a
    }
    /// `sqlite3VdbeEndCoroutine(v, regYield)`: insert the end of a co-routine. The caller must
    /// reset `Parse.nTempReg` and `Parse.nRangeReg` (see [`Vdbe::coroutine_ended`]).
    pub fn end_coroutine(&mut self, reg_yield: i32) {
        self.add_op1(OP_EndCoroutine, reg_yield);
        self.coroutine_ended = true;
    }

    /// `sqlite3VdbeMakeLabel(pParse)`: a new symbolic label (a negative number) for an
    /// instruction that has yet to be coded.
    pub fn make_label(&mut self) -> i32 {
        self.n_label -= 1;
        self.n_label
    }
    /// `sqlite3VdbeResolveLabel(v, x)`: resolve label `x` to the address of the next
    /// instruction to be inserted.
    pub fn resolve_label(&mut self, x: i32) {
        let j = addr(x);
        debug_assert!((j as i32) < -self.n_label);
        if self.a_label.len() <= j {
            // resizeResolveLabel()
            let n_new_size = (25 - self.n_label) as usize;
            self.a_label.resize(n_new_size, -1);
        }
        self.a_label[j] = self.a_op.len() as i32;
    }
    /// `sqlite3VdbeRunOnlyOnce(p)`
    pub fn run_only_once(&mut self) {
        self.add_op2(OP_Expire, 1, 1);
    }
    /// `sqlite3VdbeReusable(p)`
    pub fn reusable(&mut self) {
        for i in 1..self.a_op.len() {
            if self.a_op[i].opcode == OP_Expire {
                self.a_op[1].opcode = OP_Noop;
                break;
            }
        }
    }

    /// `resolveP2Values(p, &nMaxVtabArgs)`: resolve label P2 values to addresses, compute the
    /// maximum number of xUpdate/xFilter arguments and the `readOnly` / `bIsReader` flags.
    /// Returns `(read_only, b_is_reader)`.
    fn resolve_p2_values(&mut self, p_max_vtab_args: &mut i32) -> (bool, bool) {
        let mut n_max_vtab_args = *p_max_vtab_args;
        let mut read_only = true;
        let mut b_is_reader = false;
        debug_assert!(self.a_op[0].opcode == OP_Init);
        let mut i = self.a_op.len() - 1;
        loop {
            let opcode = self.a_op[i].opcode;
            if opcode <= SQLITE_MX_JUMP_OPCODE {
                let mut dflt = false;
                match opcode {
                    OP_Transaction => {
                        if self.a_op[i].p2 != 0 {
                            read_only = false;
                        }
                        b_is_reader = true;
                    }
                    OP_AutoCommit | OP_Savepoint => {
                        b_is_reader = true;
                    }
                    OP_Checkpoint | OP_Vacuum | OP_JournalMode => {
                        read_only = false;
                        b_is_reader = true;
                    }
                    OP_Init => break,
                    OP_VUpdate => {
                        if self.a_op[i].p2 > n_max_vtab_args {
                            n_max_vtab_args = self.a_op[i].p2;
                        }
                    }
                    OP_VFilter => {
                        // The instruction immediately prior to VFilter is an OP_Integer that
                        // sets the "argc" value for the VFilter.
                        debug_assert!(i >= 3 && self.a_op[i - 1].opcode == OP_Integer);
                        let n = self.a_op[i - 1].p1;
                        if n > n_max_vtab_args {
                            n_max_vtab_args = n;
                        }
                        dflt = true;
                    }
                    _ => dflt = true,
                }
                if dflt && self.a_op[i].p2 < 0 {
                    debug_assert!(OPCODE_PROPERTY[opcode as usize] & OPFLG_JUMP != 0);
                    self.a_op[i].p2 = self.a_label[addr(self.a_op[i].p2)];
                }
            }
            debug_assert!(i > 0);
            i -= 1;
        }
        self.a_label = Vec::new();
        self.n_label = 0;
        *p_max_vtab_args = n_max_vtab_args;
        (read_only, b_is_reader)
    }

    /// `sqlite3VdbeCurrentAddr(p)`: the address of the next instruction to be inserted.
    #[inline]
    pub fn current_addr(&self) -> i32 {
        self.a_op.len() as i32
    }

    /// `sqlite3VdbeTakeOpArray(p, &nOp, &nMaxArg)`: resolve the labels and hand the opcode
    /// array over (used to build a [`SubProgram`]).
    pub fn take_op_array(&mut self, pn_max_arg: &mut i32) -> Vec<VdbeOp> {
        debug_assert!(self.btree_mask == 0);
        self.resolve_p2_values(pn_max_arg);
        std::mem::take(&mut self.a_op)
    }

    /// `sqlite3VdbeAddOpList(p, nOp, aOp, iLineno)`: add a whole list of operations; non-zero
    /// P2 arguments of jump instructions are made relative to the first operation inserted.
    /// Returns the address of the first instruction added.
    pub fn add_op_list(&mut self, a_op: &[VdbeOpList]) -> i32 {
        self.grow_op_array(a_op.len());
        let base = self.a_op.len() as i32;
        for o in a_op {
            let mut p2 = o.p2 as i32;
            if OPCODE_PROPERTY[o.opcode as usize] & OPFLG_JUMP != 0 && o.p2 > 0 {
                p2 += base;
            }
            self.a_op.push(VdbeOp {
                opcode: o.opcode,
                p5: 0,
                p1: o.p1 as i32,
                p2,
                p3: o.p3 as i32,
                p4: P4::NotUsed,
            });
        }
        base
    }

    /// `sqlite3VdbeChangeOpcode(p, addr, iNewOpcode)`
    pub fn change_opcode(&mut self, addr: i32, i_new_opcode: u8) {
        self.a_op[addr as usize].opcode = i_new_opcode;
    }
    /// `sqlite3VdbeChangeP1(p, addr, val)`
    pub fn change_p1(&mut self, addr: i32, val: i32) {
        self.a_op[addr as usize].p1 = val;
    }
    /// `sqlite3VdbeChangeP2(p, addr, val)`
    pub fn change_p2(&mut self, addr: i32, val: i32) {
        self.a_op[addr as usize].p2 = val;
    }
    /// `sqlite3VdbeChangeP3(p, addr, val)`
    pub fn change_p3(&mut self, addr: i32, val: i32) {
        self.a_op[addr as usize].p3 = val;
    }
    /// `sqlite3VdbeChangeP5(p, p5)`: set P5 of the most recently added instruction.
    pub fn change_p5(&mut self, p5: u16) {
        if let Some(op) = self.a_op.last_mut() {
            op.p5 = p5;
        }
    }
    /// `sqlite3VdbeTypeofColumn(p, iDest)`: if the previous opcode is an `OP_Column` that
    /// delivers results into register `iDest`, add the `OPFLAG_TYPEOFARG` flag to it.
    pub fn typeof_column(&mut self, i_dest: i32, opflag_typeofarg: u16) {
        if let Some(op) = self.a_op.last_mut()
            && op.p3 == i_dest
            && op.opcode == OP_Column
        {
            op.p5 |= opflag_typeofarg;
        }
    }
    /// `sqlite3VdbeJumpHere(p, addr)`: make the P2 operand of instruction `addr` point to the
    /// next instruction to be coded.
    pub fn jump_here(&mut self, addr: i32) {
        let n = self.a_op.len() as i32;
        self.change_p2(addr, n);
    }
    /// `sqlite3VdbeJumpHereOrPopInst(p, addr)`: like `jump_here`, but if the jump is the
    /// previous instruction (and thus a no-op) remove it instead.
    pub fn jump_here_or_pop_inst(&mut self, addr: i32) {
        if addr == self.a_op.len() as i32 - 1 {
            self.a_op.pop();
        } else {
            let n = self.a_op.len() as i32;
            self.change_p2(addr, n);
        }
    }
    /// `sqlite3VdbeLinkSubProgram(pVdbe, p)`
    pub fn link_sub_program(&mut self, p: Arc<SubProgram>) {
        self.p_program.insert(0, p);
    }
    /// `sqlite3VdbeHasSubProgram(pVdbe)`
    pub fn has_sub_program(&self) -> bool {
        !self.p_program.is_empty()
    }
    /// `sqlite3VdbeChangeToNoop(p, addr)`: change the opcode at `addr` into `OP_Noop`.
    pub fn change_to_noop(&mut self, addr: i32) -> bool {
        let op = &mut self.a_op[addr as usize];
        op.p4 = P4::NotUsed;
        op.opcode = OP_Noop;
        true
    }
    /// `sqlite3VdbeDeletePriorOpcode(p, op)`: if the last opcode is `op`, turn it into a
    /// no-op. Returns true iff an opcode was removed.
    pub fn delete_prior_opcode(&mut self, op: u8) -> bool {
        match self.a_op.last() {
            Some(last) if last.opcode == op => {
                let a = self.a_op.len() as i32 - 1;
                self.change_to_noop(a)
            }
            _ => false,
        }
    }
    /// `sqlite3VdbeChangeP4(p, addr, zP4, n)`: set the P4 operand of instruction `addr`
    /// (`addr < 0`: the most recently inserted instruction).
    pub fn change_p4(&mut self, addr: i32, p4: P4) {
        let a = if addr < 0 { self.a_op.len() - 1 } else { addr as usize };
        self.a_op[a].p4 = p4;
    }
    /// `sqlite3VdbeAppendP4(p, pP4, n)`: set P4 of the most recently coded instruction, which
    /// must not have one yet.
    pub fn append_p4(&mut self, p4: P4) {
        let op = self.a_op.last_mut().expect("append_p4 on empty program");
        debug_assert!(!op.p4.is_used());
        op.p4 = p4;
    }
    /// `sqlite3VdbeGetOp(p, addr)`
    #[inline]
    pub fn get_op(&self, addr: i32) -> &VdbeOp {
        &self.a_op[addr as usize]
    }
    /// `sqlite3VdbeGetOp(p, addr)`, mutable
    #[inline]
    pub fn get_op_mut(&mut self, addr: i32) -> &mut VdbeOp {
        &mut self.a_op[addr as usize]
    }
    /// `sqlite3VdbeGetLastOp(p)`
    #[inline]
    pub fn get_last_op(&self) -> &VdbeOp {
        self.a_op.last().expect("get_last_op on empty program")
    }
    /// `sqlite3VdbeGetLastOp(p)`, mutable
    #[inline]
    pub fn get_last_op_mut(&mut self) -> &mut VdbeOp {
        self.a_op.last_mut().expect("get_last_op on empty program")
    }

    /// `sqlite3VdbeUsesBtree(p, i)`: declare that the btree of `db->aDb[i]` is used.
    /// `sharable` is `sqlite3BtreeSharable(db->aDb[i].pBt)`.
    pub fn uses_btree(&mut self, i: i32, sharable: bool) {
        self.btree_mask |= 1u32 << i;
        if i != 1 && sharable {
            self.lock_mask |= 1u32 << i;
        }
    }

    /// `sqlite3VdbeSetNumCols(p, nResColumn)`
    pub fn set_num_cols(&mut self, n_res_column: i32) {
        self.n_res_column = n_res_column as u16;
        self.n_res_alloc = n_res_column as u16;
        self.a_col_name = vec![None; n_res_column as usize * COLNAME_N];
    }
    /// `sqlite3VdbeSetColName(p, idx, var, zName, xDel)`
    pub fn set_col_name(&mut self, idx: i32, var: usize, z_name: Option<&str>) {
        debug_assert!(var < COLNAME_N);
        let n = self.n_res_alloc as usize;
        if (idx as usize) < n {
            // sqlite3VdbeMemSetText(): a name longer than SQLITE_LIMIT_LENGTH is a NULL, and
            // SQLITE_TOOBIG for the statement
            let z_name = z_name.filter(|z| {
                let (limit, _) = LENGTH_LIMIT.with(std::cell::Cell::get);
                let fits = z.len() as i64 <= limit;
                if !fits {
                    LENGTH_LIMIT.with(|c| c.set((limit, true)));
                }
                fits
            });
            self.a_col_name[idx as usize + var * n] = z_name.map(str::to_owned);
        }
    }

    /// `sqlite3VdbeReprepareOnBind(v, iVar, bSmallint)` (vdbeaux.c): record in `var_rep` (C's
    /// `Parse.aVarRep[]`) the `VAR_REPREP_*` flags of parameter `iVar`.
    ///
    /// `bSmallint == 0`: reprepare on any change of the binding; `1`: reprepare when the
    /// binding changes between small integer (0 or 1) and anything else; `2`: as `1`, relative
    /// to the value at the time of this prepare (`VAR_REPREP_WAS01`).
    pub fn reprepare_on_bind(var_rep: &mut Vec<u8>, i_var: i32, b_smallint: i32) {
        debug_assert!(i_var > 0);
        debug_assert!((0..=2).contains(&b_smallint));
        let i = (i_var - 1) as usize;
        if var_rep.len() <= i {
            var_rep.resize(i + 1, 0);
        }
        let m = var_rep[i];
        var_rep[i] = if b_smallint == 0 {
            VAR_REPREP_ANY
        } else if m == 0 {
            VAR_REPREP_SMALL | if b_smallint == 2 { VAR_REPREP_WAS01 } else { 0 }
        } else {
            m
        };
    }

    /// `sqlite3VdbeMakeReady(p, pParse)`: finish the program. `sizing` carries the `Parse`
    /// fields the function reads.
    pub fn make_ready(mut self, sizing: MakeReady) -> Program {
        debug_assert!(!self.a_op.is_empty());
        let n_var = sizing.n_var;
        let mut n_mem = sizing.n_mem;
        let n_cursor = sizing.n_tab;
        let mut n_arg = sizing.n_max_arg;
        // Each cursor uses a memory cell. The first cursor (cursor 0) can use aMem[0] which is
        // not otherwise used by the VDBE program. Space at the end of aMem[] is for cursors 1
        // and greater.
        n_mem += n_cursor;
        if n_cursor == 0 && n_mem > 0 {
            n_mem += 1; // Space for aMem[0] even if not used
        }
        let (read_only, b_is_reader) = self.resolve_p2_values(&mut n_arg);
        // "p->usesStmtJournal = (u8)(pParse->isMultiWrite &&
        //    (pParse->mayAbort || OptimizationDisabled(db,SQLITE_OmitStmtJrnl)));"
        let uses_stmt_journal = sizing.is_multi_write && (sizing.may_abort || sizing.omit_stmt_jrnl_disabled);
        let mut n_res_column = self.n_res_column;
        if sizing.explain != 0 {
            if n_mem < 10 {
                n_mem = 10;
            }
            n_res_column = 12 - 4 * sizing.explain as u16;
        }
        self.a_op.shrink_to_fit();
        #[cfg(feature = "stmt-scanstatus")]
        let scan_counters = Arc::new(ScanCounters::new(self.a_op.len()));
        Program {
            a_op: self.a_op,
            op_comments: self.op_comments,
            update_case_blocks: self.update_case_blocks,
            n_mem,
            n_cursor,
            n_var,
            n_arg,
            p_vlist: sizing.p_vlist,
            read_only,
            b_is_reader,
            uses_stmt_journal,
            explain: sizing.explain,
            n_res_column,
            a_col_name: self.a_col_name,
            n_res_alloc: self.n_res_alloc,
            btree_mask: self.btree_mask,
            lock_mask: self.lock_mask,
            p_program: self.p_program,
            min_write_file_format: self.min_write_file_format,
            // sqlite3VdbeMakeReady(): the flags are kept only for SAVESQL statements
            var_rep: if self.prep_flags & SQLITE_PREPARE_SAVESQL != 0 {
                sizing.var_rep.into_iter().take(n_var.max(0) as usize).collect()
            } else {
                Vec::new()
            },
            prep_flags: self.prep_flags,
            change_cnt_on: self.change_cnt_on,
            dblquote_strs: self.dblquote_strs,
            #[cfg(feature = "stmt-scanstatus")]
            a_scan: self.a_scan,
            #[cfg(feature = "stmt-scanstatus")]
            scan_counters,
            #[cfg(feature = "test-diagnostics")]
            window_input_sorters: self.window_input_sorters,
        }
    }
}

/// The `Parse` fields `sqlite3VdbeMakeReady()` reads.
#[derive(Debug, Clone, Default)]
pub struct MakeReady {
    /// `pParse->nVar`: number of SQL parameters
    pub n_var: i32,
    /// `pParse->nMem`: number of memory cells used so far
    pub n_mem: i32,
    /// `pParse->nTab`: number of cursors allocated
    pub n_tab: i32,
    /// `pParse->nMaxArg`: max number of args to xUpdate / xFilter
    pub n_max_arg: i32,
    /// `pParse->isMultiWrite`
    pub is_multi_write: bool,
    /// `pParse->mayAbort`
    pub may_abort: bool,
    /// `OptimizationDisabled(db, SQLITE_OmitStmtJrnl)` (trunk ad110ce)
    pub omit_stmt_jrnl_disabled: bool,
    /// `pParse->explain`: 0 normal, 1 EXPLAIN, 2 EXPLAIN QUERY PLAN
    pub explain: u8,
    /// `pParse->pVList`: names of the parameters
    pub p_vlist: VList,
    /// `pParse->aVarRep[]`: the `VAR_REPREP_*` flags of the parameters
    pub var_rep: Vec<u8>,
}

/// `SQLITE_PREPARE_SAVESQL` (sqlite3.h) as a bit of `Vdbe.prepFlags`.
const SQLITE_PREPARE_SAVESQL: u8 = 0x80;

/// Bits of `Mem.uTemp` for the parameters in `Vdbe.aVar[]` (vdbeInt.h `VAR_REPREP_*`): whether
/// a new binding of the parameter makes the statement be reprepared. Zero: never.
pub const VAR_REPREP_ANY: u8 = 0x01;
/// Reprepare on change to/from integer 0 or 1.
pub const VAR_REPREP_SMALL: u8 = 0x02;
/// Was integer 0 or 1 when last prepared.
pub const VAR_REPREP_WAS01: u8 = 0x04;

// ---------------------------------------------------------------------------------------------
// Program: a finished program
// ---------------------------------------------------------------------------------------------

/// A finished program (C's `Vdbe` after `sqlite3VdbeMakeReady()`): what the machine executes
/// and what `EXPLAIN` lists.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Program {
    /// `aOp` / `nOp`: the instructions; all jump targets are addresses
    pub a_op: Vec<VdbeOp>,
    /// Side-table of EXPLAIN comments `(addr, comment)` (`SQLITE_ENABLE_EXPLAIN_COMMENTS`).
    pub op_comments: Vec<(u32, Box<str>)>,
    pub update_case_blocks: Vec<UpdateCaseBlock>,
    /// `nMem`: number of memory cells to allocate (`aMem[0..n_mem]`; cursors 1.. use the cells
    /// at the end, see `allocateCursor()`)
    pub n_mem: i32,
    /// `nCursor`: number of cursor slots (`apCsr[]`)
    pub n_cursor: i32,
    /// `nVar`: number of SQL parameters (`aVar[]`)
    pub n_var: i32,
    /// Size of `apArg[]`: max number of arguments to xFilter / xUpdate
    pub n_arg: i32,
    /// `pVList`: names of the parameters
    pub p_vlist: VList,
    /// `readOnly`: true for statements that do not write
    pub read_only: bool,
    /// `bIsReader`: true for statements that read
    pub b_is_reader: bool,
    /// `changeCntOn`: publish `nChange` when a reader halts, including EXPLAIN DML.
    pub change_cnt_on: bool,
    /// Sorters for ORDER BY clauses generated as input to a window stage.
    #[cfg(feature = "test-diagnostics")]
    pub window_input_sorters: Vec<i32>,
    /// `usesStmtJournal`
    pub uses_stmt_journal: bool,
    /// `explain`: 0 normal, 1 EXPLAIN, 2 EXPLAIN QUERY PLAN
    pub explain: u8,
    /// `nResColumn`: number of columns in one row of the result set
    pub n_res_column: u16,
    /// `aColName`: `COLNAME_N * n_res_alloc` names, slot `idx + var*n_res_alloc`
    pub a_col_name: Vec<Option<String>>,
    /// `nResAlloc`
    pub n_res_alloc: u16,
    /// `btreeMask`
    pub btree_mask: u32,
    /// `lockMask`
    pub lock_mask: u32,
    /// `pProgram`: all sub-programs, most recently linked first
    pub p_program: Vec<Arc<SubProgram>>,
    /// `minWriteFileFormat`
    pub min_write_file_format: u8,
    /// `Mem.uTemp` of each `aVar[]` entry (`VAR_REPREP_*`); empty unless SAVESQL
    pub var_rep: Vec<u8>,
    /// `prepFlags`
    pub prep_flags: u8,
    /// `pDblStr` (`vdbeInt.h:535`, `SQLITE_ENABLE_NORMALIZE`): double-quoted identifiers
    /// resolved as string literals during compilation.
    pub dblquote_strs: Vec<String>,
    /// `aScan` (`vdbeInt.h:544`, `SQLITE_ENABLE_STMT_SCANSTATUS`): query element scan status
    /// records for `sqlite3_stmt_scanstatus_v2()`.
    #[cfg(feature = "stmt-scanstatus")]
    pub a_scan: Vec<ScanStatus>,
    /// Shared per-opcode runtime `nExec`/`nCycle` counters (`SQLITE_ENABLE_STMT_SCANSTATUS`).
    #[cfg(feature = "stmt-scanstatus")]
    pub scan_counters: Arc<ScanCounters>,
}

/// Names of the result columns of `EXPLAIN` (`sqlite3VdbeSetColName` calls in
/// `sqlite3Prepare`: `azColName[]`, first 8) and of `EXPLAIN QUERY PLAN` (last 4).
pub const EXPLAIN_COLUMN_NAMES: [&str; 12] = [
    "addr", "opcode", "p1", "p2", "p3", "p4", "p5", "comment", "id", "parent", "notused", "detail",
];

impl Program {
    /// `sqlite3_stmt_scanstatus_v2()` (`vdbeapi.c:2624-2771`, `SQLITE_ENABLE_STMT_SCANSTATUS`).
    #[cfg(feature = "stmt-scanstatus")]
    pub fn scanstatus_v2(&self, i_scan: i32, op: i32, flags: i32) -> Option<ScanStatusValue> {
        if i_scan < 0 {
            return if op == SQLITE_SCANSTAT_NCYCLE {
                Some(ScanStatusValue::Int64(self.scan_counters.total_cycles()))
            } else {
                None
            };
        }
        let idx = if (flags & SQLITE_SCANSTAT_COMPLEX) != 0 {
            usize::try_from(i_scan).ok()?
        } else {
            let mut rem = i_scan;
            let mut found = None;
            for (i, scan) in self.a_scan.iter().enumerate() {
                if scan.z_name.is_some() {
                    rem -= 1;
                    if rem < 0 {
                        found = Some(i);
                        break;
                    }
                }
            }
            found?
        };
        let p_scan = self.a_scan.get(idx)?;
        match op {
            SQLITE_SCANSTAT_NLOOP => {
                let v = if p_scan.addr_loop > 0 {
                    self.scan_counters.exec_at(p_scan.addr_loop)
                } else {
                    -1
                };
                Some(ScanStatusValue::Int64(v))
            }
            SQLITE_SCANSTAT_NVISIT => {
                let v = if p_scan.addr_visit > 0 {
                    self.scan_counters.exec_at(p_scan.addr_visit)
                } else {
                    -1
                };
                Some(ScanStatusValue::Int64(v))
            }
            SQLITE_SCANSTAT_EST => {
                let mut r = 1.0_f64;
                let mut x = p_scan.n_est;
                while x < 100 {
                    x += 10;
                    r *= 0.5;
                }
                let mut n = (x % 10) as u64;
                let q = x / 10;
                if n >= 5 {
                    n -= 2;
                } else if n >= 1 {
                    n -= 1;
                }
                let iv = if q > 60 {
                    i64::MAX as u64
                } else if q >= 3 {
                    (n + 8) << (q - 3)
                } else {
                    (n + 8) >> (3 - q)
                };
                Some(ScanStatusValue::Float(r * (iv as f64)))
            }
            SQLITE_SCANSTAT_NAME => Some(ScanStatusValue::Text(p_scan.z_name.clone())),
            SQLITE_SCANSTAT_EXPLAIN => {
                let txt = if p_scan.addr_explain != 0 {
                    self.a_op
                        .get(p_scan.addr_explain as usize)
                        .and_then(|op| match &op.p4 {
                            P4::Dynamic(b) => Some(String::from_utf8_lossy(b).into_owned()),
                            P4::Static(s) => Some((*s).to_owned()),
                            _ => None,
                        })
                } else {
                    None
                };
                Some(ScanStatusValue::Text(txt))
            }
            SQLITE_SCANSTAT_SELECTID => {
                let id = if p_scan.addr_explain != 0 {
                    self.a_op
                        .get(p_scan.addr_explain as usize)
                        .map_or(-1, |op| op.p1)
                } else {
                    -1
                };
                Some(ScanStatusValue::Int32(id))
            }
            SQLITE_SCANSTAT_PARENTID => {
                let pid = if p_scan.addr_explain != 0 {
                    self.a_op
                        .get(p_scan.addr_explain as usize)
                        .map_or(-1, |op| op.p2)
                } else {
                    -1
                };
                Some(ScanStatusValue::Int32(pid))
            }
            SQLITE_SCANSTAT_NCYCLE => {
                let res = if p_scan.a_addr_range[0] == 0 {
                    -1
                } else {
                    let mut sum = 0i64;
                    for ii in (0..p_scan.a_addr_range.len()).step_by(2) {
                        let i_ins = p_scan.a_addr_range[ii];
                        let i_end = p_scan.a_addr_range[ii + 1];
                        if i_ins == 0 {
                            break;
                        }
                        if i_ins > 0 {
                            let start = i_ins as usize;
                            let end = (i_end as usize).min(self.a_op.len().saturating_sub(1));
                            if start <= end {
                                for addr in start..=end {
                                    sum = sum.wrapping_add(self.scan_counters.cycle_at(addr as i32));
                                }
                            }
                        } else {
                            for (i_op, p_op) in self.a_op.iter().enumerate() {
                                if p_op.p1 != i_end {
                                    continue;
                                }
                                if (OPCODE_PROPERTY[p_op.opcode as usize] & OPFLG_NCYCLE) == 0 {
                                    continue;
                                }
                                sum = sum.wrapping_add(self.scan_counters.cycle_at(i_op as i32));
                            }
                        }
                    }
                    sum
                };
                Some(ScanStatusValue::Int64(res))
            }
            _ => None,
        }
    }

    /// `sqlite3_stmt_scanstatus_reset()` (`vdbeapi.c:2788-2796`).
    #[cfg(feature = "stmt-scanstatus")]
    pub fn scanstatus_reset(&self) {
        self.scan_counters.reset();
    }

    /// The bytes of `aOp[]` (the real capacity of the operation vector).
    pub fn memory_used(&self) -> usize {
        self.a_op.capacity() * std::mem::size_of::<VdbeOp>()
    }

    /// The tables (database, root page) this program or one of its sub-programs opens a write
    /// cursor on: each `OP_OpenWrite` whose root is not a register (`vdbeProgramOpensWriter`).
    /// Empty for a read-only program (`p->readOnly`).
    pub fn open_write_roots(&self) -> Vec<(usize, u32)> {
        if self.read_only {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut scan = |ops: &[VdbeOp]| {
            for op in ops {
                if op.opcode == crate::opcodes::OP_OpenWrite && op.p5 & 0x10 == 0 {
                    let r = (op.p3 as usize, op.p2 as u32);
                    if !out.contains(&r) {
                        out.push(r);
                    }
                }
            }
        };
        scan(&self.a_op);
        for sub in &self.p_program {
            scan(&sub.a_op);
        }
        out
    }


    /// The program opens a virtual-table cursor (`OP_VOpen`).
    pub fn uses_vtab(&self) -> bool {
        self.a_op.iter().any(|op| matches!(op.opcode, crate::opcodes::OP_VOpen | crate::opcodes::OP_VCheck))
    }

    /// The program reaches the connection beyond its b-trees: virtual-table methods (which can
    /// run SQL of their own), `sqlite3Checkpoint` (OP_Checkpoint) or attach.c's functions.
    pub fn needs_connection(&self) -> bool {
        self.uses_vtab()
            || self.a_op.iter().any(|op| {
                matches!(op.opcode, crate::opcodes::OP_Checkpoint | crate::opcodes::OP_Vacuum)
                    || (op.opcode == crate::opcodes::OP_JournalMode && op.p3 != -1)
                    || matches!(&op.p4, P4::FuncCtx(c)
                        if matches!(c.p_func.user_data, crate::attach_c::ATTACH_FUNC | crate::attach_c::DETACH_FUNC)
                            || c.p_func.name.eq_ignore_ascii_case("rtreecheck"))
            })
    }

    /// `sqlite3VdbeList(p)` run to completion: one row per instruction. With `explain==1` the
    /// rows are `addr, opcode, p1, p2, p3, p4, p5, comment` — first the main program, then each
    /// trigger sub-program in the order its `OP_Program` is first met; with `explain==2` the
    /// rows are `id, parent, notused, detail` of the `OP_Explain` instructions.
    ///
    /// `explain` selects the mode independently of [`Program::explain`] so that a program can be
    /// listed by tools.
    pub fn list(&self, explain: u8) -> Vec<Vec<Value>> {
        self.list_with_trigger_eqp(explain, false)
    }

    /// [`Self::list`] honoring `SQLITE_DBCONFIG_TRIGGER_EQP` (`vdbeaux.c:2493`:
    /// `bListSubprogs = (p->explain==1 || (db->flags & SQLITE_TriggerEQP)!=0)`).
    pub fn list_with_trigger_eqp(&self, explain: u8, trigger_eqp: bool) -> Vec<Vec<Value>> {
        let mut rows = Vec::new();
        for (i, op, z_comment) in self.list_ops_with_comments(explain, trigger_eqp) {
            // C returns the P4 column as TEXT. The core's TEXT value is a `String`, so a P4
            // text that is not valid UTF-8 (only the bytes of a blob literal, `OP_Blob`, can be)
            // is handed out as a BLOB holding the exact bytes: the shells print the same bytes
            // for it as C does, but `typeof()` / the API column type of that one cell is BLOB
            // where C says TEXT. `list_ops` + `sqlite3_vdbe_display_p4_bytes` give the bytes
            // without that detour.
            let p4v = match sqlite3_vdbe_display_p4_bytes(&op) {
                Some(b) => match String::from_utf8(b) {
                    Ok(s) => Value::Text(s),
                    Err(e) => Value::Blob(e.into_bytes()),
                },
                None => Value::Null,
            };
            if explain == 2 {
                rows.push(vec![
                    Value::Integer(op.p1 as i64),
                    Value::Integer(op.p2 as i64),
                    Value::Integer(op.p3 as i64),
                    p4v,
                ]);
            } else {
                let comment_val = if sqliters_types::explain_comments_enabled() {
                    let p4_str = match &p4v {
                        Value::Text(s) => s.as_str(),
                        _ => "",
                    };
                    match sqlite3_vdbe_display_comment(&op, p4_str, z_comment.as_deref()) {
                        Some(c) => Value::Text(c),
                        None => Value::Null,
                    }
                } else {
                    Value::Null
                };
                rows.push(vec![
                    Value::Integer(i as i64),
                    Value::Text(OPCODE_NAME[op.opcode as usize].to_owned()),
                    Value::Integer(op.p1 as i64),
                    Value::Integer(op.p2 as i64),
                    Value::Integer(op.p3 as i64),
                    p4v,
                    Value::Integer(op.p5 as i64),
                    comment_val,
                ]);
            }
        }
        rows
    }

    /// `sqlite3VdbeNextOpcode()` run to completion: the instructions `sqlite3VdbeList` visits,
    /// in order, each with the address it is listed under (`*piAddr`: the index within its own
    /// program; main program first, then the sub-programs).
    pub fn list_ops(&self, explain: u8) -> Vec<(usize, VdbeOp)> {
        self.list_ops_with_trigger_eqp(explain, false)
    }

    /// [`Self::list_ops`] honoring `SQLITE_DBCONFIG_TRIGGER_EQP` (`vdbeaux.c:2493`).
    pub fn list_ops_with_trigger_eqp(&self, explain: u8, trigger_eqp: bool) -> Vec<(usize, VdbeOp)> {
        self.list_ops_with_comments(explain, trigger_eqp)
            .into_iter()
            .map(|(i, op, _)| (i, op))
            .collect()
    }

    fn list_ops_with_comments(
        &self,
        explain: u8,
        trigger_eqp: bool,
    ) -> Vec<(usize, VdbeOp, Option<String>)> {
        let mut rows = Vec::new();
        // vdbeaux.c:2493: bListSubprogs = (p->explain==1 || (db->flags & SQLITE_TriggerEQP)!=0)
        let b_list_subprogs = explain == 1 || trigger_eqp;
        let mut ap_sub: Vec<Arc<SubProgram>> = Vec::new();
        let mut n_row = self.a_op.len();
        let mut i_pc = 0usize;
        loop {
            // sqlite3VdbeNextOpcode()
            let mut found: Option<(usize, VdbeOp, Option<String>)> = None;
            loop {
                let mut i = i_pc;
                i_pc += 1;
                if i >= n_row {
                    break;
                }
                let (op, z_comment): (VdbeOp, Option<String>) = if i < self.a_op.len() {
                    // The rowid is small enough that we are still in the main program.
                    (
                        self.a_op[i].clone(),
                        lookup_op_comment(&self.op_comments, i).map(str::to_owned),
                    )
                } else {
                    // We are currently listing subprograms. Figure out which one and pick up
                    // the appropriate opcode.
                    i -= self.a_op.len();
                    let mut j = 0;
                    while i >= ap_sub[j].a_op.len() {
                        i -= ap_sub[j].a_op.len();
                        j += 1;
                    }
                    (
                        ap_sub[j].a_op[i].clone(),
                        lookup_op_comment(&ap_sub[j].op_comments, i).map(str::to_owned),
                    )
                };
                if b_list_subprogs && let P4::SubProgram(sp0) = &op.p4 {
                    // A stub names the sub-program of `p_program` it stands for (C's operand
                    // points at that same object).
                    let sp = if sp0.is_stub() { self.p_program.get(sp0.n_csr as usize).unwrap_or(sp0) } else { sp0 };
                    if !ap_sub.iter().any(|s| Arc::ptr_eq(s, sp)) {
                        ap_sub.push(sp.clone());
                        n_row += sp.a_op.len();
                    }
                }
                if explain != 2 || op.opcode == OP_Explain || (op.opcode == OP_Init && i_pc > 1) {
                    found = Some((i, op, z_comment));
                    break;
                }
            }
            let Some(f) = found else { break };
            rows.push(f);
        }
        rows
    }

    /// `sqlite3VdbeNextOpcode()` (`vdbeaux.c:2331-2446`) + `subprog` naming (`vdbevtab.c:302-313`)
    /// for `bytecode()` (`tables_used == false`) and `tables_used()` (`tables_used == true`).
    pub fn list_bytecode_rows(&self, show_subprograms: bool, tables_used: bool) -> Vec<BytecodeRow> {
        const OPFLAG_P2ISREG: u16 = 0x10;
        let mut rows = Vec::new();
        let mut ap_sub: Vec<Arc<SubProgram>> = Vec::new();
        let mut n_row = self.a_op.len();
        let mut i_pc = 0usize;
        while i_pc < n_row {
            let mut i = i_pc;
            i_pc += 1;
            let (op, subprog, z_comment) = if i < self.a_op.len() {
                (
                    self.a_op[i].clone(),
                    None,
                    lookup_op_comment(&self.op_comments, i).map(str::to_owned),
                )
            } else {
                i -= self.a_op.len();
                let mut j = 0usize;
                while i >= ap_sub[j].a_op.len() {
                    i -= ap_sub[j].a_op.len();
                    j += 1;
                }
                let sp = &ap_sub[j];
                // vdbevtab.c:302-313: aOp[0] is OP_Init; if p4 starts with "-- ", strip "-- ",
                // otherwise "(FK)".
                let sub_name = match sp.a_op.first().and_then(|init| match &init.p4 {
                    P4::Static(s) => Some(s.as_bytes()),
                    P4::Dynamic(b) => Some(b.as_slice()),
                    _ => None,
                }) {
                    Some(b) if b.starts_with(b"-- ") => {
                        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
                        String::from_utf8_lossy(&b[3..end]).into_owned()
                    }
                    _ => "(FK)".to_owned(),
                };
                (
                    sp.a_op[i].clone(),
                    Some(sub_name),
                    lookup_op_comment(&sp.op_comments, i).map(str::to_owned),
                )
            };
            if show_subprograms && let P4::SubProgram(sp0) = &op.p4 {
                let sp = if sp0.is_stub() {
                    self.p_program.get(sp0.n_csr as usize).unwrap_or(sp0)
                } else {
                    sp0
                };
                if !ap_sub.iter().any(|s| Arc::ptr_eq(s, sp)) {
                    ap_sub.push(sp.clone());
                    n_row += sp.a_op.len();
                }
            }
            if tables_used {
                let keep = op.opcode == OP_OpenRead
                    || (op.opcode == OP_OpenWrite && (op.p5 & OPFLAG_P2ISREG) == 0)
                    || op.opcode == OP_ReopenIdx
                    || op.opcode == OP_Clear
                    || op.opcode == OP_Destroy;
                if !keep {
                    continue;
                }
            }
            rows.push(BytecodeRow {
                rowid: i_pc as i64,
                addr: i as i32,
                op,
                subprog,
                z_comment,
            });
        }
        rows
    }
}

#[inline]
fn lookup_op_comment(comments: &[(u32, Box<str>)], addr: usize) -> Option<&str> {
    if comments.is_empty() {
        return None;
    }
    comments
        .binary_search_by_key(&(addr as u32), |&(a, _)| a)
        .ok()
        .map(|idx| comments[idx].1.as_ref())
}

/// One row emitted by [`Program::list_bytecode_rows`] (`vdbevtab.c` / `vdbeaux.c:2331-2446`).
#[derive(Debug, Clone)]
pub struct BytecodeRow {
    pub rowid: i64,
    pub addr: i32,
    pub op: VdbeOp,
    pub subprog: Option<String>,
    pub z_comment: Option<String>,
}

/// `sqlite3VdbeDisplayComment(db, pOp, zP4)` (`vdbeaux.c:1762-1888`,
/// `SQLITE_ENABLE_EXPLAIN_COMMENTS`): format the `comment` column of `EXPLAIN` / `bytecode()`.
pub fn sqlite3_vdbe_display_comment(
    op: &VdbeOp,
    z_p4: &str,
    z_comment: Option<&str>,
) -> Option<String> {
    fn translate_p(c: u8, op: &VdbeOp) -> i32 {
        match c {
            b'1' => op.p1,
            b'2' => op.p2,
            b'3' => op.p3,
            b'4' => match op.p4 {
                P4::Int32(i) => i,
                _ => 0,
            },
            _ => i32::from(op.p5),
        }
    }

    let raw_syn = OPCODE_SYNOPSIS.get(op.opcode as usize).copied().unwrap_or("");
    let mut out = String::new();
    if !raw_syn.is_empty() {
        let mut seen_com = false;
        let alt;
        let syn_str = if let Some(rest) = raw_syn.strip_prefix("IF ") {
            alt = format!("if {rest} goto P2");
            alt.as_str()
        } else {
            raw_syn
        };
        let syn = syn_str.as_bytes();
        let mut ii = 0usize;
        while ii < syn.len() {
            let c = syn[ii];
            if c == b'P' && ii + 1 < syn.len() {
                ii += 1;
                let c2 = syn[ii];
                if c2 == b'4' {
                    out.push_str(z_p4);
                } else if c2 == b'X' {
                    if let Some(com) = z_comment
                        && !com.is_empty()
                    {
                        out.push_str(com);
                        seen_com = true;
                        break;
                    }
                } else if syn[ii..].starts_with(b"INT13") {
                    use std::fmt::Write;
                    let _ = write!(out, "{}", int32_to_64(op.p1, op.p3));
                    ii += 4;
                } else if cfg!(feature = "column-used-mask") && syn[ii..].starts_with(b"HEX23") {
                    use std::fmt::Write;
                    let _ = write!(out, "0x{:x}", int32_to_64(op.p2, op.p3) as u64);
                    ii += 4;
                } else if syn[ii..].starts_with(b"DBL13") {
                    let r = f64::from_bits(int32_to_64(op.p1, op.p3) as u64);
                    if let Ok(b) = crate::printf::sqlite_printf(b"%.17g", &[Value::Real(r)]) {
                        out.push_str(&String::from_utf8_lossy(&b));
                    }
                    ii += 4;
                } else {
                    use std::fmt::Write;
                    let v1 = translate_p(c2, op);
                    if syn.get(ii + 1..ii + 3) == Some(b"@P") && ii + 3 < syn.len() {
                        ii += 3;
                        let mut v2 = translate_p(syn[ii], op);
                        if syn.get(ii + 1..ii + 3) == Some(b"+1") {
                            ii += 2;
                            v2 += 1;
                        }
                        if v2 < 2 {
                            let _ = write!(out, "{v1}");
                        } else {
                            let _ = write!(out, "{v1}..{}", v1 + v2 - 1);
                        }
                    } else if syn.get(ii + 1..ii + 4) == Some(b"@NP") {
                        let argc = match &op.p4 {
                            P4::FuncCtx(ctx) => Some(ctx.argc),
                            _ => None,
                        };
                        match argc {
                            None | Some(1) => {
                                let _ = write!(out, "{v1}");
                            }
                            Some(n) if n > 1 => {
                                let _ = write!(out, "{v1}..{}", v1 + i32::from(n) - 1);
                            }
                            Some(_) => {
                                // argc == 0: strip "r[" before P2 and skip trailing "]"
                                if out.len() >= 2 {
                                    out.truncate(out.len() - 2);
                                }
                                ii += 1;
                            }
                        }
                        ii += 3;
                    } else {
                        let _ = write!(out, "{v1}");
                        if syn.get(ii + 1..ii + 5) == Some(b"..P3") && op.p3 == 0 {
                            ii += 4;
                        }
                    }
                }
            } else {
                out.push(c as char);
            }
            ii += 1;
        }
        if !seen_com
            && let Some(com) = z_comment
        {
            out.push_str("; ");
            out.push_str(com);
        }
    } else if let Some(com) = z_comment {
        out.push_str(com);
    }
    if out.is_empty() { None } else { Some(out) }
}

/// `sqlite3VdbeDisplayP4(db, pOp)` as text: [`sqlite3_vdbe_display_p4_bytes`] with bytes that
/// are not valid UTF-8 replaced by U+FFFD (the core's TEXT value is a `String`).
pub fn sqlite3_vdbe_display_p4(op: &VdbeOp) -> Option<String> {
    sqlite3_vdbe_display_p4_bytes(op).map(|b| match String::from_utf8(b) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    })
}

/// `sqlite3VdbeDisplayP4(db, pOp)`: the bytes `EXPLAIN` shows for the P4 operand, `None` where
/// C produces a NULL (no P4 at all).
pub fn sqlite3_vdbe_display_p4_bytes(op: &VdbeOp) -> Option<Vec<u8>> {
    // a C string: up to the first NUL
    fn cstr(b: &[u8]) -> Vec<u8> {
        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        b[..end].to_vec()
    }
    let text = |s: String| Some(s.into_bytes());
    match &op.p4 {
        P4::NotUsed | P4::FkCounterTable { .. } => None,
        P4::KeyInfo(k) => {
            let mut x = format!("k({}", k.n_key_field);
            for j in 0..k.n_key_field as usize {
                let z_coll = match &k.a_coll[j] {
                    Some(c) => c.name.as_str(),
                    None => "",
                };
                let z_coll = if z_coll == "BINARY" { "B" } else { z_coll };
                x.push(',');
                if k.a_sort_flags[j] & KEYINFO_ORDER_DESC != 0 {
                    x.push('-');
                }
                if k.a_sort_flags[j] & KEYINFO_ORDER_BIGNULL != 0 {
                    x.push_str("N.");
                }
                x.push_str(z_coll);
            }
            x.push(')');
            text(x)
        }
        P4::CollSeq(c) => {
            const ENCNAMES: [&str; 4] = ["?", "8", "16LE", "16BE"];
            // "%.18s-%s": at most 18 bytes of the name (a multi-byte character may be cut)
            let n = c.name.len().min(18);
            let mut x = c.name.as_bytes()[..n].to_vec();
            x.push(b'-');
            x.extend_from_slice(ENCNAMES[(c.enc & 3) as usize].as_bytes());
            Some(x)
        }
        P4::FuncDef(d) => text(format!("{}({})", d.name, d.n_arg)),
        P4::FuncCtx(c) => text(format!("{}({})", c.p_func.name, c.p_func.n_arg)),
        P4::Int32(i) => text(format!("{i}")),
        P4::Mem(m) => match m.as_ref() {
            Value::Text(s) => text(s.clone()),
            Value::Integer(i) => text(format!("{i}")),
            Value::Real(r) => {
                Some(crate::printf::sqlite_printf(b"%.16g", &[Value::Real(*r)]).unwrap_or_default())
            }
            Value::Null => text("NULL".to_owned()),
            Value::Blob(_) => text("(blob)".to_owned()),
            Value::RawText(b) => Some(b.clone()),
        },
        // vdbeaux.c:2019 (trunk b3b5265): "vtab:%s", pOp->p4.pVtab->pMod->zName
        P4::Vtab(v) => text(format!("vtab:{}", v.module_name)),
        P4::IntArray(ai) => {
            let mut x = String::new();
            for (i, v) in ai.iter().enumerate() {
                x.push(if i == 0 { '[' } else { ',' });
                x.push_str(&format!("{v}"));
            }
            x.push(']');
            text(x)
        }
        P4::SubProgram(_) => text("program".to_owned()),
        P4::Table(t) => text(t.name.clone()),
        P4::Index(t) => text(t.name.clone()),
        P4::SubrtnSig(s) => text(format!("subrtnsig:{},{}", s.sel_id, s.z_aff)),
        #[cfg(feature = "cursor-hints")]
        P4::Expr(e) => {
            let mut x = String::new();
            display_p4_expr(&mut x, e);
            text(x)
        }
        P4::Static(s) => text((*s).to_owned()),
        P4::Dynamic(b) => Some(cstr(b)),
    }
}

/// `displayP4Expr(p, pExpr)` (`sqlite/src/vdbeaux.c:1895-1961`): format the `P4_EXPR` operand
/// of an `OP_CursorHint` instruction for `EXPLAIN` output.
#[cfg(feature = "cursor-hints")]
fn display_p4_expr(out: &mut String, expr: &CursorHintExpr) {
    use std::fmt::Write as _;
    match expr {
        CursorHintExpr::String(s) => {
            out.push('\'');
            for b in s.chars() {
                if b == '\0' {
                    break;
                }
                if b == '\'' {
                    out.push('\'');
                }
                out.push(b);
            }
            out.push('\'');
        }
        CursorHintExpr::Integer(i) => {
            let _ = write!(out, "{i}");
        }
        CursorHintExpr::Null => out.push_str("NULL"),
        CursorHintExpr::Register(r) => {
            let _ = write!(out, "r[{r}]");
        }
        CursorHintExpr::Column(c) => {
            if *c < 0 {
                out.push_str("rowid");
            } else {
                let _ = write!(out, "c{c}");
            }
        }
        CursorHintExpr::Unary { op, left } => {
            out.push_str(op);
            out.push('(');
            display_p4_expr(out, left);
            out.push(')');
        }
        CursorHintExpr::Binary { op, left, right } => {
            out.push_str(op);
            out.push('(');
            display_p4_expr(out, left);
            out.push(',');
            display_p4_expr(out, right);
            out.push(')');
        }
        CursorHintExpr::Other => out.push_str("expr"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(rows: &[Vec<Value>]) -> Vec<String> {
        rows.iter()
            .map(|r| {
                r.iter()
                    .map(|v| match v {
                        Value::Null => String::new(),
                        Value::Integer(i) => i.to_string(),
                        Value::Text(s) => s.clone(),
                        _ => "?".to_owned(),
                    })
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect()
    }

    /// A small program built by hand: label resolution, `jump_here`, sizing and listing.
    #[test]
    fn select_1_listing() {
        let mut v = Vdbe::new();
        v.add_op2(OP_Init, 0, 1);
        let lbl = v.make_label();
        v.add_op2(OP_Integer, 1, 1);
        v.add_op2(OP_If, 1, lbl);
        v.add_op2(OP_ResultRow, 1, 1);
        v.resolve_label(lbl);
        v.add_op0(OP_Halt);
        v.jump_here(0);
        v.goto(1);
        let p = v.make_ready(MakeReady { n_mem: 1, explain: 1, ..MakeReady::default() });
        assert_eq!(
            text(&p.list(1)),
            [
                "0|Init|0|5|0||0|",
                "1|Integer|1|1|0||0|",
                "2|If|1|4|0||0|",
                "3|ResultRow|1|1|0||0|",
                "4|Halt|0|0|0||0|",
                "5|Goto|0|1|0||0|",
            ]
        );
        assert_eq!(p.n_mem, 10);
        assert_eq!(p.n_res_column, 8);
        assert!(p.read_only && !p.b_is_reader);
    }

    #[test]
    fn int64_and_real_operands() {
        let mut v = Vdbe::new();
        v.add_int64(3, -9223372036854775807 - 1);
        assert_eq!((v.a_op[0].p1, v.a_op[0].p3), (0, i32::MIN));
        assert_eq!(int32_to_64(v.a_op[0].p1, v.a_op[0].p3), i64::MIN);
        v.add_double(4, 1.5);
        assert_eq!(f64::from_bits(int32_to_64(v.a_op[1].p1, v.a_op[1].p3) as u64), 1.5);
    }

    #[test]
    fn p4_display() {
        let mut k = KeyInfo::alloc(SQLITE_UTF8, 3, 1);
        k.a_coll[1] = Some(Arc::new(CollSeq { name: "NOCASE".into(), enc: SQLITE_UTF8, app_cmp: false }));
        k.a_coll[2] = Some(Arc::new(CollSeq { name: "BINARY".into(), enc: SQLITE_UTF8, app_cmp: false }));
        k.a_sort_flags[1] = KEYINFO_ORDER_DESC;
        k.a_sort_flags[2] = KEYINFO_ORDER_DESC | KEYINFO_ORDER_BIGNULL;
        let op = VdbeOp { p4: P4::KeyInfo(Arc::new(k)), ..VdbeOp::default() };
        assert_eq!(sqlite3_vdbe_display_p4(&op).as_deref(), Some("k(3,,-NOCASE,-N.B)"));
        let op = VdbeOp { p4: P4::IntArray(vec![]), ..VdbeOp::default() };
        assert_eq!(sqlite3_vdbe_display_p4(&op).as_deref(), Some("]"));
        let op = VdbeOp { p4: P4::IntArray(vec![3, 1]), ..VdbeOp::default() };
        assert_eq!(sqlite3_vdbe_display_p4(&op).as_deref(), Some("[3,1]"));
        let op = VdbeOp { p4: P4::dynamic(""), ..VdbeOp::default() };
        assert_eq!(sqlite3_vdbe_display_p4(&op).as_deref(), Some(""));
        assert_eq!(sqlite3_vdbe_display_p4(&VdbeOp::default()), None);
    }

    /// The P4 text of `OP_Blob` is the blob's bytes up to the first NUL (C prints `p4.z` as a
    /// string). Bytes that are not valid UTF-8 are listed exactly (as a BLOB value, see `list`).
    #[test]
    fn p4_of_a_blob_literal_keeps_its_bytes() {
        let op = VdbeOp { p4: P4::Dynamic(vec![0x41, 0xab, 0xcd, 0x42, 0, 0x43]), ..VdbeOp::default() };
        assert_eq!(sqlite3_vdbe_display_p4_bytes(&op), Some(vec![0x41, 0xab, 0xcd, 0x42]));
        assert_eq!(sqlite3_vdbe_display_p4(&op).as_deref(), Some("A\u{fffd}\u{fffd}B"));
        let mut v = Vdbe::new();
        v.add_op2(OP_Init, 0, 1);
        v.add_op4(OP_Blob, 4, 1, 0, P4::Dynamic(vec![0x41, 0xab, 0xcd, 0x42]));
        v.add_op4(OP_Blob, 2, 2, 0, P4::Dynamic(vec![0xc3, 0xa9]));
        v.add_op0(OP_Halt);
        let p = v.make_ready(MakeReady { n_mem: 2, explain: 1, ..MakeReady::default() });
        let rows = p.list(1);
        assert_eq!(rows[1][5], Value::Blob(vec![0x41, 0xab, 0xcd, 0x42]));
        assert_eq!(rows[2][5], Value::Text("\u{e9}".to_owned()));
        // "%.18s-%s" counts bytes
        let c = CollSeq { name: "abcdefghijklmnopq\u{e9}x".into(), enc: SQLITE_UTF8, app_cmp: true };
        let op = VdbeOp { p4: P4::CollSeq(Arc::new(c)), ..VdbeOp::default() };
        assert_eq!(sqlite3_vdbe_display_p4_bytes(&op), Some(b"abcdefghijklmnopq\xc3-8".to_vec()));
    }

    #[test]
    fn jump_here_or_pop_inst() {
        let mut v = Vdbe::new();
        v.add_op2(OP_Init, 0, 1);
        let a = v.add_op0(OP_Once);
        v.jump_here_or_pop_inst(a);
        assert_eq!(v.n_op(), 1);
        let a = v.add_op0(OP_Once);
        v.add_op0(OP_Noop);
        v.jump_here_or_pop_inst(a);
        assert_eq!(v.a_op[a as usize].p2, 3);
    }
}
