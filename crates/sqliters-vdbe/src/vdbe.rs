//! `vdbe.c`: the virtual machine — `sqlite3VdbeExec` — that runs the programs of C's code
//! generator (crate `sqliters-codegen`), with the run-time half of `vdbeaux.c` that belongs
//! to a running statement (`allocateCursor`, `sqlite3VdbeFreeCursor`, `closeAllCursors`,
//! `sqlite3VdbeFinishMoveto`, `sqlite3VdbeHandleMovedCursor`, `sqlite3VdbeCursorRestore`,
//! the read-statement part of `sqlite3VdbeHalt`) and the function-call context
//! (`sqlite3_context`).
//!
//! Port of SQLite 3.54.1. C's names, C's order of operations: every `case OP_X` of
//! `sqlite3VdbeExec` is one arm of the `match` in [`Vdbe::exec`], with C's labels
//! (`jump_to_p2`, `check_for_interrupt`, `abort_due_to_error`, `too_big`) as macros.
//!
//! The table and index cursors are C's `BtCursor` (`sqliters_btree::btcursor`): one
//! traversal finds the data and holds the page references C holds. Ephemeral tables and
//! indexes are real b-trees on private pagers (`OP_OpenEphemeral`).
//!
//! What only the core knows — the b-trees of the connection, the schema cookie, the
//! function and collation registries, interrupt and limits — comes through [`VdbeHost`].
//!
//! Scope of this step (M1): the opcodes of read statements. Opcodes that are not ported are
//! listed by [`unsupported_reason`]; a program that contains one is not run by the machine.

#![allow(unexpected_cfgs, non_upper_case_globals, dead_code)]

use std::collections::BTreeMap;
use std::sync::{Arc, atomic::AtomicI32};

use sqliters_btree::Btree;
use sqliters_btree::btcursor::{IndexSeek, IndexSeekStep, BTREE_AUXDELETE, BTREE_SEEK_EQ, BcParked, BtCursor, CURSOR_REQUIRESEEK, CURSOR_VALID};
use sqliters_types::{ConflictResolutionEffect, ErrorCode, KeySortOrder, Pgno, Result, RuntimeValue, SqliteError, TextEncoding, Value};

use crate::function_aux::{FunctionAuxData, FunctionAuxDataStore};
use crate::opcodes::*;
use crate::vdbeaux::{
    CollSeq, FuncDef, KEYINFO_ORDER_BIGNULL, KEYINFO_ORDER_DESC, KeyInfo, P4, P4Vtab, Program, SubProgram, VdbeOp, int32_to_64,
};
use crate::vdbeaux_rt::{
    KeyInfoRt, UnpackedRecord, corrupt, get_varint32, put_varint, sqlite3_varint_len, sqlite3_vdbe_idx_key_compare, sqlite3_vdbe_idx_key_read,
    sqlite3_vdbe_idx_rowid, sqlite3_vdbe_mem_from_btree, sqlite3_vdbe_mem_from_btree_zero_offset,
    sqlite3_vdbe_record_unpack, sqlite3_vdbe_record_unpack_into, sqlite3_vdbe_serial_get,
    sqlite3_vdbe_serial_type_len,
};
use crate::vdbemem::*;
use crate::vdbesort::{RowSet, SortCallbackError, VdbeSorter};

pub const CURTYPE_BTREE: u8 = 0;
pub const CURTYPE_SORTER: u8 = 1;
pub const CURTYPE_VTAB: u8 = 2;
pub const CURTYPE_PSEUDO: u8 = 3;

/// `CACHE_STALE`
const CACHE_STALE: u32 = 0;

const SQLITE_JUMPIFNULL: u16 = 0x10;
const SQLITE_NULLEQ: u16 = 0x80;
const OPFLAG_PERMUTE: u16 = 0x01;
const OPFLAG_SEEKEQ: u16 = 0x02;
const OPFLAG_BULKCSR: u16 = 0x01;
const OPFLAG_USESEEKRESULT: u16 = 0x10;
const OPFLAG_NCHANGE: u16 = 0x01;
const OPFLAG_LASTROWID: u16 = 0x20;
const OPFLAG_APPEND: u16 = 0x08;
const OPFLAG_SAVEPOSITION: u16 = 0x02;
/// `OPFLAG_ISUPDATE`: this OP_Insert is an sql UPDATE
const OPFLAG_ISUPDATE: u16 = 0x04;
/// `OPFLAG_ISNOOP`: OP_Insert/OP_Delete that only invokes the pre-update hook
const OPFLAG_ISNOOP: u16 = 0x40;
use sqliters_types::preupdate::{PREUPDATE_DELETE, PREUPDATE_INSERT, PREUPDATE_UPDATE};
/// `OPFLAG_NOCHNG`: OP_VColumn nochange for UPDATE
const OPFLAG_NOCHNG: u16 = 0x01;
const OPFLAG_PREFORMAT: u16 = 0x80;
const OPFLAG_P2ISREG: u16 = 0x10;
/// `OE_Rollback`, `OE_Fail`: `OP_Halt.p2` (`Vdbe.errorAction`)
const OE_ROLLBACK: i32 = 1;
const OE_FAIL: i32 = 3;
const OE_IGNORE: i32 = 4;
const OPFLAG_LENGTHARG: u16 = 0x40;
const OPFLAG_TYPEOFARG: u16 = 0x80;
const OPFLAG_BYTELENARG: u16 = 0xc0;
const BTREE_UNORDERED: u16 = 8;
const SQLITE_FUNC_NEEDCOLL: u32 = 0x0020;
const SQLITE_FUNC_BUILTIN: u32 = 0x0080_0000;
const SQLITE_FUNC_WINDOW: u32 = 0x0001_0000;

/// `SQLITE_STMTSTATUS_*` (`Vdbe.aCounter[]`)
pub const SQLITE_STMTSTATUS_FULLSCAN_STEP: usize = 1;
pub const SQLITE_STMTSTATUS_SORT: usize = 2;
pub const SQLITE_STMTSTATUS_AUTOINDEX: usize = 3;
pub const SQLITE_STMTSTATUS_VM_STEP: usize = 4;
pub const SQLITE_STMTSTATUS_REPREPARE: usize = 5;
pub const SQLITE_STMTSTATUS_RUN: usize = 6;
pub const SQLITE_STMTSTATUS_FILTER_MISS: usize = 7;
pub const SQLITE_STMTSTATUS_FILTER_HIT: usize = 8;

impl<H: VdbeHost> crate::vdbemem::CollHost for H {
    #[inline]
    fn call_custom_collation(&mut self, coll: &CollRt, a: &[u8], b: &[u8]) -> Result<i32> {
        VdbeHost::call_custom_collation(self, coll, a, b)
    }
}

/// What the machine needs of the connection (`sqlite3 *db`).
pub trait VdbeHost {
    /// `SQLITE_LIMIT_LIKE_PATTERN_LENGTH` on this connection.
    fn like_pattern_limit(&self) -> usize {
        sqliters_types::SQLITE_MAX_LIKE_PATTERN_LENGTH
    }
    /// Phase 8 opt-in runtime feature flags (`sqliters_types::xflags`). Always 0 in default builds.
    fn x_flags(&self) -> u32 {
        0
    }
    /// Phase 8 opt-in `x-resource-governor` limits: `(max_vm_steps, max_elapsed, max_result_rows, max_memory_bytes)`.
    #[cfg(feature = "x-resource-governor")]
    fn query_limits(&self) -> (Option<u64>, Option<std::time::Duration>, Option<u64>, Option<usize>) {
        (None, None, None, None)
    }
    /// Phase 8 opt-in `x-reader-timeout`: returns `true` if the connection's open read snapshot
    /// has exceeded its configured reader timeout.
    #[cfg(feature = "x-reader-timeout")]
    fn is_reader_timed_out(&self) -> bool {
        false
    }
    /// Phase 8 opt-in `x-reader-timeout`: called after `Vdbe::halt` closes statement cursors on a
    /// reader timeout error so the host can immediately end read transactions and release WAL marks.
    #[cfg(feature = "x-reader-timeout")]
    fn release_timed_out_readers(&mut self) {}
    /// `ENC(db)` used by OP_String8's conversion before its length check.
    fn text_encoding(&self) -> sqliters_types::TextEncoding { sqliters_types::TextEncoding::Utf8 }
    /// `db->aDb[iDb].pBt`
    fn btree(&mut self, i_db: usize) -> Option<&mut Btree>;
    /// `OP_Transaction` on a read statement: `sqlite3BtreeBeginTrans(pBt, 0, &iMeta)`;
    /// returns `(iMeta, pDb->pSchema->iGeneration)`.
    fn begin_read_trans(&mut self, i_db: usize) -> Result<(u32, i32)>;
    /// `OP_TableLock` (vdbe.c:8592-8609): `sqlite3BtreeLockTable(db->aDb[i_db].pBt, table, write)`;
    /// not called when `read_uncommitted` is set and the lock is a read lock.
    fn table_lock(&mut self, _i_db: usize, _table: i32, _write: bool) -> Result<()> {
        Ok(())
    }
    /// `db->flags & SQLITE_ReadUncommit`.
    fn read_uncommitted(&self) -> bool {
        false
    }
    /// `OptimizationEnabled(db, SQLITE_Stat4)` (`analyze.c:414`).
    fn stat4_opt_enabled(&self) -> bool {
        true
    }
    /// `sqlite3BtreeGetMeta(db->aDb[iDb].pBt, iCookie, &iMeta)`
    fn get_meta(&mut self, i_db: usize, i_cookie: i32) -> Result<u32>;
    /// `sqlite3BtreeLastPage(db->aDb[iDb].pBt)`: the page count of the open transaction
    /// `sqlite3Checkpoint(db, iDb, eMode, &aRes[1], &aRes[2])`: `i_db` 12 (`SQLITE_MAX_DB`)
    /// checkpoints every database. Returns `(busy, nLog, nCkpt)`; SQLITE_BUSY is the busy flag.
    fn checkpoint(&mut self, _i_db: usize, _mode: i32) -> Result<(i64, i64, i64)> {
        Err(internal("vdbe: OP_Checkpoint needs the connection"))
    }
    /// `sqlite3BtreeIncrVacuum(db->aDb[iDb].pBt)`: `Ok(true)` after one step, `Ok(false)` for
    /// SQLITE_DONE (nothing left to do).
    /// `attachFunc` (attach.c): attach the database file `z_file` as `z_name`.
    fn attach(&mut self, _z_file: &str, _z_name: &str) -> Result<()> {
        Err(internal("vdbe: sqlite_attach needs the connection"))
    }
    /// `detachFunc` (attach.c): detach the database `z_name`.
    fn detach(&mut self, _z_name: &str) -> Result<()> {
        Err(internal("vdbe: sqlite_detach needs the connection"))
    }
    /// `OP_SqlExec`: "rc = sqlite3_exec(db, pOp->p4.z, 0, 0, &zErr);" - run the statements of
    /// `sql` on the connection and discard their rows. `flags` is P1 (0x0001: no authorizer and
    /// no trace; 0x0002: analysis limit `limit`, P2).
    fn sql_exec(&mut self, _flags: i32, _limit: i32, _sql: &str) -> Result<()> {
        Err(internal("vdbe: OP_SqlExec needs the connection"))
    }
    /// `db->aDb[iDb].pSchema->file_format` (OP_OpenWrite lowers `Vdbe.minWriteFileFormat` to
    /// it)
    fn schema_file_format(&self, _i_db: usize) -> u8 {
        4
    }
    /// `db->nVdbeRead>1` (OP_DbLock): another statement of the connection is reading.
    fn other_statement_reading(&self) -> bool {
        false
    }
    /// `db->pParse` (vdbe.c:4436, 7193, 7428, 7511, 7527, 7543, 7559, 8664): a statement is being
    /// prepared (a callback of the prepare - authorizer, collation_needed, xBestIndex, xConnect -
    /// runs this one).
    fn parse_active(&self) -> bool {
        false
    }
    /// `sqlite3VdbeOtherWriter(db, p, iRoot, iDb)` (OP_NoWriter): another running statement
    /// of the connection that is not read-only opens, or can open, a write cursor on the table
    /// at root page `i_root` of database `i_db` (its program or a trigger sub-program has an
    /// `OP_OpenWrite` on it).
    fn other_writer(&self, _i_root: u32, _i_db: usize) -> bool {
        false
    }
    /// The SQL functions of alter.c ([`crate::alter_c`]): `name` is the function, `args` its
    /// arguments. They read the connection's schema (`sqlite3_context_db_handle()`).
    fn alter_function(&mut self, _name: &str, _args: &[Mem]) -> Result<Mem> {
        Err(internal("vdbe: the functions of alter.c need the connection"))
    }
    /// OP_JournalMode with a new mode (`eNew` = P3, a PAGER_JOURNALMODE_* value): change the
    /// journal mode of database `i_db` and return the name of the mode it ends with.
    fn set_journal_mode(&mut self, _i_db: usize, _e_new: i32) -> Result<&'static str> {
        Err(internal("vdbe: OP_JournalMode change needs the connection"))
    }
    /// `sqlite3RunVacuum(&p->zErrMsg, db, iDb, pOut)`: `into` is the value of the register
    /// OP_Vacuum P2 names (VACUUM INTO).
    fn vacuum(&mut self, _i_db: usize, _into: Option<Value>) -> Result<()> {
        Err(internal("vdbe: OP_Vacuum needs the connection"))
    }
    fn incr_vacuum(&mut self, _i_db: usize) -> Result<bool> {
        Err(internal("vdbe: OP_IncrVacuum needs the host's btree"))
    }
    fn btree_last_page(&mut self, _i_db: usize) -> Result<u32> {
        Err(internal("vdbe: OP_Pagecount needs the host's btree"))
    }
    /// `sqlite3BtreeMaxPageCount(db->aDb[iDb].pBt, mxPage)`: sets the limit when `mx_page`
    /// is not 0 and returns it
    fn btree_max_page_count(&mut self, _i_db: usize, _mx_page: u32) -> Result<u32> {
        Err(internal("vdbe: OP_MaxPgcnt needs the host's btree"))
    }
    /// The collating sequence `name` of the connection (the three built-ins are bound by the
    /// machine itself).
    fn find_collation(&mut self, name: &str) -> Option<CollRt>;
    fn find_worker_sort_collation(&mut self, name: &str) -> Option<CollRt> {
        self.find_collation(name)
    }
    /// `pColl->xCmp(pColl->pUser, ...)` of an application collation with the connection lent
    /// to the callback (vdbeaux.c:4872 `vdbeCompareMemString`; a collation may run SQL, which
    /// C allows under the recursive `db->mutex`). A host with no connection to lend runs the
    /// plain callback.
    fn call_custom_collation(&mut self, coll: &CollRt, a: &[u8], b: &[u8]) -> Result<i32> {
        Ok((coll.cmp)(a, b))
    }
    /// An index search of the b-tree (`i_db`, `root`) is under way and an application
    /// collation (which may run SQL) makes its comparisons.
    fn index_search_enter(&mut self, _i_db: usize, _root: u32) {}
    /// The search [`Self::index_search_enter`] announced is over.
    fn index_search_leave(&mut self) {}
    /// A statement that runs inside an application collation is about to roll the transaction
    /// back (`sqlite3RollbackAll`, which trips every cursor with `SQLITE_ABORT_ROLLBACK` and
    /// truncates the file) while an index search is under way: an error. C continues the search
    /// with the cursor's pages released (`btreeReleaseAllCursorPages`) and the result is
    /// whatever the stale pointers give.
    fn index_search_rollback_conflict(&mut self) -> Result<()> {
        Ok(())
    }
    /// A statement that runs inside an application collation is about to write the b-tree
    /// (`i_db`, `root`): an error when an index search is positioned in it. C leaves the
    /// result undefined (the searched index is corrupted: `xc.tcl`, docs/tasarim U6).
    fn index_search_conflict(&mut self, _i_db: usize, _root: u32) -> Result<()> {
        Ok(())
    }
    #[cfg(feature = "test-diagnostics")]
    #[doc(hidden)]
    fn take_window_sort_reserve_fault(&mut self) -> bool {
        false
    }
    /// `pFunc->xSFunc(pCtx, argc, argv)` of a scalar function.
    fn call_function(&mut self, func: &FuncDef, args: &[RuntimeValue]) -> Result<RuntimeValue>;
    /// Preserves the call context of OP_PureFunc when the host supports it.
    #[doc(hidden)]
    fn call_pure_function(
        &mut self,
        func: &FuncDef,
        args: &[RuntimeValue],
        _context: u16,
    ) -> Result<RuntimeValue> {
        self.call_function(func, args)
    }
    /// Runs a scalar callback with the current instruction's auxiliary data.
    #[doc(hidden)]
    fn call_function_with_auxiliary_data(
        &mut self,
        func: &FuncDef,
        args: &[RuntimeValue],
        pure_context: Option<u16>,
        _auxiliary_data: &mut FunctionAuxData<'_>,
    ) -> Result<RuntimeValue> {
        match pure_context {
            Some(context) => self.call_pure_function(func, args, context),
            None => self.call_function(func, args),
        }
    }
    /// A fresh accumulator (`sqlite3_aggregate_context`) of aggregate function `func` called
    /// with `n_arg` arguments: its handle for the four calls below.
    fn agg_open(&mut self, func: &FuncDef, n_arg: usize) -> Result<usize>;
    /// `pFunc->xSFunc` (`xStep`) of an aggregate
    fn agg_step(&mut self, id: usize, args: &[RuntimeValue]) -> Result<()>;
    /// `pFunc->xInverse`
    fn agg_inverse(&mut self, id: usize, args: &[RuntimeValue]) -> Result<()>;
    /// `pFunc->xValue`
    fn agg_value(&mut self, id: usize) -> Result<RuntimeValue>;
    /// `pFunc->xFinalize`: the accumulator is released
    fn agg_finalize(&mut self, id: usize) -> Result<RuntimeValue>;
    /// `sqlite3BtreeOpen(db->pVfs, 0, db, &pBtx, BTREE_OMIT_JOURNAL | BTREE_SINGLE | p5, ..)`
    /// followed by `sqlite3BtreeBeginTrans(pBtx, 1, 0)`.
    fn open_ephemeral(&mut self) -> Result<Btree>;

    /// A checked ORDER BY LIMIT owns one private index and may spill in FILE mode.
    /// `db->aLimit[SQLITE_LIMIT_LENGTH]`
    fn limit_length(&self) -> i32;
    /// `AtomicLoad(&db->u1.isInterrupted)`: `Err(SQLITE_INTERRUPT)` when set.
    fn check_interrupt(&mut self) -> Result<()>;
    /// `sqlite3_interrupt(db)`
    fn interrupt_connection(&mut self) {}
    /// `sqlite3OomFault(db)` (malloc.c:834) for a statement that is running (`db->nVdbeExec>0`):
    /// `db->mallocFailed = 1` and `db->u1.isInterrupted = 1`. Both stay until the outermost
    /// statement ends (`sqlite3OomClear`, malloc.c:861).
    fn oom_fault(&mut self) {}
    /// `db->nProgressOps` when a progress handler is installed (`db->xProgress != 0`), else 0.
    fn progress_ops(&self) -> u64;
    /// `db->xProgress(db->pProgressArg)`: `true` asks for an interrupt.
    fn progress_invoke(&mut self) -> Result<bool>;
    /// `(page size of the main database, db->aDb[0].pSchema->cache_size, sqlite3TempInMemory(db))`
    fn sorter_config(&mut self) -> (i64, i64, bool);
    /// Auxiliary sorter threads configured for the connection.
    fn sorter_worker_threads(&mut self) -> i32 {
        0
    }

    /// Worker limit for a verified private BINARY sorter over a native integer table key.
    #[doc(hidden)]
    fn binary_sorter_worker_threads(&mut self) -> i32 {
        self.sorter_worker_threads()
    }
    /// Whether these direct main-table columns contain a complete binary UNIQUE key.
    /// The VM calls this after checking the read snapshot's schema cookie.
    #[doc(hidden)]
    fn sorter_has_declared_unique_key(&self, _root: u32, _keys: &[VdbeOp]) -> bool {
        false
    }
    /// Whether the main table cursor and packed fields establish a total table key.
    #[doc(hidden)]
    fn sorter_has_worker_table_key(&self, read: &VdbeOp, keys: &[VdbeOp]) -> bool {
        matches!(read.p4, P4::Int32(_))
            && u32::try_from(read.p2).ok().is_some_and(|root| self.sorter_has_declared_unique_key(root, keys))
    }
    /// Whether the connection still has the original built-in UTF-8 comparison slot.
    #[doc(hidden)]
    fn sorter_has_stock_collation(&self, _name: &str) -> bool {
        false
    }
    /// Maximum mapping size for sorter PMAs. Zero disables sorter xFetch.
    fn sorter_mmap_limit(&mut self) -> i32 {
        0
    }
    /// The diagnostic mapping setting, shared with a running sorter task.
    #[doc(hidden)]
    fn share_sorter_mmap_limit(&mut self) -> Option<Arc<AtomicI32>> {
        None
    }
    /// Connection VFS for the sorter's anonymous PMA file.
    fn sorter_vfs(&mut self) -> Option<Arc<dyn sqliters_vfs::Vfs>> {
        None
    }
    /// `db->nSpill`: the bytes the connection's sorters wrote to temporary files.
    fn sorter_spill_sink(&mut self) -> Option<Arc<std::sync::atomic::AtomicU64>> {
        None
    }
    /// `OP_Transaction` with `P2!=0`: `sqlite3BtreeBeginTrans(pBt, p2, &iMeta)` and, when the
    /// program uses a statement journal and the connection is in a transaction or has other
    /// active statements, `sqlite3BtreeBeginStmt`. Returns `(iMeta, pSchema->iGeneration)`.
    fn begin_write_trans(&mut self, _i_db: usize, _p2: i32) -> Result<(u32, i32)> {
        Err(internal("write transaction on a host that only reads"))
    }
    /// `db->lastRowid = iKey` (`OP_Insert` with `OPFLAG_LASTROWID`)
    fn set_last_rowid(&mut self, _rowid: i64) {}
    /// `sqlite3VdbeSetChanges(db, nChange)`: `db->nChange = n; db->nTotalChange += n`
    fn set_changes(&mut self, _n: i64) {}
    /// `sqlite3_randomness(sizeof(v), &v)` of `OP_NewRowid`
    fn randomness(&mut self) -> i64 {
        0
    }
    /// `sqlite3WritableSchema(db)`
    fn writable_schema(&self) -> bool {
        false
    }
    /// The `Table` a `P4_TABLE` operand names (`OP_TypeCheck`).
    fn table_info(&mut self, _name: &str) -> Option<Arc<TableRt>> {
        None
    }
    /// `db->lastRowid`
    fn last_rowid(&self) -> i64 {
        0
    }
    /// `db->nChange`
    fn db_changes(&self) -> i64 {
        0
    }
    /// `db->nChange = n` (`sqlite3VdbeFrameRestore`; `db->nTotalChange` is not touched)
    fn set_db_changes(&mut self, _n: i64) {}
    /// `db->aLimit[SQLITE_LIMIT_TRIGGER_DEPTH]`
    fn trigger_depth_limit(&self) -> usize {
        1000
    }
    /// `db->flags & SQLITE_DeferFKs`
    fn defer_fks(&self) -> bool {
        false
    }
    /// `(db->nDeferredCons, db->nDeferredImmCons)`
    fn deferred_cons(&self) -> (i64, i64) {
        (0, 0)
    }
    /// `db->nDeferredCons += n` (`imm == false`) or `db->nDeferredImmCons += n` (`OP_FkCounter`).
    fn add_deferred_cons(&mut self, _imm: bool, _n: i64) {}
    fn add_deferred_cons_for_table(&mut self, imm: bool, n: i64, _table: Option<(i32, u32)>) {
        self.add_deferred_cons(imm, n);
    }
    /// Records the most recent detailed foreign-key violation context (`x-detailed-fk-errors`).
    #[cfg(feature = "x-detailed-fk-errors")]
    fn note_deferred_fk_detail(&mut self, _detail: Option<&str>) {}
    /// Returns the recorded detailed foreign-key violation context (`x-detailed-fk-errors`).
    #[cfg(feature = "x-detailed-fk-errors")]
    fn last_deferred_fk_detail(&self) -> Option<String> {
        None
    }
    /// The mask `sqlite3VdbeFindIndexKey` computes for the index a `P4_INDEX` operand names in
    /// database `i_db`: bit `ii` (of the first 64 of `pIdx->nColumn`) is set when column `ii`
    /// of the index is an expression (`XN_EXPR`) or a VIRTUAL generated column of the table.
    fn index_expr_mask(&mut self, _i_db: usize, _name: &str) -> u64 {
        0
    }
    /// `pPager->mxPgno` of database `i_db` (`PRAGMA max_page_count`); `None`: no limit known.
    fn max_page_count(&self, _i_db: usize) -> Option<u32> {
        None
    }
    /// The expiry stamp of the connection for a statement that uses the databases in
    /// `btree_mask`: it changes when `sqlite3ExpirePreparedStatements(db, 0)` ran or
    /// `sqlite3ExpireStmtsUsingSchema(db, iDb, ...)` ran for one of the databases (vdbeaux.c:5396,
    /// 5407). `Vdbe::expired` is set for a statement that runs while it changes. `None`: not tracked.
    fn c_expire_stamp(&self, _btree_mask: u32) -> Option<u64> {
        None
    }
    /// `sqlite3ExpireRunningStatements` stamp for write statements (main.c:1555; trunk ddce6cc).
    fn c_writer_expire_stamp(&self) -> Option<u64> {
        None
    }
    /// `sqlite3VtabInSync(db)` (vdbe.c:4041; trunk ddce6cc).
    fn vtab_in_sync(&self) -> bool {
        false
    }
    /// `db->xUpdateCallback!=0`
    fn has_update_hook(&self) -> bool {
        false
    }
    /// `db->xPreUpdateCallback!=0` (SQLITE_ENABLE_PREUPDATE_HOOK)
    fn has_preupdate_hook(&self) -> bool {
        false
    }
    /// `db->xPreUpdateCallback(db->pPreUpdateArg, db, op, zDb, zTbl, iKey1, iKey2)` with
    /// `db->pPreUpdate` set to `pu` for the duration of the call (`sqlite3VdbePreUpdateHook`);
    /// `zDb` is the name of database `i_db`.
    fn preupdate_hook(&mut self, _i_db: usize, _table: &str, _pu: &sqliters_types::PreUpdate) -> Result<()> {
        Ok(())
    }
    /// `db->xUpdateCallback(db->pUpdateArg, op, zDb, pTab->zName, iRowid)` with `op`
    /// `SQLITE_INSERT` (18), `SQLITE_UPDATE` (23) or `SQLITE_DELETE` (9); `zDb` is the name of
    /// database `i_db`. For `SQLITE_DELETE` the host checks `HasRowid(pTab)`.
    /// `Btree.hasIncrblobCur`: the connection has incremental-blob handles open.
    fn has_incrblob(&self) -> bool {
        false
    }
    /// `invalidateIncrblobCursors(p, pgnoRoot, iRow, isClearTable)`: the blob handles on row
    /// `row` of the table rooted at `root` in database `i_db` (every row when `clear`) are
    /// invalidated.
    fn invalidate_incrblob(&mut self, _i_db: usize, _root: u32, _row: i64, _clear: bool) {}
    fn update_hook(&mut self, _op: i32, _i_db: usize, _table: &str, _rowid: i64) -> Result<()> {
        Ok(())
    }
    /// `sqlite3VtabBegin(db, pVTab)` for the table a `P4_VTAB` operand names (`OP_VBegin`).
    fn vtab_begin(&mut self, _vt: &P4Vtab) -> Result<()> {
        Err(internal("virtual tables are not reachable from this statement"))
    }
    /// `pModule->xUpdate(pVtab, nArg, apArg, &rowid)` with `db->vtabOnConflict = on_conflict`
    /// (`OE_*`); `nochange[i]`: `sqlite3_value_nochange(apArg[i])`. Returns the rowid the
    /// module set.
    fn vtab_update(&mut self, _vt: &P4Vtab, _args: &[Value], _nochange: &[bool], _on_conflict: u8) -> Result<i64> {
        Err(internal("virtual tables are not reachable from this statement"))
    }
    /// `pOp->p4.pVtab->bConstraint`: the module declared SQLITE_VTAB_CONSTRAINT_SUPPORT.
    fn vtab_constraint_support(&self, _vt: &P4Vtab) -> bool {
        false
    }
    /// `pModule->xOpen(pVtab, &pVCur)`
    fn vtab_open(&mut self, _vt: &P4Vtab) -> Result<Box<dyn sqliters_types::VirtualCursor>> {
        Err(internal("virtual tables are not reachable from this statement"))
    }
    /// `pModule->xFilter(pVCur, iQuery, idxStr, nArg, apArg)`
    fn vtab_filter(
        &mut self,
        _vt: &P4Vtab,
        _cur: &mut dyn sqliters_types::VirtualCursor,
        _idx_num: i32,
        _idx_str: Option<&str>,
        _args: &[Value],
    ) -> Result<()> {
        Err(internal("virtual tables are not reachable from this statement"))
    }
    /// Syncs the running statement's live `aCounter[]` and `memory_used()` into the host
    /// before `OP_VFilter` (for `sqlite_stmt`, `ext/misc/stmt.c:218`).
    fn sync_running_stmt_status(&mut self, _a_counter: &[u32; 9], _mem_used: usize) {}
    /// `pModule->xColumn(pVCur, &sContext, iCol)`
    fn vtab_column(&mut self, _vt: &P4Vtab, _cur: &mut dyn sqliters_types::VirtualCursor, _i_col: usize) -> Result<Value> {
        Err(internal("virtual tables are not reachable from this statement"))
    }
    /// `pModule->xNext(pVCur)`
    fn vtab_next(&mut self, _vt: &P4Vtab, _cur: &mut dyn sqliters_types::VirtualCursor) -> Result<()> {
        Err(internal("virtual tables are not reachable from this statement"))
    }
    /// `pModule->xEof(pVCur)`
    fn vtab_eof(&mut self, _vt: &P4Vtab, cur: &mut dyn sqliters_types::VirtualCursor) -> bool {
        cur.eof()
    }
    /// `pModule->xClose(pVCur)`
    fn vtab_close(&mut self, _vt: &P4Vtab, _cur: &mut dyn sqliters_types::VirtualCursor) {}
    /// The module's `xColumn` returns without a result for column `i_col` when
    /// `sqlite3_vtab_nochange()` is true (fts5: a column that is not hidden; geopoly: column
    /// 0): the register keeps `MEM_Null|MEM_Zero`. Other modules (rtree) ignore the flag.
    /// Calls the function `xFindFunction` chose (a function made with a host context gets the
    /// context of its table).
    fn vtab_scalar_call(&mut self, callback: &sqliters_types::VTabScalarFunction, args: &[RuntimeValue]) -> Result<RuntimeValue> {
        callback.call(args)
    }

    fn vtab_column_skips_nochange(&self, _vt: &P4Vtab, _i_col: usize) -> bool {
        false
    }
    /// `pModule->xFilter` with the `sqlite3_value`s of `OP_VInitIn` (`sqlite3_vtab_in_first` /
    /// `_next` read them): `in_lists[i]` is the list of the IN operator whose `ValueList` is
    /// argument `i`, `None` for an ordinary argument.
    fn vtab_filter_in(
        &mut self,
        vt: &P4Vtab,
        cur: &mut dyn sqliters_types::VirtualCursor,
        idx_num: i32,
        idx_str: Option<&str>,
        args: &[Value],
        _in_lists: &[Option<Vec<Value>>],
    ) -> Result<()> {
        self.vtab_filter(vt, cur, idx_num, idx_str, args)
    }
    /// `pModule->xRowid`
    fn vtab_rowid(&mut self, _vt: &P4Vtab, cur: &mut dyn sqliters_types::VirtualCursor) -> Result<i64> {
        cur.rowid()
    }
    /// `OP_Trace`, and the `OP_Init` of a sub-program: the `SQLITE_TRACE_STMT` / legacy trace of
    /// P4 (`-- TRIGGER name`, `-- <step>`), or of the statement's SQL when P4 is NULL.
    fn trace_subprogram(&mut self, _text: Option<&str>) -> Result<()> {
        Ok(())
    }
    /// `OP_VCheck`: `pModule->xIntegrity(pVtab, zSchema, zTabName, isQuick, &zErr)`; `Some`
    /// is the message the module reports.
    fn vtab_integrity(&mut self, _vt: &P4Vtab, _schema: &str, _is_quick: bool) -> Result<Option<String>> {
        Ok(None)
    }
    /// `db->flags & SQLITE_QueryOnly`, `db->flags & SQLITE_CorruptRdOnly` (`OP_Transaction`)
    fn query_only(&self) -> bool {
        false
    }
    fn corrupt_rdonly(&self) -> bool {
        false
    }
    /// `db->nNoVtabExec++` (vdbeapi.c:941; trunk f600b79)
    fn enter_no_vtab_exec(&mut self) {}
    /// `db->nNoVtabExec--` (vdbeapi.c:945; trunk f600b79)
    fn leave_no_vtab_exec(&mut self) {}
    /// `db->nNoVtabExec > 0` (vdbe.c:8656, 8732; trunk f600b79)
    fn no_vtab_exec(&self) -> bool {
        false
    }
    /// `db->nVdbeExec++` (vdbeapi.c:940; trunk 0fe0bc3)
    fn enter_vdbe_exec(&mut self) {}
    /// `db->nVdbeExec--` (vdbeapi.c:946; trunk 0fe0bc3)
    fn leave_vdbe_exec(&mut self) {}
    /// `OP_Init` recursion limit check (`vdbe.c:9436-9451`; trunk 0fe0bc3)
    fn check_recursion_init(&mut self) -> Result<()> {
        Ok(())
    }
    // --- `OP_AutoCommit`, `OP_Savepoint`: the transaction state of the connection ---
    /// `db->autoCommit`
    fn auto_commit(&self) -> bool {
        true
    }
    /// `db->autoCommit = v`
    fn set_auto_commit(&mut self, _v: bool) {}
    /// `db->nVdbeWrite` of the other statements (this one is read-only)
    fn n_vdbe_write(&self) -> i32 {
        0
    }
    /// `sqlite3VdbeCheckFkDeferred(p)` without its error: are deferred violations pending?
    /// (`db->nDeferredCons+db->nDeferredImmCons`, and the rows the core's own executor
    /// suspects)
    fn fk_deferred_pending(&mut self) -> Result<bool> {
        let (a, b) = self.deferred_cons();
        Ok(a + b != 0)
    }
    /// `sqlite3RollbackAll(db, SQLITE_ABORT_ROLLBACK)`
    fn rollback_all(&mut self) -> Result<()> {
        Err(internal("transactions are not reachable from this statement"))
    }
    /// The transaction part of `sqlite3VdbeHalt(p)` for a statement that ran without error
    /// (`p->rc==SQLITE_OK`) and changes nothing itself: `Ok(None)` done, `Ok(Some(e))` the
    /// commit failed and the transaction was rolled back (`p->rc = rc`), `Err(e)` `SQLITE_BUSY`
    /// of a read-only statement (the transaction stays open, the halt is to be repeated).
    fn halt_transaction(&mut self, _read_only: bool) -> Result<Option<SqliteError>> {
        Err(internal("transactions are not reachable from this statement"))
    }
    /// `sqlite3CloseSavepoints(db)`
    fn close_savepoints(&mut self) {}
    /// The index of the newest savepoint named `name` in `db->pSavepoint` (0 = newest).
    fn savepoint_find(&self, _name: &str) -> Option<usize> {
        None
    }
    /// `pSavepoint->pNext==0 && db->isTransactionSavepoint` of savepoint `k`
    fn savepoint_is_transaction(&self, _k: usize) -> bool {
        false
    }
    /// `db->isTransactionSavepoint = v`
    fn set_transaction_savepoint(&mut self, _v: bool) {}
    /// `sqlite3VtabSavepoint(db, op, iSavepoint)`: `op` is `SAVEPOINT_BEGIN` (`k` = the new
    /// savepoint's place) or the operation on savepoint `k`.
    fn vtab_savepoint(&mut self, _op: i32, _k: usize) -> Result<()> {
        Ok(())
    }
    /// Creates savepoint `name` (`pNew`, linked first; `nDeferredCons` saved);
    /// `transaction`: it is the transaction savepoint (`db->autoCommit` was set).
    fn savepoint_open(&mut self, _name: &str, _transaction: bool) -> Result<()> {
        Err(internal("transactions are not reachable from this statement"))
    }
    /// `(db->mDbFlags & DBFLAG_SchemaChange)!=0` for a rollback to savepoint `k`
    fn savepoint_schema_change(&self, _k: usize) -> bool {
        false
    }
    /// The number of databases (`db->nDb`)
    fn n_db(&self) -> usize {
        0
    }
    /// `sqlite3BtreeTripAllCursors(db->aDb[i].pBt, SQLITE_ABORT_ROLLBACK, writeOnly)`
    fn trip_all_cursors(&mut self, _i_db: usize, _write_only: bool) -> Result<()> {
        Ok(())
    }
    /// `sqlite3BtreeSavepoint(db->aDb[i].pBt, op, iSavepoint)` for savepoint `k`
    fn btree_savepoint(&mut self, _i_db: usize, _op: i32, _k: usize) -> Result<()> {
        Ok(())
    }
    /// `sqlite3ExpirePreparedStatements(db, 0); sqlite3ResetAllSchemasOfConnection(db);
    /// db->mDbFlags |= DBFLAG_SchemaChange;` after a rollback to savepoint `k`
    fn savepoint_schema_reset(&mut self, _k: usize) -> Result<()> {
        Ok(())
    }
    /// Destroys the savepoints nested inside savepoint `k`; then `release`: savepoint `k`
    /// too, else `db->nDeferredCons` / `nDeferredImmCons` come back from it.
    fn savepoint_close(&mut self, _k: usize, _release: bool) {}
    /// `OP_CreateBtree`: allocate a new table (`flags == 1`) or index (`flags == 2`) root page.
    fn create_btree(&mut self, _i_db: usize, _flags: i32) -> Result<Pgno> {
        Err(internal("OP_CreateBtree is not supported on this host"))
    }
    /// `OP_SetCookie`: update header metadata cookie `i_cookie` of database `i_db`.
    fn set_cookie(&mut self, _i_db: usize, _i_cookie: i32, _val: i32, _p5: u16) -> Result<()> {
        Err(internal("OP_SetCookie is not supported on this host"))
    }
    /// `OP_ParseSchema`: run the nested catalog scan and reload schema of database `i_db`.
    fn parse_schema(&mut self, _i_db: usize, _z_where: Option<&[u8]>, _p5: u16) -> Result<()> {
        Err(internal("OP_ParseSchema is not supported on this host"))
    }
    /// `IS_STMT_SCANSTATUS(db)` (`vdbe.c:939`, `SQLITE_ENABLE_STMT_SCANSTATUS`).
    #[cfg(feature = "stmt-scanstatus")]
    fn stmt_scanstatus_enabled(&self) -> bool {
        false
    }
    /// `PRAGMA vdbe_trace` (`SQLITE_VdbeTrace`, `vdbe.c:2182`, `SQLITE_DEBUG`).
    fn vdbe_trace_enabled(&self) -> bool {
        false
    }
    /// `OP_Expire` with `p1 == 0`: expire all prepared statements on the connection.
    fn expire_prepared_statements(&mut self, _advisory: bool) {}
    /// `OP_Destroy`: "if( db->nVdbeRead > db->nVDestroy+1 ) rc = SQLITE_LOCKED", else
    /// `sqlite3BtreeDropTable(db->aDb[i_db].pBt, i_table, &iMoved)` and, when a root page moved
    /// into the freed slot (auto-vacuum), `sqlite3RootPageMoved(db, iDb, iMoved, iTable)` on
    /// the in-memory schema. Returns iMoved (0 when nothing moved).
    fn destroy_btree(&mut self, _i_db: usize, _i_table: u32) -> Result<u32> {
        Err(internal("OP_Destroy is not supported on this host"))
    }
    /// `OP_DropTable` / `OP_DropIndex` / `OP_DropTrigger` (`opcode`):
    /// `sqlite3UnlinkAndDeleteTable` / `Index` / `Trigger(db, iDb, zName)`.
    fn unlink_schema_object(&mut self, _opcode: u8, _i_db: usize, _name: &str) -> Result<()> {
        Err(internal("OP_DropTable is not supported on this host"))
    }
    /// `OP_VCreate`: `sqlite3VtabCallCreate(db, iDb, zTab, &p->zErrMsg)` - run the module's
    /// xCreate for the virtual table `name` OP_ParseSchema has just read into the schema.
    fn vtab_create(&mut self, _i_db: usize, _name: &str) -> Result<()> {
        Err(internal("OP_VCreate is not supported on this host"))
    }
    /// `OP_VRename`: the module's `xRename(pVtab, zNew)` for the virtual table of `vt`, with
    /// `SQLITE_LegacyAlter` set while it runs (vdbe.c 8975-8990); the module's error message
    /// is the statement's (`sqlite3VtabImportErrmsg`).
    fn vtab_rename(&mut self, _vt: &P4Vtab, _new_name: &str) -> Result<()> {
        Err(internal("OP_VRename is not supported on this host"))
    }
    /// `OP_VDestroy`: `sqlite3VtabCallDestroy(db, iDb, zTab)` - SQLITE_LOCKED while a cursor
    /// is open on the table, else its module's xDestroy.
    fn vtab_destroy(&mut self, _i_db: usize, _name: &str) -> Result<()> {
        Err(internal("OP_VDestroy is not supported on this host"))
    }
    /// `OP_LoadAnalysis`: `sqlite3AnalysisLoad(db, iDb)` - read `sqlite_stat1` into the
    /// schema's tables and indexes.
    fn load_analysis(&mut self, _i_db: usize) -> Result<()> {
        Err(internal("OP_LoadAnalysis is not supported on this host"))
    }
    /// `sqlite3ResetOneSchema(db, iDb, p)` after an error in a statement whose `OP_Destroy`
    /// moved a root page (`resetSchemaOnFault`).
    fn reset_one_schema(&mut self, _i_db: usize) {}
    /// `OP_Transaction`'s cookie check failed: "if( db->aDb[pOp->p1].pSchema->schema_cookie!=iMeta ){
    /// sqlite3ResetOneSchema(db, pOp->p1); }" (vdbe.c, before `p->expired = 1; rc = SQLITE_SCHEMA`).
    fn schema_mismatch(&mut self, _i_db: usize, _i_meta: u32) {}
    /// `OP_Transaction` (vdbe.c:4367-4369): runs `sqlite3VtabSavepoint(SAVEPOINT_BEGIN)` once
    /// (when `run_vtab_sp` is true) and then opens the b-tree statement savepoint
    /// (`sqlite3BtreeBeginStmt`) on `i_db`, strictly after the schema cookie check.
    fn open_vtab_stmt_savepoint(&mut self, _i_db: usize, _run_vtab_sp: bool) -> Result<()> {
        Ok(())
    }
    /// `OP_JournalMode` with `p3 == -1` (`PAGER_JOURNALMODE_QUERY`): current journal mode name.
    fn journal_mode_name(&mut self, _i_db: usize) -> &'static str {
        "delete"
    }
}

/// `SAVEPOINT_BEGIN`, `SAVEPOINT_RELEASE`, `SAVEPOINT_ROLLBACK`
pub const SAVEPOINT_BEGIN: i32 = 0;
pub const SAVEPOINT_RELEASE: i32 = 1;
pub const SAVEPOINT_ROLLBACK: i32 = 2;

/// `COLTYPE_*`: `Column.eCType`.
pub const COLTYPE_CUSTOM: u8 = 0;
pub const COLTYPE_ANY: u8 = 1;
pub const COLTYPE_BLOB: u8 = 2;
pub const COLTYPE_INT: u8 = 3;
pub const COLTYPE_INTEGER: u8 = 4;
pub const COLTYPE_REAL: u8 = 5;
pub const COLTYPE_TEXT: u8 = 6;

/// What the machine reads of a `Column` of a `Table`.
#[derive(Debug, Clone)]
pub struct TableColRt {
    /// `zCnName`
    pub name: String,
    /// `affinity` (`SQLITE_AFF_*`)
    pub affinity: u8,
    /// `eCType` (`COLTYPE_*`)
    pub e_ctype: u8,
    /// `colFlags & COLFLAG_GENERATED`
    pub generated: bool,
    /// `colFlags & COLFLAG_VIRTUAL`
    pub is_virtual: bool,
}

/// What the machine reads of a `Table` (`P4_TABLE`).
#[derive(Debug, Clone)]
pub struct TableRt {
    /// `zName`
    pub name: String,
    /// `aCol[]`
    pub cols: Vec<TableColRt>,
}

/// `VdbeTxtBlbCache`: the last large value read from overflow pages (`vdbeColumnFromOverflow`).
#[derive(Debug)]
struct VdbeTxtBlbCache {
    p_c_value: Vec<u8>,
    i_offset: i64,
    i_col: u32,
    cache_status: u32,
    col_cache_ctr: u32,
    /// `iType`: the serial type of the cached value (821617a).
    i_type: u32,
    /// The budget share of `p_c_value` (`sqlite3RCStrNew(len+3)`).
    _guard: sqliters_types::membudget::MemGuard,
}

/// `uc.pVCur`: the cursor of a virtual table (`CURTYPE_VTAB`) and the table it was opened
/// on (`pVCur->pVtab`).
pub struct VCursor {
    pub vt: Arc<P4Vtab>,
    pub cur: Box<dyn sqliters_types::VirtualCursor>,
}

impl std::fmt::Debug for VCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VCursor").field("vt", &self.vt).finish()
    }
}

/// `struct VdbeCursor`.
#[derive(Debug)]
pub struct VdbeCursor {
    /// `uc.pVCur`
    pub vcur: Option<VCursor>,
    /// `eCurType`
    pub e_cur_type: u8,
    /// `iDb`
    pub i_db: i8,
    /// `nullRow`
    pub null_row: bool,
    /// `deferredMoveto`
    pub deferred_moveto: bool,
    /// `isTable`
    pub is_table: bool,
    /// `isEphemeral`
    pub is_ephemeral: bool,
    /// `useRandomRowid`
    pub use_random_rowid: bool,
    /// `isOrdered`
    pub is_ordered: bool,
    /// `noReuse`
    pub no_reuse: bool,
    /// `seekHit`
    pub seek_hit: u16,
    /// `ub.aAltMap`: address of the `OP_DeferredSeek` whose `P4_INTARRAY` maps table columns
    /// to index columns
    alt_map_op: Option<usize>,
    /// `ub.pBtx`: the ephemeral b-tree (slot in `Vdbe.ephem`)
    btx: Option<usize>,
    /// `seqCount`
    pub seq_count: i64,
    /// `cacheStatus`
    pub cache_status: u32,
    /// `seekResult`
    pub seek_result: i32,
    /// `pAltCursor`
    p_alt_cursor: Option<usize>,
    /// `uc.pCursor`
    pub cur: Box<BtCursor>,
    /// While the statement is suspended between two steps the cursor is in the cursor list
    /// of its b-tree (`Btree::bc_park`).
    parked: Option<BcParked>,
    /// `uc.pSorter`
    sorter: Option<Box<VdbeSorter>>,
    /// `pKeyInfo`
    key_info: Option<Arc<KeyInfoRt>>,
    /// The key order as the b-tree layer's index insert takes it (ephemeral indexes).
    orders: Vec<KeySortOrder>,
    /// `iHdrOffset`
    i_hdr_offset: u32,
    /// `pgnoRoot`
    pub pgno_root: Pgno,
    /// `nField`
    pub n_field: i32,
    /// `nHdrParsed`
    n_hdr_parsed: u32,
    /// `movetoTarget`
    pub moveto_target: i64,
    /// `aOffset[]`, `aType[]`
    a_offset: Vec<u32>,
    a_type: Vec<u32>,
    /// `aRow` (a copy of the register of a pseudo-cursor), `aRow!=0`, `payloadSize`, `szRow`
    a_row: Vec<u8>,
    a_row_ok: bool,
    /// True when the current row's local bytes live directly on the pinned B-Tree page
    /// (avoiding per-row `memcpy` into `a_row`).
    row_on_page: bool,
    payload_size: u32,
    sz_row: u32,
    /// `sMem` of `OP_Column`: the record header when it is not all on the page
    hdr_buf: Vec<u8>,
    /// `pCache`
    p_cache: Option<Box<VdbeTxtBlbCache>>,
    /// `pCursorHintTableCursor` (`btreeInt.h:541`, `SQLITE_ENABLE_CURSOR_HINTS`)
    #[cfg(feature = "cursor-hints")]
    cursor_hint_tbl_csr: Option<usize>,
    /// `maskUsed` (`vdbeInt.h:131`, `SQLITE_ENABLE_COLUMN_USED_MASK`)
    #[cfg(feature = "column-used-mask")]
    pub mask_used: u64,
}

/// An ephemeral b-tree (`VdbeCursor.ub.pBtx`) with the number of cursors open on it
/// (`BTREE_SINGLE`: closed with its last cursor).
struct EphemBt {
    bt: Btree,
    n_ref: u32,
}

/// Built-in streaming sum/total/avg selector for zero-alloc VDBE-local `OP_AggStep`.
#[derive(Clone, Copy)]
enum SumAggKind {
    Sum,
    Total,
    Avg,
}

/// The accumulator of an aggregate function (`Mem.z` of a `MEM_Agg` cell).
enum AggCtx {
    /// Built-in `count()` / `count(x)` (`func.c` `CountCtx`).
    Count { cnt: i64, star: bool },
    /// Built-in `sum(x)` / `total(x)` / `avg(x)` (`func.c` `SumCtx`).
    Sum { ctx: crate::functions::SumCtx, cnt: i64, kind: SumAggKind },
    /// `minmaxStep`: the best value so far
    MinMax { best: Option<Mem>, is_max: bool, coll: Option<Arc<CollRt>> },
    /// An aggregate implemented by the core
    Host(Option<usize>),
    /// A built-in window function of window.c (`struct CallCount`, `NtileCtx`, `LastValueCtx`,
    /// `NthValueCtx`; `alloc`: `sqlite3_aggregate_context(pCtx, nByte>0)` has allocated it)
    Win(Box<WinCtx>),
}

/// The built-in window functions of window.c that are called through `OP_AggStep` /
/// `OP_AggValue` / `OP_AggFinal` (`lead` / `lag` are coded in-line: `noopStepFunc`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WinFn {
    RowNumber,
    DenseRank,
    Rank,
    PercentRank,
    CumeDist,
    Ntile,
    LastValue,
    NthValue,
    FirstValue,
    Noop,
}

/// The accumulator of a window.c function: the fields of its C struct.
#[derive(Debug)]
struct WinCtx {
    f: WinFn,
    alloc: bool,
    /// `CallCount.nValue` (`row_number`: the `i64` itself), `nStep`, `nTotal`
    n_value: i64,
    n_step: i64,
    n_total: i64,
    /// `NtileCtx.nParam`, `iRow` (`nTotal` above)
    n_param: i64,
    i_row: i64,
    /// `LastValueCtx.pVal` / `NthValueCtx.pValue` and `LastValueCtx.nVal`
    val: Option<Mem>,
    n_val: i64,
}

impl WinFn {
    /// The window.c function a built-in `FuncDef` names.
    fn of(func: &FuncDef) -> Option<WinFn> {
        if func.func_flags & (SQLITE_FUNC_BUILTIN | SQLITE_FUNC_WINDOW) != (SQLITE_FUNC_BUILTIN | SQLITE_FUNC_WINDOW) {
            return None;
        }
        Some(match func.name.to_ascii_lowercase().as_str() {
            "row_number" => WinFn::RowNumber,
            "dense_rank" => WinFn::DenseRank,
            "rank" => WinFn::Rank,
            "percent_rank" => WinFn::PercentRank,
            "cume_dist" => WinFn::CumeDist,
            "ntile" => WinFn::Ntile,
            "last_value" => WinFn::LastValue,
            "nth_value" => WinFn::NthValue,
            "first_value" => WinFn::FirstValue,
            "lead" | "lag" => WinFn::Noop,
            _ => return None,
        })
    }
}

impl WinCtx {
    fn new(f: WinFn) -> WinCtx {
        WinCtx { f, alloc: false, n_value: 0, n_step: 0, n_total: 0, n_param: 0, i_row: 0, val: None, n_val: 0 }
    }

    /// `xSFunc` (`inverse == false`) or `xInverse` of the function, `args` = `apArg`.
    /// `Err(message)`: `sqlite3_result_error`.
    fn step(&mut self, inverse: bool, args: &mut [Mem]) -> std::result::Result<(), &'static str> {
        // every step / inverse function asks for sizeof(*p)
        if self.f != WinFn::Noop {
            self.alloc = true;
        }
        match (self.f, inverse) {
            // row_numberStepFunc: (*p)++
            (WinFn::RowNumber, false) => self.n_value += 1,
            // dense_rankStepFunc
            (WinFn::DenseRank, false) => self.n_step = 1,
            // rankStepFunc
            (WinFn::Rank, false) => {
                self.n_step += 1;
                if self.n_value == 0 {
                    self.n_value = self.n_step;
                }
            }
            // percent_rankStepFunc / cume_distStepFunc
            (WinFn::PercentRank | WinFn::CumeDist, false) => self.n_total += 1,
            // percent_rankInvFunc / cume_distInvFunc
            (WinFn::PercentRank | WinFn::CumeDist, true) => self.n_step += 1,
            // ntileStepFunc
            (WinFn::Ntile, false) => {
                let mut err = false;
                if self.n_total == 0 {
                    self.n_param = args.first().map_or(0, Mem::int_value);
                    if self.n_param <= 0 {
                        err = true;
                    }
                }
                self.n_total += 1;
                if err {
                    return Err("argument of ntile must be a positive integer");
                }
            }
            // ntileInvFunc
            (WinFn::Ntile, true) => self.i_row += 1,
            // last_valueStepFunc
            (WinFn::LastValue, false) => {
                self.val = Some(args.first().cloned().unwrap_or_else(Mem::null));
                self.n_val += 1;
            }
            // last_valueInvFunc
            (WinFn::LastValue, true) => {
                self.n_val -= 1;
                if self.n_val == 0 {
                    self.val = None;
                }
            }
            // nth_valueStepFunc
            (WinFn::NthValue, false) => {
                const E: &str = "second argument to nth_value must be a positive integer";
                let Some(a1) = args.get_mut(1) else {
                    return Err(E);
                };
                // sqlite3_value_numeric_type(apArg[1]): a TEXT argument gets numeric affinity in place
                if a1.value_type() == 3 {
                    a1.apply_numeric_affinity(0);
                }
                let i_val = match a1.value_type() {
                    1 => a1.int_value(),
                    2 => {
                        let f = a1.real_value();
                        if sqlite3_real_to_i64(f) as f64 != f {
                            return Err(E);
                        }
                        f as i64
                    }
                    _ => return Err(E),
                };
                if i_val <= 0 {
                    return Err(E);
                }
                self.n_step += 1;
                if i_val == self.n_step {
                    self.val = Some(args[0].clone());
                }
            }
            // first_valueStepFunc
            (WinFn::FirstValue, false) => {
                if self.val.is_none() {
                    self.val = Some(args.first().cloned().unwrap_or_else(Mem::null));
                }
            }
            // noopStepFunc (nth_value / first_value inverse; row_number, dense_rank, rank: never
            // called for an inverse; lead / lag)
            _ => {}
        }
        Ok(())
    }

    /// `xValue` (`finalize == false`) or `xFinalize`: the result (`None`: no result, NULL).
    fn value(&mut self, finalize: bool) -> Option<Mem> {
        let int = |v: i64| {
            let mut m = Mem::null();
            m.set_int64(v);
            Some(m)
        };
        let dbl = |v: f64| {
            let mut m = Mem::null();
            m.set_double(v);
            Some(m)
        };
        match self.f {
            // row_numberValueFunc (also xFinalize)
            WinFn::RowNumber => {
                self.alloc = true;
                int(self.n_value)
            }
            // dense_rankValueFunc
            WinFn::DenseRank => {
                self.alloc = true;
                if self.n_step != 0 {
                    self.n_value += 1;
                    self.n_step = 0;
                }
                int(self.n_value)
            }
            // rankValueFunc
            WinFn::Rank => {
                self.alloc = true;
                let v = self.n_value;
                self.n_value = 0;
                int(v)
            }
            // percent_rankValueFunc (= percent_rankFinalizeFunc)
            WinFn::PercentRank => {
                self.alloc = true;
                self.n_value = self.n_step;
                if self.n_total > 1 {
                    dbl(self.n_value as f64 / (self.n_total - 1) as f64)
                } else {
                    dbl(0.0)
                }
            }
            // cume_distValueFunc: sqlite3_aggregate_context(pCtx, 0)
            WinFn::CumeDist => {
                if self.alloc {
                    dbl(self.n_step as f64 / self.n_total as f64)
                } else {
                    None
                }
            }
            // ntileValueFunc (= ntileFinalizeFunc)
            WinFn::Ntile => {
                self.alloc = true;
                if self.n_param <= 0 {
                    return None;
                }
                let n_size = self.n_total / self.n_param;
                if n_size == 0 {
                    int(self.i_row + 1)
                } else {
                    let n_large = self.n_total - self.n_param * n_size;
                    let i_small = n_large * (n_size + 1);
                    let i_row = self.i_row;
                    if i_row < i_small {
                        int(1 + i_row / (n_size + 1))
                    } else {
                        int(1 + n_large + (i_row - i_small) / n_size)
                    }
                }
            }
            WinFn::LastValue => {
                if finalize {
                    // last_valueFinalizeFunc
                    self.alloc = true;
                    self.val.take()
                } else if self.alloc {
                    // last_valueValueFunc: sqlite3_aggregate_context(pCtx, 0)
                    self.val.clone()
                } else {
                    None
                }
            }
            WinFn::NthValue => {
                if finalize {
                    // nth_valueFinalizeFunc: sqlite3_aggregate_context(pCtx, 0)
                    if self.alloc { self.val.take() } else { None }
                } else {
                    // noopValueFunc
                    None
                }
            }
            WinFn::FirstValue => {
                if finalize {
                    // first_valueFinalizeFunc
                    self.alloc = true;
                    self.val.take()
                } else {
                    None
                }
            }
            WinFn::Noop => None,
        }
    }
}

/// Per-instruction operands and state owned by the virtual machine.
#[derive(Clone, Default)]
enum OpRt {
    #[default]
    None,
    Coll(Arc<CollRt>),
    KeyInfo(Arc<KeyInfoRt>),
    LimitTextString8(Arc<Vec<u8>>),
    LimitTextString(Arc<Vec<u8>>),
}

/// The run time of a trigger sub-program kept in the register `P3` of its `OP_Program`
/// between invocations (`pRt`: a `MEM_Blob` whose `z` is the `VdbeFrame` with
/// `VdbeFrameMem(pFrame)` and the cursor slots behind it).
struct FrameRt {
    a_mem: Vec<Mem>,
    ap_csr: Vec<Option<Box<VdbeCursor>>>,
    a_agg: Vec<Option<AggCtx>>,
    a_rowset: Vec<Option<Box<RowSet>>>,
    a_frame: Vec<Option<Box<FrameRt>>>,
}

/// `struct VdbeFrame` while its sub-program runs: what `OP_Program` saved of the parent
/// (`pFrame->aMem`, `apCsr`, `aOp`, `pc`, `token`, `lastRowid`, `nChange`, `nDbChange`) and
/// the parent's side tables and bound operands.
struct VdbeFrame {
    /// `pFrame->aOp`: the parent's program (`None`: the main program)
    parent_sub: Option<Arc<SubProgram>>,
    a_mem: Vec<Mem>,
    ap_csr: Vec<Option<Box<VdbeCursor>>>,
    a_agg: Vec<Option<AggCtx>>,
    a_rowset: Vec<Option<Box<RowSet>>>,
    function_aux_data: FunctionAuxDataStore,
    a_frame: Vec<Option<Box<FrameRt>>>,
    rt: Vec<OpRt>,
    once: Vec<i32>,
    /// `pFrame->pc`: address of the `OP_Program`, with its `P1`, `P2` and `P3`
    pc: usize,
    prog_p1: i32,
    prog_p2: i32,
    reg: usize,
    /// `pFrame->token`
    token: u64,
    /// The sub-program the frame runs (its bound operands go back to the cache at the end)
    sub: Arc<SubProgram>,
    /// `pFrame->lastRowid`, `pFrame->nChange`, `pFrame->nDbChange`
    last_rowid: i64,
    n_change: i64,
    n_db_change: i64,
}

/// A running statement (`struct Vdbe` in `VDBE_RUN_STATE`).
pub struct Vdbe {
    /// The program (`aOp`)
    pub prog: Arc<Program>,
    /// Budget shares for the `Vdbe` runtime containers (`Vdbe`, `aMem`, `apCsr`, `aVar`, `rt`,
    /// `sqlite3VdbeMakeReady`, vdbeaux.c:2257), charged separately as in C; returned on drop.
    mem_guards: Vec<sqliters_types::membudget::MemGuard>,
    /// `pBt->pTmpSpace` / `pBt->nPreformatSize` after `OP_RowCell`
    /// (`sqlite3BtreeTransferRow`): the payload of the source cell, which the next
    /// `OP_Insert` / `OP_IdxInsert` with `OPFLAG_PREFORMAT` inserts.
    preformat_cell: Vec<u8>,
    /// `aMem[]`
    pub a_mem: Vec<Mem>,
    /// `apCsr[]`
    ap_csr: Vec<Option<Box<VdbeCursor>>>,
    /// `aVar[]`
    pub a_var: Vec<Mem>,
    /// `pc`
    pub pc: i32,
    /// `cacheCtr`
    cache_ctr: u32,
    /// `pResultRow`: first register of the row `OP_ResultRow` produced, and its size
    result_row: (usize, usize),
    /// `aOp[0].p1` (run counter of `OP_Init`) and the `p1` of every `OP_Once`
    init_p1: i32,
    once: Vec<i32>,
    /// `aCounter[]`
    pub a_counter: [u32; 9],
    /// Ephemeral b-trees
    ephem: Vec<Option<EphemBt>>,
    /// Aggregate accumulators and row sets, by register
    a_agg: Vec<Option<AggCtx>>,
    a_rowset: Vec<Option<Box<RowSet>>>,
    function_aux_data: FunctionAuxDataStore,
    /// P4 operands bound to the connection, by address
    rt: Vec<OpRt>,
    rt_ready: bool,
    /// The first comparison failure from the checked application sort.
    sort_callback_error: Option<SortCallbackError>,
    /// The program itself raised SQLITE_SCHEMA (vdbe.c OP_Transaction:4376 `rc = SQLITE_SCHEMA`,
    /// 9727 `abort_due_to_expired`), as opposed to a callback (application function) returning
    /// that code: `sqlite3_step` treats both alike once `p->rc` is SQLITE_SCHEMA, the Rust
    /// caller needs the origin only to know that the schema was reset by the opcode.
    schema_mismatch: bool,
    /// Whether `open_vtab_stmt_savepoint` has run for this execution (`p->iStatement != 0`).
    vtab_stmt_sp_opened: bool,
    /// Scratch buffers
    scratch: Vec<u8>,
    unpack_scratch: Vec<Mem>,
    u_temp: Vec<u32>,
    /// `minWriteFileFormat`
    min_write_file_format: u8,
    /// The statement has halted (`VDBE_HALT_STATE`).
    pub halted: bool,
    /// `nChange`: rows changed by the statement so far (`OPFLAG_NCHANGE`)
    pub n_change: i64,
    /// `expired==1`: `sqlite3ExpirePreparedStatements(db, 0)` ran while the statement was
    /// running.
    pub expired: bool,
    /// `expired==2` set by the current statement's OP_Expire P2=1.
    pub expired_on_reset: bool,
    /// For the host: its expiry sequence number when the execution started.
    pub expire_seq: u64,
    /// `rewind` ran: the first `exec` records the host's expiry stamp in `expire_stamp`.
    expire_stamp_unset: bool,
    expire_stamp: u64,
    writer_expire_stamp: u64,
    /// `Vdbe.enc` (`vdbeInt.h:522`, `vdbeapi.c:896`, trunk `4d0c238`): text encoding captured
    /// when the statement starts running (`VDBE_RUN_STATE`).
    pub enc: TextEncoding,
    /// Executed instructions (`nVmStep`)
    pub n_vm_step: u64,
    /// `nVmStep`, `nProgressLimit` and `db->nProgressOps` of the running `sqlite3VdbeExec` call
    call_steps: u64,
    progress_limit: u64,
    progress_ops: u64,
    /// Opcode trace: address of the instruction being executed
    tr_pc: usize,
    /// Address of the instruction being executed (kept for error reports)
    err_pc: usize,
    /// Trigger frames: `p->pFrame` chain (innermost last), `p->nFrame == frames.len()`
    frames: Vec<VdbeFrame>,
    /// The sub-program being run (`p->aOp` of the innermost frame), `None`: the main program
    cur_sub: Option<Arc<SubProgram>>,
    /// Frame registers of the current `aMem` (`pRt` of `OP_Program`), by register
    a_frame: Vec<Option<Box<FrameRt>>>,
    /// Bound P4 operands of the sub-programs that are not running, by sub-program address
    sub_rt: Vec<(usize, Vec<OpRt>)>,
    /// `nFkConstraint`: immediate foreign key violations of the statement
    pub n_fk_constraint: i64,
    /// Last immediate foreign-key violation description (`x-detailed-fk-errors`).
    #[cfg(feature = "x-detailed-fk-errors")]
    pub last_fk_detail: Option<String>,
    /// Per-execution counters for `x-resource-governor` (K10-2).
    #[cfg(feature = "x-resource-governor")]
    gov_steps: u64,
    #[cfg(feature = "x-resource-governor")]
    gov_rows: u64,
    #[cfg(feature = "x-resource-governor")]
    gov_started: Option<std::time::Instant>,
    #[cfg(feature = "x-resource-governor")]
    gov_mem_baseline: usize,
    /// Opcode trace: the statement text (printed again at the `OP_Init` of a sub-program)
    tr_sql: String,
    /// Opcode trace: print every register as `U` (unused: C prints the last instruction of a
    /// halted statement after `releaseMemArray`, which leaves a register `MEM_Undefined` only
    /// when it holds a heap buffer — `szMalloc`, which the machine does not model; the
    /// comparison tools mask the registers of that line instead)
    tr_undef: bool,
    /// The last error left the statement running (`goto vdbe_return` without
    /// `sqlite3VdbeHalt`): `SQLITE_BUSY` of `OP_Transaction` / `OP_AutoCommit` /
    /// `OP_Savepoint` (`p->pc` is the instruction to repeat) or a deferred foreign key
    /// violation found by `OP_AutoCommit` / `OP_Savepoint`.
    pub not_halted: bool,
    /// `resetSchemaOnFault`: `iDb+1` once an `OP_Destroy` of this step moved a root page;
    /// an error then resets that schema.
    reset_schema_on_fault: usize,
    /// `p->rc` of a statement the machine halted itself after its transaction failed to
    /// commit (`OP_AutoCommit`, `OP_Savepoint` RELEASE).
    pub halt_rc: Option<SqliteError>,
    /// Registers that hold a `ValueList` of `OP_VInitIn`, and the cursor of its values
    value_lists: Vec<(usize, usize)>,
}

/// The first field of index record `key` (`sqlite3_vtab_in_first`: `sqlite3VdbeMemFromBtree`
/// and `sqlite3VdbeSerialGet` of the first column).
fn sqliters_vdbe_record_first(ki: &KeyInfoRt, key: &[u8]) -> Value {
    let mems = crate::vdbeaux_rt::sqlite3_vdbe_record_unpack(ki, key, 1);
    mems.first().map_or(Value::Null, Mem::to_value)
}

#[cold]
fn internal(msg: &str) -> SqliteError {
    SqliteError::new(ErrorCode::Internal, format!("vdbe: {msg}"))
}

/// `abort_due_to_schema_busy` (vdbe.c:9735-9740).
#[cold]
fn schema_busy() -> SqliteError {
    SqliteError::new(
        ErrorCode::Error,
        "cannot change the schema while another statement is being prepared",
    )
}

fn locked_abort() -> SqliteError {
    let mut e = SqliteError::new(ErrorCode::Locked, ErrorCode::Locked.as_str());
    e.conflict_effect = ConflictResolutionEffect::Abort;
    e
}

/// `vdbeFkError(p)` (prepared with `SQLITE_PREPARE_SAVESQL`): `SQLITE_CONSTRAINT_FOREIGNKEY`,
/// `errorAction = OE_Abort`.
#[cold]
pub fn fk_error() -> SqliteError {
    fk_error_with_detail(None)
}

#[cold]
fn fk_error_with_detail(detail: Option<&str>) -> SqliteError {
    let msg = match detail {
        Some(d) if !d.is_empty() => format!("FOREIGN KEY constraint failed: {d}"),
        _ => "FOREIGN KEY constraint failed".to_owned(),
    };
    let mut e = SqliteError::with_extended(787, msg);
    e.code = ErrorCode::Constraint;
    e.conflict_effect = ConflictResolutionEffect::Abort;
    e
}

#[cold]
fn too_big() -> SqliteError {
    SqliteError::new(ErrorCode::TooBig, "string or blob too big")
}

/// `sqlite3LogEst`
fn sqlite3_log_est(mut x: u64) -> i16 {
    const A: [i16; 8] = [0, 2, 3, 5, 6, 7, 8, 9];
    let mut y: i16 = 40;
    if x < 8 {
        if x < 2 {
            return 0;
        }
        while x < 8 {
            y -= 10;
            x <<= 1;
        }
    } else {
        let i = 60 - x.leading_zeros() as i16;
        y += i * 10;
        x >>= i;
    }
    A[(x & 7) as usize] + y - 10
}

/// The reason why the machine does not run `prog` (`None`: every opcode is ported).
pub fn unsupported_reason(prog: &Program) -> Option<String> {
    unsupported(prog, false, ReadKeyScope::Utf8, None, false)
}

/// [`unsupported_reason`] for a program that writes (`OP_Transaction` with `P2!=0`, the
/// write opcodes).
pub fn unsupported_reason_write(prog: &Program) -> Option<String> {
    unsupported(prog, true, ReadKeyScope::Utf8, None, false)
}

/// Physical MAIN keys of a separately checked foreign-key action program.
pub fn unsupported_reason_fk_action_write(prog: &Program, encoding: u8) -> Option<String> {
    unsupported(prog, true, ReadKeyScope::ForeignKeyWrite, Some(encoding), true)
}

/// Physical and ephemeral keys of a checked `RETURNING` DML program across UTF-8 and UTF-16.
pub fn unsupported_reason_returning_write(prog: &Program, encoding: u8) -> Option<String> {
    unsupported(prog, true, ReadKeyScope::ReturningWrite, Some(encoding), true)
}

/// Allow BINARY UTF-16 sorter keys for the checked mapped and row CASE reads.
pub fn unsupported_reason_mapped_read(prog: &Program) -> Option<String> {
    unsupported(prog, false, ReadKeyScope::BinarySorter, None, false)
}

/// Keys a checked row CASE read can use in the database's encoding.
pub fn unsupported_reason_row_case_read(
    prog: &Program, grouped: bool, distinct: bool, builtin_collations: bool, encoding: u8,
) -> Option<String> {
    let key_scope = if grouped && builtin_collations {
        ReadKeyScope::BuiltinGroup
    } else if grouped {
        ReadKeyScope::BinaryGroup
    } else if distinct && builtin_collations {
        ReadKeyScope::BuiltinDistinct
    } else if distinct {
        ReadKeyScope::BinaryDistinct
    } else {
        ReadKeyScope::BinarySorter
    };
    let row_case_encoding = (prog.read_only
        && matches!(encoding, crate::vdbeaux::SQLITE_UTF16LE | crate::vdbeaux::SQLITE_UTF16BE))
        .then_some(encoding);
    unsupported(prog, false, key_scope, row_case_encoding, builtin_collations)
}



fn in_list_value_output(value: &VdbeOp) -> Option<i32> {
    match value.opcode {
        OP_Integer | OP_Int64 | OP_Real | OP_String8 | OP_String | OP_Null | OP_Blob | OP_Variable => Some(value.p2),
        OP_Add | OP_Subtract | OP_Multiply | OP_Divide | OP_Remainder
            if value.p4 == P4::NotUsed && value.p5 == 0 => Some(value.p3),
        _ => None,
    }
}

fn stores_integer_set_record(record: &VdbeOp, insert: &VdbeOp, cursor: i32, output: i32) -> bool {
    output == record.p1 && record.opcode == OP_MakeRecord && record.p2 == 1 && record.p5 == 0
        && matches!(&record.p4, P4::Dynamic(affinity) if affinity.as_slice() == [SQLITE_AFF_INTEGER])
        && insert.opcode == OP_IdxInsert && insert.p1 == cursor && insert.p2 == record.p3
        && insert.p3 == record.p1 && insert.p4 == P4::Int32(1) && insert.p5 == 0
}

/// Multi-row VALUES may produce the IN set from a single-column coroutine.
/// Each yield supplies the register copied into the ordinary set record.
fn constant_values_set(
    ops: &[VdbeOp], entries: &[VdbeOp], open: usize, ret: usize, cursor: i32,
) -> bool {
    let [init, read, copy, record, insert, repeat] = entries else { return false };
    if init.opcode != OP_InitCoroutine || init.p2 != 0
        || read.opcode != OP_Yield || read.p1 != init.p1 || read.p2 as usize != ret - 1 || read.p5 != 0
        || copy.opcode != OP_Copy || copy.p3 != 0 || copy.p5 != 2
        || !stores_integer_set_record(record, insert, cursor, copy.p2)
        || repeat.opcode != OP_Goto || repeat.p2 as usize != open + 2
    {
        return false;
    }
    let Ok(entry) = usize::try_from(init.p3) else { return false };
    let Some(first) = entry.checked_sub(1).and_then(|i| ops.get(i)) else { return false };
    if first.opcode != OP_InitCoroutine || first.p1 != init.p1 || first.p3 != init.p3 {
        return false;
    }
    let Some(end) = usize::try_from(first.p2).ok().and_then(|i| i.checked_sub(1)) else {
        return false;
    };
    if end >= open || !ops.get(end).is_some_and(|op| op.opcode == OP_EndCoroutine && op.p1 == init.p1) {
        return false;
    }
    ops.get(entry..end).is_some_and(|rows| {
        !rows.is_empty() && rows.len() % 2 == 0 && rows.chunks_exact(2).all(|row| {
            let [value, yield_row] = row else { return false };
            in_list_value_output(value) == Some(copy.p1) && yield_row.opcode == OP_Yield
                && yield_row.p1 == init.p1 && yield_row.p2 == 0 && yield_row.p5 == 0
        })
    })
}



fn fifo_duplicate_producer(ops: &[VdbeOp], probe: usize, width: i32, queue: i32) -> bool {
    let Some([record, found, index, rowid, insert]) = probe.checked_sub(1)
        .and_then(|start| ops.get(start..probe + 4)) else {
        return false;
    };
    record.opcode == OP_MakeRecord && record.p2 == width && record.p3 == found.p3
        && record.p4 == P4::NotUsed && record.p5 == 0
        && found.p2 as usize == probe + 4 && found.p4 == P4::Int32(0) && found.p5 == 0
        && index.opcode == OP_IdxInsert && index.p1 == found.p1 && index.p2 == record.p3
        && index.p3 == record.p1 && index.p4 == P4::Int32(width) && index.p5 == 0
        && rowid.opcode == OP_NewRowid && rowid.p1 == queue && rowid.p3 == 0 && rowid.p5 == 0
        && insert.opcode == OP_Insert && insert.p1 == queue && insert.p2 == record.p3
        && insert.p3 == rowid.p2 && insert.p4 == P4::NotUsed && insert.p5 == OPFLAG_APPEND
}


fn priority_queue_producer(
    ops: &[VdbeOp], index: usize, insert: &VdbeOp, order: usize,
    columns: i32, distinct: Option<&VdbeOp>,
) -> bool {
    let Some(prefix) = index.checked_sub(order + 3 + usize::from(distinct.is_some()))
        .and_then(|start| ops.get(start..index)) else {
        return false;
    };
    let [start @ .., sequence, packed] = prefix else {
        return false;
    };
    let offset = usize::from(distinct.is_some());
    let row = &start[0];
    let sort_base = packed.p1;
    let width = order as i32 + 2;
    if row.opcode != OP_MakeRecord || row.p2 != columns || row.p4 != P4::NotUsed
        || row.p3 != sort_base + width - 1 || row.p5 != 0
        || sequence.opcode != OP_Sequence || sequence.p1 != insert.p1 || sequence.p2 != sort_base + width - 2
        || packed.opcode != OP_MakeRecord || packed.p2 != width || packed.p4 != P4::NotUsed || packed.p5 != 0
        || insert.p2 != packed.p3 || insert.p3 != sort_base || insert.p4 != P4::Int32(width) || insert.p5 != 0
    {
        return false;
    }
    if let Some(seen) = distinct {
        let Some(found) = index.checked_sub(prefix.len() + 1).and_then(|i| ops.get(i)) else {
            return false;
        };
        let remember = &start[1];
        if found.opcode != OP_Found || found.p1 != seen.p1 || found.p3 != row.p1
            || found.p4 != P4::Int32(columns) || found.p5 != 0
            || usize::try_from(found.p2).ok() != Some(index + 1)
            || remember.opcode != OP_IdxInsert || remember.p1 != seen.p1 || remember.p2 != row.p3
            || remember.p3 != 0 || remember.p4 != P4::NotUsed || remember.p5 != OPFLAG_USESEEKRESULT
        {
            return false;
        }
    }
    start[1 + offset..].iter().enumerate().all(|(i, copy)| {
        copy.opcode == OP_SCopy && (row.p1..row.p1 + columns).contains(&copy.p1)
            && copy.p2 == sort_base + i as i32
    })
}


fn ordered_limit_index(prog: &Program, open: &VdbeOp, key: &KeyInfo) -> bool {
    let order_width = i32::from(key.n_key_field);
    let record_width = i32::from(key.n_all_field);
    if open.opcode != OP_OpenEphemeral || open.p2 != record_width || open.p3 != 0
        || open.p5 != 0 || order_width == 0 || record_width <= order_width
        || key.a_coll.len() != record_width as usize
    {
        return false;
    }
    let cursor = open.p1;
    let Some(key_base) = prog.a_op.windows(5).find_map(|ops| {
        let [seq, limited, last, compare, delete] = ops else { return None };
        (seq.opcode == OP_Sequence && seq.p1 == cursor
            && limited.opcode == OP_IfNotZero
            && last.opcode == OP_Last && last.p1 == cursor && last.p2 == 0
            && compare.opcode == OP_IdxLE && compare.p1 == cursor && compare.p4 == P4::Int32(order_width)
            && seq.p2 == compare.p3 + order_width
            && delete.opcode == OP_Delete && delete.p1 == cursor && delete.p2 == 0 && delete.p5 == 0)
            .then_some(compare.p3)
    }) else {
        return false;
    };
    // A result column already present in ORDER BY is stored only once, so
    // the record can occupy fewer fields than the cursor declaration.
    let stores_records = prog.a_op.windows(2).any(|ops| {
        let [record, insert] = ops else { return false };
        record.opcode == OP_MakeRecord && record.p1 == key_base
            && (order_width + 1..=record_width).contains(&record.p2)
            && matches!(record.p4, P4::NotUsed)
            && insert.opcode == OP_IdxInsert && insert.p1 == cursor && insert.p5 == 0
            && insert.p2 == record.p3 && insert.p3 == record.p1 && insert.p4 == P4::Int32(record.p2)
    });
    stores_records
        && prog.a_op.iter().any(|op| op.opcode == OP_Sort && op.p1 == cursor)
}

fn matches_application_order_collation(coll: &CollSeq, name: &str, key_encoding: u8) -> bool {
    // NOCASE and RTRIM have a UTF-8 slot even when the key is UTF-16.
    // Other application collations are tagged with the key encoding by the generator.
    let encoding = if name.eq_ignore_ascii_case("NOCASE") || name.eq_ignore_ascii_case("RTRIM") {
        crate::vdbeaux::SQLITE_UTF8
    } else {
        key_encoding
    };
    coll.name.eq_ignore_ascii_case(name) && coll.enc == encoding
}

/// The collations before the primary-key terms in a verified ORDER BY.
#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct ApplicationSortCollations<'a> {
    pub first: &'a str,
    pub second: Option<&'a str>,
    pub stock: Option<(usize, &'a str)>,
}

impl<'a> ApplicationSortCollations<'a> {
    pub fn count(self) -> usize {
        1 + usize::from(self.second.is_some()) + usize::from(self.stock.is_some())
    }

    fn at(self, index: usize) -> &'a str {
        let index = match self.stock {
            Some((slot, name)) if slot == index => return name,
            Some((slot, _)) if slot < index => index - 1,
            _ => index,
        };
        match index {
            0 => self.first,
            1 => self.second.unwrap_or("BINARY"),
            _ => "BINARY",
        }
    }
}

/// Validate the cursor and key that can call an application comparator.
#[doc(hidden)]
pub fn custom_limit_sort_open(prog: &Program, collations: ApplicationSortCollations<'_>, enc: u8) -> Option<usize> {
    let mut opens = prog.a_op.iter().enumerate().filter(|(_, op)| op.opcode == OP_OpenEphemeral);
    let (pc, op) = opens.next()?;
    let P4::KeyInfo(key) = &op.p4 else { return None };
    let count = collations.count();
    (opens.next().is_none() && key.enc == enc && ordered_limit_index(prog, op, key)
        && usize::from(key.n_key_field) >= count
        && key.a_coll[..count].iter().enumerate().all(|(index, field)| field.as_deref().is_some_and(|coll| {
            matches_application_order_collation(coll, collations.at(index), key.enc)
        }))
        && key.a_coll[count..].iter().flatten().all(|coll| {
            coll.name.eq_ignore_ascii_case("BINARY") && coll.enc == key.enc
        }))
        .then_some(pc)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadKeyScope {
    Utf8,
    BinarySorter,
    BinaryGroup,
    BuiltinGroup,
    BinaryDistinct,
    BuiltinDistinct,
    ForeignKeyWrite,
    ReturningWrite,
}


fn builtin_read_key_collation(coll: &CollSeq, key_encoding: u8) -> bool {
    (coll.name.eq_ignore_ascii_case("BINARY") && coll.enc == key_encoding)
        || ((coll.name.eq_ignore_ascii_case("NOCASE") || coll.name.eq_ignore_ascii_case("RTRIM"))
            && coll.enc == crate::vdbeaux::SQLITE_UTF8)
}

/// ORDER BY puts only its ordering terms in the key prefix. The remaining
/// fields are sequence or result data, with default flags and no collation.
fn builtin_order_key(key: &KeyInfo) -> bool {
    ordinary_order_key(key, |_, coll| builtin_read_key_collation(coll, key.enc))
}

fn application_order_key(key: &KeyInfo, collations: ApplicationSortCollations<'_>) -> bool {
    usize::from(key.n_key_field) >= collations.count()
        && ordinary_order_key(key, |index, coll| {
            matches_application_order_collation(coll, collations.at(index), key.enc)
        })
}

fn ordinary_order_key(key: &KeyInfo, collation: impl Fn(usize, &CollSeq) -> bool) -> bool {
    let width = usize::from(key.n_key_field);
    let fields = usize::from(key.n_all_field);
    width > 0 && width < fields
        && key.a_coll.len() == fields && key.a_sort_flags.len() == fields
        && key.a_coll[..width].iter().enumerate().all(|(index, field)| field.as_deref()
            .is_some_and(|coll| collation(index, coll)))
        && key.a_coll[width..].iter().all(Option::is_none)
        && key.a_sort_flags[..width].iter().all(|&flag| flag & !(KEYINFO_ORDER_DESC | KEYINFO_ORDER_BIGNULL) == 0)
        && key.a_sort_flags[width..].iter().all(|&flag| flag == 0)
}

/// A complete ORDER BY sorter writes packed records and reads each one
/// through its paired pseudo cursor. Block sorts have a ResetSorter.
fn builtin_order_sorter(prog: &Program, open: &VdbeOp, key: &KeyInfo) -> bool {
    builtin_order_key(key) && complete_order_sorter(prog, open, key)
}

fn complete_order_sorter(prog: &Program, open: &VdbeOp, key: &KeyInfo) -> bool {
    if open.opcode != OP_SorterOpen || open.p3 != 0 || open.p5 != 0
        || open.p2 != i32::from(key.n_all_field)
    {
        return false;
    }
    let cursor = open.p1;
    if prog.a_op.iter().any(|op| op.p1 == cursor && matches!(op.opcode, OP_ResetSorter | OP_SequenceTest)) {
        return false;
    }
    let stores_records = prog.a_op.windows(2).any(|ops| {
        let [record, insert] = ops else { return false };
        record.opcode == OP_MakeRecord && record.p4 == P4::NotUsed
            && (i32::from(key.n_key_field)..=open.p2).contains(&record.p2)
            && insert.opcode == OP_SorterInsert && insert.p1 == cursor && insert.p2 == record.p3
            && insert.p3 == record.p1 && insert.p4 == P4::Int32(record.p2) && insert.p5 == 0
    });
    stores_records && prog.a_op.windows(3).enumerate().any(|(index, ops)| {
        let [pseudo, sort, data] = ops else { return false };
        pseudo.opcode == OP_OpenPseudo && pseudo.p1 == data.p3 && pseudo.p2 == data.p2
            && sort.opcode == OP_SorterSort && sort.p1 == cursor
            && data.opcode == OP_SorterData && data.p1 == cursor
            && prog.a_op.iter().any(|next| {
                next.opcode == OP_SorterNext && next.p1 == cursor
                    && usize::try_from(next.p2).ok() == Some(index + 2)
            })
    })
}

/// Instructions for an integer-affinity threshold on an already checked table scan.
#[doc(hidden)]
pub fn is_integer_order_filter_op(op: &VdbeOp, table: &VdbeOp, encoding: u8) -> bool {
    match op.opcode {
        OP_Integer | OP_Int64 | OP_Variable => op.p2 > 0 && op.p5 == 0,
        OP_IsNull => op.p1 > 0 && op.p2 > 0 && op.p5 == 0,
        OP_Affinity => op.p1 > 0 && op.p2 == 1 && op.p5 == 0
            && matches!(&op.p4, P4::Dynamic(affinity)
                if affinity.as_slice() == [SQLITE_AFF_NUMERIC] || affinity.as_slice() == [SQLITE_AFF_INTEGER]),
        OP_Lt | OP_Le | OP_Gt | OP_Ge => {
            op.p1 > 0 && op.p2 > 0 && op.p3 > 0
                && match &op.p4 {
                    P4::NotUsed => matches!(table.p4, P4::Int32(_))
                        && op.p5 == (u16::from(SQLITE_AFF_NUMERIC) | SQLITE_JUMPIFNULL),
                    P4::CollSeq(coll) => coll.enc == encoding && coll.name.eq_ignore_ascii_case("BINARY")
                        && op.p5 == (u16::from(SQLITE_AFF_INTEGER) | SQLITE_JUMPIFNULL),
                    _ => false,
                }
        }
        OP_SeekGE | OP_SeekGT => op.p1 == table.p1 && op.p2 > 0 && op.p3 > 0 && op.p5 == 0
            && match table.p4 {
                P4::Int32(_) => op.p4 == P4::NotUsed,
                P4::KeyInfo(_) => op.p4 == P4::Int32(1),
                _ => false,
            },
        OP_IdxGE | OP_IdxGT => op.p1 == table.p1 && op.p2 > 0 && op.p3 > 0 && op.p5 == 0
            && matches!(table.p4, P4::KeyInfo(_)) && op.p4 == P4::Int32(1),
        _ => false,
    }
}

/// One main table scan with a validated total order.
fn worker_order_sorter(
    prog: &Program,
    open: &VdbeOp,
    key: &KeyInfo,
    encoding: u8,
    application_collations: Option<ApplicationSortCollations<'_>>,
    has_integer_filter: bool,
    has_table_key: impl FnOnce(&VdbeOp, &[VdbeOp]) -> bool,
    has_collation: impl FnOnce(&str) -> bool,
) -> bool {
    let valid_order = application_collations.map_or_else(
        || builtin_order_sorter(prog, open, key),
        |names| application_order_key(key, names) && complete_order_sorter(prog, open, key),
    );
    if !prog.read_only || prog.btree_mask != 1 || !prog.p_program.is_empty()
        || !valid_order
        || !matches!(key.enc, 1..=3)
    {
        return false;
    }
    let binary_order = key.a_coll.iter().flatten().all(|coll| coll.name.eq_ignore_ascii_case("BINARY"));
    let application_count = application_collations.map_or(1, ApplicationSortCollations::count);
    if !binary_order {
        // The verified ordering fields precede the native BINARY tie breaker.
        let Some((prefix, tail)) = key.a_coll[..usize::from(key.n_key_field)].split_at_checked(application_count) else {
            return false;
        };
        if key.enc != encoding || tail.is_empty()
            || !tail.iter().all(|field| field.as_deref().is_some_and(|coll| coll.name.eq_ignore_ascii_case("BINARY")))
            || (application_collations.is_none()
                && (tail.len() != 1 || !prefix[0].as_deref().is_some_and(|coll| {
                    !coll.name.eq_ignore_ascii_case("BINARY") && has_collation(&coll.name)
                })))
        {
            return false;
        }
    }
    let mut table_reads = prog.a_op.iter().filter(|op| op.opcode == OP_OpenRead);
    let Some(table) = table_reads.next() else { return false };
    if table_reads.next().is_some() || table.p3 != 0 {
        return false;
    }
    match &table.p4 {
        P4::Int32(_) => {}
        P4::KeyInfo(primary) if primary.enc == key.enc => {}
        _ => return false,
    }
    let mut pseudo_reads = prog.a_op.iter().filter(|op| op.opcode == OP_OpenPseudo);
    let Some(pseudo) = pseudo_reads.next() else { return false };
    if pseudo_reads.next().is_some()
        || [open.p1, pseudo.p1].contains(&table.p1) || open.p1 == pseudo.p1
    {
        return false;
    }
    let cursor = open.p1;
    if !prog.a_op.iter().all(|op| match op.opcode {
        OP_Init | OP_MakeRecord | OP_ResultRow | OP_Goto | OP_Halt
        | OP_OpenRead | OP_OpenPseudo => true,
        OP_Transaction => op.p1 == 0 && op.p2 == 0,
        OP_Rewind | OP_Rowid | OP_Next => op.p1 == table.p1,
        OP_Column => op.p1 == table.p1 || op.p1 == pseudo.p1,
        OP_SorterOpen => op.p1 == cursor,
        OP_SorterInsert | OP_SorterSort | OP_SorterNext => op.p1 == cursor,
        OP_SorterData => op.p1 == cursor && op.p3 == pseudo.p1,
        _ => has_integer_filter && is_integer_order_filter_op(op, table, encoding),
    }) {
        return false;
    }
    let width = usize::from(key.n_key_field);
    let mut inserts = prog.a_op.windows(width + 2)
        .filter(|ops| ops[width + 1].opcode == OP_SorterInsert);
    let Some([keys @ .., record, _]) = inserts.next() else { return false };
    let rowid_index = keys.iter().position(|source| source.opcode == OP_Rowid);
    let verified_schema = prog.a_op.first().filter(|op| op.opcode == OP_Init)
        .and_then(|op| prog.a_op.get(op.p2 as usize))
        .is_some_and(|op| op.opcode == OP_Transaction && op.p1 == 0 && op.p2 == 0 && op.p5 == 1);
    inserts.next().is_none()
        && record.opcode == OP_MakeRecord
        && keys.iter().enumerate().all(|(index, source)| {
            if source.p1 != table.p1 {
                return false;
            }
            let Some(register) = record.p1.checked_add(index as i32) else { return false };
            match source.opcode {
                OP_Rowid => Some(index) == rowid_index && source.p2 == register,
                OP_Column => source.p3 == register && keys[..index].iter().all(|prior| {
                    prior.opcode != OP_Column || prior.p2 != source.p2
                }),
                _ => false,
            }
        })
        && prog.a_op.iter().filter(|op| op.opcode == OP_SorterOpen).count() == 1
        && if let Some(index) = rowid_index {
            width >= 2 && matches!(table.p4, P4::Int32(_)) && (binary_order || index == width - 1)
        } else {
            verified_schema && record.p5 == 0 && keys.iter().all(|op| op.p5 == 0)
                && (if binary_order && application_collations.is_none() {
                    has_table_key(table, keys)
                } else {
                    application_collations.is_some() && matches!(table.p4, P4::KeyInfo(_))
                        && has_table_key(table, &keys[application_count..])
                })
        }
}

/// Check the same worker-sort shape before admitting statement execution.
#[doc(hidden)]
pub fn is_worker_sort(prog: &Program, encoding: TextEncoding) -> bool {
    is_worker_sort_with_declared_unique_key(prog, encoding, |_, _| false)
}

#[doc(hidden)]
pub fn is_worker_sort_with_declared_unique_key(
    prog: &Program,
    encoding: TextEncoding,
    has_declared_unique_key: impl Fn(u32, &[VdbeOp]) -> bool,
) -> bool {
    is_worker_sort_with_table_key(prog, encoding, |read, keys| {
        matches!(read.p4, P4::Int32(_))
            && u32::try_from(read.p2).ok().is_some_and(|root| has_declared_unique_key(root, keys))
    })
}

#[doc(hidden)]
pub fn is_worker_sort_with_table_key(
    prog: &Program,
    encoding: TextEncoding,
    has_table_key: impl Fn(&VdbeOp, &[VdbeOp]) -> bool,
) -> bool {
    is_worker_sort_with_collations(prog, encoding, has_table_key, |_| false)
}

#[doc(hidden)]
pub fn is_worker_sort_with_collations(
    prog: &Program,
    encoding: TextEncoding,
    has_table_key: impl Fn(&VdbeOp, &[VdbeOp]) -> bool,
    has_stock_collation: impl Fn(&str) -> bool,
) -> bool {
    prog.a_op.iter().any(|op| {
        matches!(&op.p4, P4::KeyInfo(key)
            if key.enc == encoding as u8 && worker_order_sorter(
                prog, op, key, encoding as u8, None, false, &has_table_key, &has_stock_collation))
    })
}

/// Validate a private application sort with the rowid or primary key as its tie breaker.
#[doc(hidden)]
pub fn is_worker_sort_with_named_collation(
    prog: &Program,
    open: usize,
    encoding: TextEncoding,
    collations: ApplicationSortCollations<'_>,
    has_integer_filter: bool,
    has_table_key: impl FnOnce(&VdbeOp, &[VdbeOp]) -> bool,
) -> bool {
    let Some(op) = prog.a_op.get(open) else { return false };
    let P4::KeyInfo(key) = &op.p4 else { return false };
    worker_order_sorter(prog, op, key, encoding as u8, Some(collations), has_integer_filter, has_table_key, |_| false)
}

/// Find the single complete sorter that owns the application's first order key.
#[doc(hidden)]
pub fn custom_file_sort_open(
    prog: &Program, collations: ApplicationSortCollations<'_>, enc: u8, max_key_fields: u16,
) -> Option<usize> {
    let mut opens = prog.a_op.iter().enumerate().filter(|(_, op)| op.opcode == OP_SorterOpen);
    let (pc, op) = opens.next()?;
    let P4::KeyInfo(key) = &op.p4 else { return None };
    (opens.next().is_none() && key.enc == enc && key.n_key_field <= max_key_fields
        && application_order_key(key, collations)
        && complete_order_sorter(prog, op, key))
        .then_some(pc)
}


fn partial_order_drain(ops: &[VdbeOp], start: usize, return_reg: i32, open: &VdbeOp) -> bool {
    let cursor = open.p1;
    let (loop_start, source, next_opcode) = if open.opcode == OP_SorterOpen {
        let Some([once, pseudo, sort, data]) = ops.get(start..start + 4) else { return false };
        if once.opcode != OP_Once || usize::try_from(once.p2).ok() != Some(start + 2)
            || pseudo.opcode != OP_OpenPseudo || pseudo.p1 != data.p3 || pseudo.p2 != data.p2 || pseudo.p3 < open.p2
            || sort.opcode != OP_SorterSort || sort.p1 != cursor || data.opcode != OP_SorterData || data.p1 != cursor
        {
            return false;
        }
        (start + 3, pseudo.p1, OP_SorterNext)
    } else {
        if !ops.get(start).is_some_and(|op| op.opcode == OP_Sort && op.p1 == cursor) {
            return false;
        }
        (start + 1, cursor, OP_Next)
    };
    let Some(drain) = ops.get(loop_start..).and_then(|tail| {
        tail.iter().position(|op| op.opcode == OP_Return && op.p1 == return_reg).map(|end| &tail[..end])
    }) else {
        return false;
    };
    drain.iter().any(|op| op.opcode == OP_Column && op.p1 == source && (0..open.p2).contains(&op.p2))
        && drain.iter().any(|op| op.opcode == OP_ResultRow)
        && drain.last().is_some_and(|next| {
            next.opcode == next_opcode && next.p1 == cursor && usize::try_from(next.p2).ok() == Some(loop_start)
        })
}




fn rowid_or_table_read(ops: &[VdbeOp], table: i32) -> bool {
    ops.iter().any(|op| op.opcode == OP_OpenRead && op.p1 == table
        && op.p2 > 1 && op.p3 == 0 && op.p5 == 0 && matches!(op.p4, P4::Int32(n) if n > 0))
}

fn rowid_or_secondary_branch(
    ops: &[VdbeOp], start: usize, stop: usize, encoding: u8,
) -> Option<(i32, &VdbeOp, &VdbeOp)> {
    let open = &ops[start];
    let cursor = open.p1;
    let P4::KeyInfo(key) = &open.p4 else { return None };
    if open.p2 <= 1 || open.p3 != 0 || !matches!(open.p5, 0 | OPFLAG_SEEKEQ) || key.enc != encoding {
        return None;
    }
    let tail = stop.checked_sub(5)?;
    let [defer, rowid, set, call, next] = ops.get(tail..stop)? else { return None };
    if defer.opcode != OP_DeferredSeek || defer.p1 != cursor || defer.p2 != 0 || defer.p3 == cursor
        || defer.p5 != 0 || !matches!(&defer.p4, P4::IntArray(map)
            if map.iter().all(|&field| field <= u32::from(key.n_all_field)))
        || rowid.opcode != OP_IdxRowid || rowid.p1 != cursor || rowid.p2 <= 0
        || set.opcode != OP_RowSetTest || set.p3 != rowid.p2 || set.p2 as usize != stop - 1
        || call.opcode != OP_Gosub || next.opcode != OP_Next || next.p1 != cursor || next.p5 != 0
    {
        return None;
    }
    or_index_seek_bounds(ops, start, stop, tail, key)?;
    Some((defer.p3, set, call))
}

fn or_index_seek_bounds(
    ops: &[VdbeOp], start: usize, stop: usize, tail: usize, key: &KeyInfo,
) -> Option<()> {
    let open = &ops[start];
    let cursor = open.p1;
    let next = &ops[stop - 1];
    let bound = next.p2 as usize;
    let mut seeks = ops.get(start + 1..bound)?.iter()
        .filter(|op| op.p1 == cursor && matches!(op.opcode, OP_SeekGE | OP_SeekGT));
    let seek = seeks.next()?;
    let limit = ops.get(bound)?;
    if seeks.next().is_some() || bound >= tail || seek.p2 as usize != stop
        || !matches!(seek.p4, P4::Int32(width) if (1..=i32::from(key.n_key_field)).contains(&width))
        || !matches!(limit.opcode, OP_IdxGE | OP_IdxGT) || limit.p1 != cursor || limit.p2 as usize != stop
        || limit.p4 != seek.p4 || seek.p5 != 0 || limit.p5 != 0
        || (open.p5 == OPFLAG_SEEKEQ && (seek.opcode != OP_SeekGE || limit.opcode != OP_IdxGT
            || !std::ptr::eq(seek, &ops[bound - 1]) || seek.p3 != limit.p3))
    {
        return None;
    }
    Some(())
}

/// A two-branch OR may pair one secondary scan with a direct point lookup on
/// the same rowid table. Both branches feed the same RowSet and subroutine.
fn mixed_rowid_or_cursor(ops: &[VdbeOp], start: usize, encoding: u8) -> bool {
    let cursor = ops[start].p1;
    let Some(next) = ops[start + 1..].iter().position(|op| op.opcode == OP_Next && op.p1 == cursor) else {
        return false;
    };
    let stop = start + next + 2;
    let Some((table, indexed_set, indexed_call)) = rowid_or_secondary_branch(ops, start, stop, encoding) else {
        return false;
    };
    let Some(end) = usize::try_from(indexed_call.p2).ok().and_then(|body| body.checked_sub(1)) else {
        return false;
    };
    let (first, direct_start, direct_stop, direct_phase) = match indexed_set.p4 {
        P4::Int32(0) if stop < end => (start, stop, end, -1),
        P4::Int32(-1) if stop == end => {
            let Some(direct) = start.checked_sub(5) else { return false };
            (direct, direct, start, 0)
        }
        _ => return false,
    };
    let Some([value, seek, rowid, set, call]) = ops.get(direct_start..direct_stop) else {
        return false;
    };
    let Some([null, ret]) = first.checked_sub(2).and_then(|init| ops.get(init..first)) else {
        return false;
    };
    let Some(goto) = ops.get(end) else { return false };
    let Some(body_return) = (goto.p2 as usize).checked_sub(1).and_then(|at| ops.get(at)) else {
        return false;
    };
    matches!(value.opcode, OP_Integer | OP_Int64 | OP_Variable)
        && seek.opcode == OP_SeekRowid && seek.p1 == table && seek.p3 == value.p2
        && seek.p2 as usize == direct_stop && seek.p4 == P4::NotUsed && seek.p5 == 0
        && rowid.opcode == OP_Rowid && rowid.p1 == table && rowid.p2 > 0
        && set.opcode == OP_RowSetTest && set.p1 == indexed_set.p1 && set.p3 == rowid.p2
        && set.p2 as usize == direct_stop && set.p4 == P4::Int32(direct_phase)
        && call.opcode == OP_Gosub && call.p1 == indexed_call.p1 && call.p2 == indexed_call.p2
        && null.opcode == OP_Null && null.p1 == 0 && null.p2 == set.p1 && null.p2 > 0 && null.p3 == 0
        && ret.opcode == OP_Integer && ret.p1 as usize == end && ret.p2 == call.p1
        && ret.p2 > 0 && ret.p2 != null.p2 && goto.opcode == OP_Goto && goto.p2 as usize > end + 1
        && body_return.opcode == OP_Return && body_return.p1 == ret.p2
        && body_return.p2 == call.p2 && body_return.p3 == 0
        && rowid_or_table_read(&ops[..first], table)
}

struct WithoutRowidOrAdmission {
    seen: usize,
    reopens: Vec<usize>,
    in_sets: Vec<usize>,
}

enum WithoutRowidOrPhase {
    First,
    Middle,
    Last,
}


fn without_rowid_or_key(key: &KeyInfo, encoding: u8) -> bool {
    key.enc == encoding && key.n_key_field > 0 && key.n_key_field <= key.n_all_field
        && key.a_coll.len() == usize::from(key.n_all_field)
        && key.a_sort_flags.len() == usize::from(key.n_all_field)
        && key.a_sort_flags.iter().all(|&flags| flags & !KEYINFO_ORDER_DESC == 0)
        && key.a_coll.iter().flatten().all(|coll| builtin_read_key_collation(coll, encoding))
}

impl WithoutRowidOrPhase {
    fn seen_op_count(&self) -> usize {
        match self {
            Self::First => 2,
            Self::Middle => 3,
            Self::Last => 1,
        }
    }
}

/// An arm can advance a physical range directly, or advance it inside
/// a scan of a private IN set.
fn without_rowid_or_arms(
    ops: &[VdbeOp], arms: std::ops::Range<usize>, table: &VdbeOp,
    seen: &VdbeOp, ret: &VdbeOp, encoding: u8,
) -> Option<(Vec<usize>, Vec<usize>, Option<i32>, Vec<usize>)> {
    let P4::KeyInfo(key) = &table.p4 else { return None };
    let region = ops.get(arms.clone())?;
    if region.is_empty() {
        return None;
    }
    let secondary = region.iter().find(|op| op.opcode == OP_ReopenIdx).map(|op| op.p1);
    if secondary == Some(table.p1) || secondary == Some(seen.p1) {
        return None;
    }
    let mut start = arms.start;
    let mut reopens = Vec::new();
    let mut seen_operations = Vec::new();
    let mut root_keys = BTreeMap::new();
    let mut in_sets = Vec::new();
    while start < arms.end {
        let open = &ops[start];
        let inner_index = open.opcode == OP_ReopenIdx;
        let physical = if inner_index { open } else { table };
        let rhs = without_rowid_or_in_driver(
            ops, start + usize::from(inner_index), arms.end, physical, seen.p1, ret.p2, encoding,
        );
        let (stop, arm_end, cursor, unique_bound) = if let Some(rhs) = rhs {
            in_sets.push(rhs.open);
            let arm_end = rhs.step + 1;
            let stop = if rhs.unique_bound.is_some() { arm_end } else { rhs.step };
            (stop, arm_end, physical.p1, rhs.unique_bound)
        } else {
            let offset = ops[start..arms.end].iter().position(|op| {
                op.opcode == OP_Next && (op.p1 == table.p1 || Some(op.p1) == secondary)
            })?;
            let next = start + offset;
            (next + 1, next + 1, ops[next].p1, None)
        };
        let phase = match (start == arms.start, arm_end == arms.end) {
            (true, true) => return None,
            (true, false) => WithoutRowidOrPhase::First,
            (false, true) => WithoutRowidOrPhase::Last,
            (false, false) => WithoutRowidOrPhase::Middle,
        };
        let operations = if cursor == table.p1 {
            without_rowid_primary_arm(ops, start, stop, table, seen, ret, key, phase, unique_bound)?
        } else {
            if open.opcode != OP_ReopenIdx || open.p1 != cursor || Some(cursor) != secondary
                || open.p2 == table.p2
                || *root_keys.entry(open.p2).or_insert(&open.p4) != &open.p4
            {
                return None;
            }
            reopens.push(start);
            without_rowid_or_branch(ops, start, stop, table, seen, ret, encoding, phase)?
        };
        seen_operations.extend(operations.into_iter().flatten());
        start = arm_end;
    }
    if start != arms.end || region.iter().filter(|op| op.opcode == OP_ReopenIdx).count() != reopens.len() {
        return None;
    }
    Some((reopens, seen_operations, secondary, in_sets))
}

struct WithoutRowidOrIn {
    open: usize,
    step: usize,
    unique_bound: Option<usize>,
}

/// The private set is built once. Its complete key is loaded into the
/// physical equality probe before each arm visit.
fn without_rowid_or_in_driver(
    ops: &[VdbeOp], start: usize, end: usize, physical: &VdbeOp,
    seen: i32, return_reg: i32, encoding: u8,
) -> Option<WithoutRowidOrIn> {
    let [begin, once, open] = ops.get(start..start + 3)? else { return None };
    let P4::KeyInfo(key) = &open.p4 else { return None };
    let P4::KeyInfo(physical_key) = &physical.p4 else { return None };
    let width = usize::from(key.n_key_field);
    let cursor = open.p1;
    let unique = width > 1;
    if begin.opcode != OP_BeginSubrtn || begin.p1 != 0 || begin.p2 <= 0
        || begin.p2 == return_reg || begin.p3 != 0 || begin.p5 != 0
        || once.opcode != OP_Once || once.p3 != 0 || once.p5 != 0
        || open.opcode != OP_OpenEphemeral || open.p2 != width as i32
        || open.p3 != 0 || open.p5 != 0 || cursor == physical.p1 || cursor == seen
        || width == 0 || (unique && (physical.opcode != OP_OpenRead || key.n_key_field != physical_key.n_key_field))
        || !without_rowid_or_key(key, encoding) || physical_key.enc != encoding
        || usize::from(key.n_all_field) != width + 1 || key.a_sort_flags.iter().any(|&flag| flag != 0)
    {
        return None;
    }
    let (None, colls) = key.a_coll.split_last()? else { return None };
    for (field, coll) in colls.iter().enumerate() {
        let coll = coll.as_deref()?;
        if !physical_key.a_coll.get(field).is_some_and(|physical| match physical {
            Some(physical) => physical.as_ref() == coll,
            None => coll.name.eq_ignore_ascii_case("BINARY") && coll.enc == encoding,
        }) {
            return None;
        }
    }
    let ret_pc = usize::try_from(once.p2).ok()?;
    let [null_row, ret, scan] = ops.get(ret_pc.checked_sub(1)?..ret_pc + 2)? else { return None };
    let step_pc = usize::try_from(scan.p2).ok()?.checked_sub(1)?;
    let step = ops.get(step_pc)?;
    let columns = ret_pc + 2..ret_pc + 2 + width * 2;
    if ret_pc <= start + 3 || step_pc >= end || step_pc < columns.end
        || null_row.opcode != OP_NullRow || null_row.p1 != cursor || null_row.p5 != 0
        || ret.opcode != OP_Return || ret.p1 != begin.p2 || ret.p2 as usize != start + 1
        || ret.p3 != 1 || ret.p5 != 0
        || !matches!((scan.opcode, step.opcode), (OP_Rewind, OP_Next) | (OP_Last, OP_Prev))
        || scan.p1 != cursor || scan.p3 != 0 || scan.p5 != 0
        || step.p1 != cursor || step.p2 as usize != columns.start || step.p3 != 0 || step.p5 != 0
    {
        return None;
    }
    let build = start + 3..ret_pc - 1;
    let entries = ops.get(build.clone())?;
    let subquery = width == 1 && entries.first()?.opcode == OP_OpenRead;
    let affinity = if subquery {
        without_rowid_or_select_set(ops, build.clone(), cursor, &key.a_coll[0], begin.p2, return_reg, encoding)?
    } else {
        without_rowid_or_list_records(ops, build.clone(), cursor, width, begin.p2, return_reg)?
    };
    match &begin.p4 {
        P4::NotUsed if !unique && !subquery => {}
        P4::SubrtnSig(sig) if (unique || subquery) && sig.b_complete && sig.i_table == cursor
            && sig.i_addr as usize == start + 1 && sig.reg_return == begin.p2
            && sig.z_aff.as_bytes() == affinity => {}
        _ => return None,
    }
    let first_reg = ops[columns.start].p3;
    for (field, pair) in ops.get(columns.clone())?.chunks_exact(2).enumerate() {
        let [column, skip] = pair else { return None };
        if column.opcode != OP_Column || column.p1 != cursor || column.p2 != field as i32
            || column.p3 != first_reg.checked_add(field as i32)? || column.p3 <= 0 || column.p3 == return_reg
            || column.p4 != P4::NotUsed || column.p5 != 0 || skip.opcode != OP_IsNull
            || skip.p1 != column.p3 || skip.p2 as usize != step_pc || skip.p5 != 0
        {
            return None;
        }
    }
    let seek_pc = if unique || subquery {
        columns.end
    } else {
        let aff = ops.get(columns.end)?;
        if aff.opcode != OP_Affinity || aff.p1 != first_reg || aff.p2 != 1 || aff.p5 != 0
            || !matches!(&aff.p4, P4::Dynamic(a)
                if a == affinity || (affinity == [SQLITE_AFF_INTEGER] && a.as_slice() == [SQLITE_AFF_NUMERIC]))
        {
            return None;
        }
        columns.end + 1
    };
    let [seek, bound] = ops.get(seek_pc..seek_pc + 2)? else { return None };
    if seek.opcode != OP_SeekGE || bound.opcode != OP_IdxGT || seek_pc + 2 >= step_pc
        || [seek, bound].iter().any(|op| op.p1 != physical.p1 || op.p2 as usize != step_pc
            || op.p3 != first_reg || op.p4 != P4::Int32(width as i32) || op.p5 != 0)
        || !ops.get(step_pc - 1).is_some_and(|op| if unique {
            op.opcode == OP_Gosub
        } else {
            op.opcode == OP_Next && op.p1 == physical.p1 && op.p2 as usize == seek_pc + 1
        })
        || !without_rowid_or_owned_cursor(ops, cursor, |pc| {
            pc == start + 2 || build.contains(&pc) || pc == ret_pc - 1 || pc == ret_pc + 1
                || columns.contains(&pc) || pc == step_pc
        })
    {
        return None;
    }
    Some(WithoutRowidOrIn { open: start + 2, step: step_pc, unique_bound: unique.then_some(seek_pc + 1) })
}

fn without_rowid_or_list_records(
    ops: &[VdbeOp], build: std::ops::Range<usize>, cursor: i32, width: usize, sub_return: i32, or_return: i32,
) -> Option<&[u8]> {
    let mut entries = ops.get(build.clone())?;
    let mut affinity = None;
    let mut count = 0;
    while let Some(first) = entries.first() {
        let function = width == 1 && first.opcode == OP_Once;
        let size = if function { 6 } else { width + 2 };
        let entry_pc = build.end - entries.len();
        let [values @ .., record, insert] = entries.get(..size)? else { return None };
        let P4::Dynamic(record_affinity) = &record.p4 else { return None };
        let input = record.p1..record.p1.checked_add(width as i32)?;
        if record.opcode != OP_MakeRecord || record.p1 <= 0 || record.p2 != width as i32
            || record.p3 <= 0 || record.p3 == or_return || record.p3 == sub_return
            || input.contains(&record.p3) || input.contains(&or_return) || input.contains(&sub_return)
            || record_affinity.len() != width
            || !record_affinity.iter().all(|a| matches!(*a, SQLITE_AFF_INTEGER | SQLITE_AFF_TEXT))
            || *affinity.get_or_insert(record_affinity.as_slice()) != record_affinity.as_slice()
            || record.p5 != 0
            || insert.opcode != OP_IdxInsert || insert.p1 != cursor || insert.p2 != record.p3
            || insert.p3 != record.p1 || insert.p4 != P4::Int32(width as i32) || insert.p5 != 0
        {
            return None;
        }
        if function {
            if record_affinity.as_slice() != [SQLITE_AFF_INTEGER]
                || !or_list_builtin_literal(values, entry_pc, record.p1, sub_return, or_return)
            {
                return None;
            }
        } else if !values.iter().zip(input).all(|(op, reg)| {
                in_list_value_output(op) == Some(reg) && op.p5 == 0 && match op.opcode {
                    OP_Integer | OP_Int64 | OP_Real | OP_String8 | OP_String | OP_Blob | OP_Variable => true,
                    OP_Null => op.p3 == 0 || op.p3 == reg,
                    OP_Add | OP_Subtract | OP_Multiply | OP_Divide | OP_Remainder => width == 1
                        && or_list_initial_integer(ops, op.p1) && or_list_initial_integer(ops, op.p2),
                    _ => false,
                }
            })
        {
            return None;
        }
        count += 1;
        entries = &entries[size..];
    }
    (count >= 2).then_some(affinity?)
}

/// The verified built-ins produce integer or NULL values from their
/// respective literal argument types.
fn or_list_builtin_literal(values: &[VdbeOp], pc: usize, output: i32, sub_return: i32, or_return: i32) -> bool {
    const SQLITE_FUNC_CONSTANT: u32 = 0x0000_0800;
    let [once, arg, call, copy] = values else { return false };
    let P4::FuncCtx(ctx) = &call.p4 else { return false };
    let builtin = SQLITE_FUNC_BUILTIN | SQLITE_FUNC_CONSTANT;
    let valid_arg = match ctx.p_func.name.as_str() {
        "abs" => matches!(arg.opcode, OP_Integer | OP_Int64 | OP_Null),
        "length" => matches!(arg.opcode, OP_String8 | OP_String | OP_Blob | OP_Null),
        _ => false,
    };
    once.opcode == OP_Once && once.p2 as usize == pc + 3 && once.p3 == 0 && once.p5 == 0
        && valid_arg
        && (arg.opcode != OP_Null || arg.p3 == 0 || arg.p3 == arg.p2) && arg.p5 == 0
        && call.opcode == OP_Function && call.p1 == 1 && call.p2 == arg.p2 && call.p5 == 0
        && ctx.argc == 1 && ctx.i_op as usize == pc + 2 && ctx.p_func.n_arg == 1
        && ctx.p_func.func_flags & builtin == builtin && ctx.p_func.user_data == 0
        && !ctx.p_func.x_finalize && !ctx.p_func.x_value
        && [arg.p2, call.p3].iter().all(|&reg| reg > 0 && reg != sub_return && reg != or_return)
        && call.p3 != arg.p2 && copy.opcode == OP_SCopy && copy.p1 == call.p3 && copy.p2 == output
        && copy.p3 == 0 && copy.p4 == P4::NotUsed && copy.p5 == 0
}

/// SQLite reserves the registers for factored integer literals in the
/// initialization block, before execution jumps back to the SELECT body.
fn or_list_initial_integer(ops: &[VdbeOp], reg: i32) -> bool {
    let Some(init) = ops.first() else { return false };
    let Some((end, code)) = ops.get(init.p2 as usize..).and_then(<[VdbeOp]>::split_last) else {
        return false;
    };
    reg > 0 && init.opcode == OP_Init && end.opcode == OP_Goto && end.p2 == 1
        && code.iter().filter(|op| op.p2 == reg
            && matches!(op.opcode, OP_Integer | OP_Int64) && op.p5 == 0).count() == 1
}

/// A scalar SELECT supplies one column through an ordinary table scan or
/// a single equality prefix of a persistent index, into the private set.
fn without_rowid_or_select_set<'a>(
    ops: &'a [VdbeOp], build: std::ops::Range<usize>, cursor: i32, collation: &Option<Arc<CollSeq>>,
    sub_return: i32, or_return: i32, encoding: u8,
) -> Option<&'a [u8]> {
    let [open, probe @ .., column, record, insert, next] = ops.get(build.clone())? else { return None };
    let from = open.p1;
    let end = i32::try_from(build.end).ok()?;
    if open.opcode != OP_OpenRead || open.p2 <= 1 || open.p3 != 0 || from == cursor
        || column.opcode != OP_Column || column.p1 != from || column.p2 < 0
        || column.p4 != P4::NotUsed || column.p5 != 0
        || next.opcode != OP_Next || next.p1 != from
        || ![column.p3, record.p3].iter().all(|reg| *reg > 0 && *reg != sub_return && *reg != or_return)
        || column.p3 == record.p3 || record.opcode != OP_MakeRecord
        || record.p1 != column.p3 || record.p2 != 1 || record.p5 != 0
        || insert.opcode != OP_IdxInsert || insert.p1 != cursor || insert.p2 != record.p3
        || insert.p3 != column.p3 || insert.p4 != P4::Int32(1) || insert.p5 != 0
        || !without_rowid_or_owned_cursor(ops, from, |pc| build.contains(&pc))
    {
        return None;
    }
    let expected = match (&open.p4, probe) {
        (P4::Int32(fields), [scan, body @ ..]) if open.p5 == 0 && column.p2 < *fields
            && scan.opcode == OP_Rewind && scan.p1 == from && scan.p2 == end
            && scan.p3 == 0 && scan.p5 == 0 && next.p3 == 0 => {
            let mut protected = [sub_return, or_return, 0];
            let first = build.start + 2;
            let (filter, repeat, flags) = match body {
                [limit, rowid, stop, filter @ ..] if matches!(limit.opcode, OP_Integer | OP_Int64)
                    && limit.p2 > 0 && limit.p5 == 0 && !protected.contains(&limit.p2)
                    && limit.p2 != column.p3 && limit.p2 != record.p3
                    && rowid.opcode == OP_Rowid && rowid.p1 == from && rowid.p2 > 0
                    && !protected.contains(&rowid.p2) && rowid.p2 != limit.p2
                    && rowid.p3 == 0 && rowid.p4 == P4::NotUsed && rowid.p5 == 0
                    && matches!(stop.opcode, OP_Ge | OP_Gt) && stop.p1 == limit.p2 && stop.p2 == end
                    && stop.p3 == rowid.p2 && stop.p4 == P4::NotUsed
                    && stop.p5 == (u16::from(SQLITE_AFF_NUMERIC) | SQLITE_JUMPIFNULL) => {
                    // Only the first visit loads the upper bound; Next returns to Rowid.
                    protected[2] = limit.p2;
                    (filter, first + 1, 0)
                }
                filter => (filter, first, 1),
            };
            if next.p2 as usize != repeat || next.p5 != flags
                || !or_list_table_filter(ops, filter, from, *fields, end - 1, &protected, encoding)
            {
                return None;
            }
            SQLITE_AFF_NUMERIC
        }
        (P4::KeyInfo(key), [value, seek, bound]) if open.p5 == OPFLAG_SEEKEQ
            && without_rowid_or_key(key, encoding)
            && key.a_coll.get(column.p2 as usize) == Some(collation)
            && matches!(value.opcode, OP_Integer | OP_Int64) && value.p2 > 0
            && value.p2 != sub_return && value.p2 != or_return && value.p5 == 0
            && seek.opcode == OP_SeekGE && bound.opcode == OP_IdxGT
            && [seek, bound].iter().all(|op| op.p1 == from && op.p2 == end
                && op.p3 == value.p2 && op.p4 == P4::Int32(1) && op.p5 == 0)
            && next.p2 as usize == build.start + 3 && next.p3 == 1 && next.p5 == 0 => SQLITE_AFF_BLOB,
        (P4::KeyInfo(key), [lower, seek, upper, bound]) if open.p5 == 0
            && without_rowid_or_key(key, encoding)
            && key.a_coll.get(column.p2 as usize) == Some(collation)
            && matches!(seek.opcode, OP_SeekGE | OP_SeekGT) && matches!(bound.opcode, OP_IdxGE | OP_IdxGT)
            && [(lower, seek), (upper, bound)].iter().all(|(value, op)| {
                matches!(value.opcode, OP_Integer | OP_Int64) && value.p2 > 0
                    && value.p2 != sub_return && value.p2 != or_return && value.p5 == 0
                    && op.p1 == from && op.p2 == end && op.p3 == value.p2
                    && op.p4 == P4::Int32(1) && op.p5 == 0
            })
            && next.p2 as usize == build.start + 4 && next.p3 == 0 && next.p5 == 0 => SQLITE_AFF_BLOB,
        _ => return None,
    };
    match &record.p4 {
        P4::Dynamic(affinity) if affinity.as_slice() == [expected] => Some(affinity),
        _ => None,
    }
}

fn or_list_table_filter(
    ops: &[VdbeOp], filter: &[VdbeOp], cursor: i32, fields: i32, next: i32,
    protected: &[i32], encoding: u8,
) -> bool {
    if filter.is_empty() {
        return true;
    }
    let [column, expr @ .., compare] = filter else { return false };
    if column.opcode != OP_Column || column.p1 != cursor || !(0..fields).contains(&column.p2)
        || column.p3 <= 0 || protected.contains(&column.p3) || column.p4 != P4::NotUsed || column.p5 != 0
    {
        return false;
    }
    let (value, affinity) = match expr {
        [] if matches!(&compare.p4, P4::CollSeq(coll)
            if coll.enc == encoding && coll.name.eq_ignore_ascii_case("BINARY")) => {
            (column.p3, SQLITE_AFF_INTEGER)
        }
        [arith] if matches!(arith.opcode, OP_Add | OP_Subtract)
            && arith.p2 == column.p3 && arith.p1 != column.p3 && !protected.contains(&arith.p1)
            && or_list_initial_integer(ops, arith.p1)
            && arith.p3 > 0 && arith.p3 != column.p3 && arith.p3 != arith.p1
            && !protected.contains(&arith.p3) && arith.p4 == P4::NotUsed && arith.p5 == 0
            && compare.p4 == P4::NotUsed => (arith.p3, SQLITE_AFF_NONE),
        _ => return false,
    };
    matches!(compare.opcode, OP_Eq | OP_Ne | OP_Lt | OP_Le | OP_Gt | OP_Ge)
        && compare.p2 == next && compare.p3 == value
        && compare.p1 != value && compare.p1 != column.p3 && !protected.contains(&compare.p1)
        && or_list_initial_integer(ops, compare.p1)
        && compare.p5 == (u16::from(affinity) | SQLITE_JUMPIFNULL)
}

fn without_rowid_or_owned_cursor(ops: &[VdbeOp], cursor: i32, allowed: impl Fn(usize) -> bool) -> bool {
    ops.iter().enumerate().all(|(pc, op)| {
        if (op.opcode == OP_OpenDup && op.p2 == cursor)
            || (matches!(op.opcode, OP_DeferredSeek | OP_SorterData) && op.p3 == cursor)
        {
            return false;
        }
        if op.p1 != cursor {
            return true;
        }
        !matches!(op.opcode,
            OP_OpenEphemeral | OP_IdxInsert | OP_NullRow | OP_Rewind | OP_Last | OP_Column
            | OP_Next | OP_Prev | OP_OpenRead | OP_OpenWrite | OP_ReopenIdx | OP_OpenDup | OP_OpenAutoindex
            | OP_OpenPseudo | OP_SorterOpen | OP_VOpen | OP_Insert | OP_Delete | OP_IdxDelete
            | OP_NotFound | OP_Found | OP_NoConflict | OP_SeekLT | OP_SeekLE | OP_SeekGE
            | OP_SeekGT | OP_SeekRowid | OP_NotExists | OP_IfNoHope | OP_IdxLE | OP_IdxGT
            | OP_IdxLT | OP_IdxGE | OP_RowData | OP_Rowid | OP_IdxRowid | OP_DeferredSeek
            | OP_Count | OP_Sort | OP_ResetSorter | OP_SorterInsert | OP_Close
        ) || allowed(pc)
    })
}

fn without_rowid_or_branch(
    ops: &[VdbeOp], start: usize, stop: usize, table: &VdbeOp, seen: &VdbeOp, ret: &VdbeOp,
    encoding: u8, phase: WithoutRowidOrPhase,
) -> Option<[Option<usize>; 2]> {
    let open = &ops[start];
    let cursor = open.p1;
    let P4::KeyInfo(index_key) = &open.p4 else { return None };
    let P4::KeyInfo(primary_key) = &table.p4 else { return None };
    if open.p2 <= 1 || open.p3 != 0 || !matches!(open.p5, 0 | OPFLAG_SEEKEQ)
        || !without_rowid_or_key(index_key, encoding)
    {
        return None;
    }
    let width = usize::from(primary_key.n_key_field);
    let tail = stop.checked_sub(width + 2 + phase.seen_op_count())?;
    let next = ops.get(stop.checked_sub(1)?)?;
    let lookup_start = usize::try_from(next.p2).ok()?.checked_add(1)?;
    let place_pc = lookup_start.checked_add(width)?;
    let place = ops.get(place_pc)?;
    let lookup = ops.get(lookup_start..place_pc)?;
    let continuation = i32::try_from(stop - 1).ok()?;
    let (keys, tail_ops) = ops.get(tail..stop)?.split_at(width);
    if place_pc >= tail || !without_rowid_or_filter(
        ops, place_pc + 1..tail, stop - 1, table.p1, cursor, ret.p2,
    ) {
        return None;
    }
    if place.opcode != OP_NotFound || place.p1 != table.p1 || place.p2 != continuation
        || place.p3 <= 0 || place.p4 != P4::Int32(width as i32) || place.p5 != 0
    {
        return None;
    }
    let [dedup @ .., call, next] = tail_ops else { return None };
    let (source, operations) = without_rowid_or_seen_ops(dedup, stop, seen.p1, width, phase)?;
    if call.opcode != OP_Gosub || call.p1 != ret.p2 || call.p2 != ret.p1 + 1 || call.p3 != 0
        || next.opcode != OP_Next || next.p1 != cursor || next.p5 != 0
    {
        return None;
    }
    for (field, (to_table, to_set)) in lookup.iter().zip(keys).enumerate() {
        let physical_field = usize::try_from(to_table.p2).ok()?;
        for (column, register) in [(to_table, place.p3), (to_set, source)] {
            if column.opcode != OP_Column || column.p1 != cursor || column.p2 != to_table.p2
                || column.p3 != register.checked_add(field as i32)?
                || column.p4 != P4::NotUsed || column.p5 != 0
            {
                return None;
            }
        }
        if index_key.a_coll.get(physical_field)? != &primary_key.a_coll[field] {
            return None;
        }
    }
    or_index_seek_bounds(ops, start, stop, lookup_start, index_key)?;
    Some(operations)
}

fn without_rowid_or_seen_ops(
    dedup: &[VdbeOp], stop: usize, seen: i32, width: usize, phase: WithoutRowidOrPhase,
) -> Option<(i32, [Option<usize>; 2])> {
    let continuation = i32::try_from(stop - 1).ok()?;
    let (probe, insert) = match (phase, dedup) {
        (WithoutRowidOrPhase::First, [record, store]) => (None, Some((record, store, 0))),
        (WithoutRowidOrPhase::Middle, [probe, record, store]) => {
            (Some(probe), Some((record, store, OPFLAG_USESEEKRESULT)))
        }
        (WithoutRowidOrPhase::Last, [probe]) => (Some(probe), None),
        _ => return None,
    };
    // The middle arm may reuse only the seek made by probing this same key.
    // The inputs are the text and scalar fields read from the current arm cursor.
    let source = if let Some((record, store, flags)) = insert {
        if record.opcode != OP_MakeRecord || record.p2 != width as i32 || record.p3 != store.p2
            || record.p4 != P4::NotUsed || record.p5 != 0 || store.opcode != OP_IdxInsert
            || store.p1 != seen || store.p2 <= 0 || store.p3 != record.p1
            || store.p4 != P4::Int32(width as i32) || store.p5 != flags
        {
            return None;
        }
        record.p1
    } else {
        probe?.p3
    };
    if probe.is_some_and(|probe| probe.opcode != OP_Found || probe.p1 != seen
        || probe.p2 != continuation || probe.p3 != source || probe.p4 != P4::Int32(width as i32)
        || probe.p5 != 0)
        || source <= 0
    {
        return None;
    }
    Some((source, [probe.map(|_| stop - 2 - dedup.len()), insert.map(|_| stop - 3)]))
}

fn without_rowid_primary_arm(
    ops: &[VdbeOp], start: usize, stop: usize, table: &VdbeOp, seen: &VdbeOp, ret: &VdbeOp,
    key: &KeyInfo, phase: WithoutRowidOrPhase, unique_in_bound: Option<usize>,
) -> Option<[Option<usize>; 2]> {
    let width = usize::from(key.n_key_field);
    let tail = stop.checked_sub(width + 2 + phase.seen_op_count())?;
    if tail <= start {
        return None;
    }
    let (keys, tail_ops) = ops.get(tail..stop)?.split_at(width);
    let [dedup @ .., call, next] = tail_ops else { return None };
    let (source, operations) = without_rowid_or_seen_ops(dedup, stop, seen.p1, width, phase)?;
    if call.opcode != OP_Gosub || call.p1 != ret.p2 || call.p2 != ret.p1 + 1 || call.p3 != 0
        || (unique_in_bound.is_none()
            && (next.opcode != OP_Next || next.p1 != table.p1 || next.p3 != 0 || next.p5 != 0))
    {
        return None;
    }
    for (field, column) in keys.iter().enumerate() {
        if column.opcode != OP_Column || column.p1 != table.p1 || column.p2 != field as i32
            || column.p3 != source.checked_add(field as i32)? || column.p4 != P4::NotUsed || column.p5 != 0
        {
            return None;
        }
    }
    let bound_pc = unique_in_bound.unwrap_or(usize::try_from(next.p2).ok()?);
    if bound_pc >= tail || !without_rowid_or_filter(
        ops, bound_pc + 1..tail, stop - 1, table.p1, table.p1, ret.p2,
    ) {
        return None;
    }
    let bound = ops.get(bound_pc)?;
    let mut seeks = ops.get(start..bound_pc)?.iter().filter(|op|
        op.p1 == table.p1 && matches!(op.opcode, OP_SeekGE | OP_SeekGT));
    let seek = seeks.next()?;
    let valid_width = |op: &VdbeOp| matches!(op.p4, P4::Int32(n) if (1..=i32::from(key.n_key_field)).contains(&n));
    let seek_end = stop - usize::from(unique_in_bound.is_some());
    if seeks.next().is_some() || seek.p2 as usize != seek_end || seek.p5 != 0 || !valid_width(seek)
        || !matches!(bound.opcode, OP_IdxGE | OP_IdxGT) || bound.p1 != table.p1
        || bound.p2 as usize != seek_end || bound.p5 != 0 || !valid_width(bound)
    {
        return None;
    }
    Some(operations)
}

/// Conditions can test the current table row between seeking it and copying
/// its key. They may skip to the next row but cannot enter another arm.
fn without_rowid_or_filter(
    ops: &[VdbeOp], filter: std::ops::Range<usize>, next: usize,
    table: i32, index: i32, return_reg: i32,
) -> bool {
    let Some(steps) = ops.get(filter.clone()) else { return false };
    steps.iter().enumerate().all(|(offset, op)| match op.opcode {
        OP_Column => (op.p1 == table || op.p1 == index) && op.p3 != return_reg,
        OP_Integer | OP_Int64 | OP_Real | OP_String8 => op.p2 != return_reg,
        OP_Add | OP_Subtract | OP_Multiply | OP_Divide | OP_Remainder | OP_ZeroOrNull => {
            let output = if op.opcode == OP_ZeroOrNull { op.p2 } else { op.p3 };
            output != return_reg
        }
        OP_Lt | OP_Le | OP_Eq | OP_Ne | OP_Gt | OP_Ge | OP_ElseEq
        | OP_If | OP_IfNot | OP_IsNull | OP_NotNull | OP_Goto => {
            let target = op.p2 as usize;
            (target > filter.start + offset && target <= filter.end) || target == next
        }
        _ => false,
    })
}


fn unsupported(
    prog: &Program, write: bool, key_scope: ReadKeyScope, row_case_encoding: Option<u8>,
    builtin_collations: bool,
) -> Option<String> {
    if !prog.p_program.is_empty() && !write {
        return Some("sub-programs".to_owned());
    }
    let _ = (key_scope, row_case_encoding, builtin_collations);
    let operations = std::iter::once(prog.a_op.as_slice())
        .chain(prog.p_program.iter().map(|program| program.a_op.as_slice()))
        .flat_map(|ops| ops.iter());
    for op in operations {
        let ok = (op.opcode == OP_Expire && (op.p2 == 0 || op.p2 == 1)) || matches!(
            op.opcode,
            OP_Init
                | OP_Goto
                | OP_Gosub
                | OP_Return
                | OP_InitCoroutine
                | OP_EndCoroutine
                | OP_Yield
                | OP_Halt
                | OP_HaltIfNull
                | OP_Integer
                | OP_Int64
                | OP_Real
                | OP_String8
                | OP_String
                | OP_Null
                | OP_BeginSubrtn
                | OP_SoftNull
                | OP_Blob
                | OP_Variable
                | OP_Move
                | OP_Copy
                | OP_SCopy
                | OP_IntCopy
                | OP_ResultRow
                | OP_Concat
                | OP_Add
                | OP_Subtract
                | OP_Multiply
                | OP_Divide
                | OP_Remainder
                | OP_CollSeq
                | OP_BitAnd
                | OP_BitOr
                | OP_ShiftLeft
                | OP_ShiftRight
                | OP_AddImm
                | OP_MustBeInt
                | OP_RealAffinity
                | OP_Cast
                | OP_Eq
                | OP_Ne
                | OP_Lt
                | OP_Le
                | OP_Gt
                | OP_Ge
                | OP_ElseEq
                | OP_Permutation
                | OP_Compare
                | OP_Jump
                | OP_And
                | OP_Or
                | OP_IsTrue
                | OP_Not
                | OP_BitNot
                | OP_Once
                | OP_If
                | OP_IfNot
                | OP_IsNull
                | OP_IsType
                | OP_ZeroOrNull
                | OP_NotNull
                | OP_IfNullRow
                | OP_Offset
                | OP_Column
                | OP_Affinity
                | OP_MakeRecord
                | OP_Count
                | OP_IntegrityCk
                | OP_IFindKey
                | OP_Transaction
                | OP_ReadCookie
                | OP_Pagecount
                | OP_MaxPgcnt
                | OP_Checkpoint
                | OP_IncrVacuum
                | OP_Vacuum
                | OP_ReopenIdx
                | OP_OpenRead
                | OP_OpenDup
                | OP_OpenAutoindex
                | OP_OpenEphemeral
                | OP_SorterOpen
                | OP_SequenceTest
                | OP_OpenPseudo
                | OP_Close
                | OP_ColumnsUsed
                | OP_SeekLT
                | OP_SeekLE
                | OP_SeekGE
                | OP_SeekGT
                | OP_SeekScan
                | OP_SeekHit
                | OP_IfNoHope
                | OP_NoConflict
                | OP_NotFound
                | OP_Found
                | OP_SeekRowid
                | OP_NotExists
                | OP_Sequence
                | OP_NewRowid
                | OP_Insert
                | OP_Delete
                | OP_SorterCompare
                | OP_SorterData
                | OP_RowData
                | OP_Rowid
                | OP_NullRow
                | OP_Stale
                | OP_SeekEnd
                | OP_Last
                | OP_IfSizeBetween
                | OP_SorterSort
                | OP_Sort
                | OP_Rewind
                | OP_IfEmpty
                | OP_SorterNext
                | OP_Prev
                | OP_Next
                | OP_IdxInsert
                | OP_SorterInsert
                | OP_DeferredSeek
                | OP_IdxRowid
                | OP_FinishSeek
                | OP_IdxLE
                | OP_IdxGT
                | OP_IdxLT
                | OP_IdxGE
                | OP_ResetSorter
                | OP_RowSetAdd
                | OP_RowSetRead
                | OP_RowSetTest
                | OP_MemMax
                | OP_IfPos
                | OP_OffsetLimit
                | OP_IfNotZero
                | OP_DecrJumpZero
                | OP_AggInverse
                | OP_AggStep
                | OP_AggStep1
                | OP_AggValue
                | OP_AggFinal
                | OP_PureFunc
                | OP_Function
                | OP_ClrSubtype
                | OP_GetSubtype
                | OP_SetSubtype
                | OP_FilterAdd
                | OP_Filter
                | OP_Trace
                | OP_Explain
                | OP_Noop
                | OP_TableLock
                | OP_CursorHint
                | OP_ReleaseReg
                | OP_Abortable
                | OP_TypeCheck
                | OP_VOpen
                | OP_VFilter
                | OP_VColumn
                | OP_VNext
                | OP_VInitIn
                | OP_VCheck
        ) || (write
            && matches!(
                op.opcode,
                OP_OpenWrite
                    | OP_IdxDelete
                    | OP_Clear
                    | OP_ResetCount
                    | OP_Program
                    | OP_Param
                    | OP_FkCounter
                    | OP_FkIfZero
                    | OP_FkCheck
                    | OP_CursorLock
                    | OP_CursorUnlock
                    | OP_RowCell
                    | OP_VBegin
                    | OP_VUpdate
                    | OP_VOpen
                    | OP_VFilter
                    | OP_VColumn
                    | OP_VNext
                    | OP_AutoCommit
                    | OP_Savepoint
                    | OP_CreateBtree
                    | OP_SetCookie
                    | OP_ParseSchema
                    | OP_Destroy
                    | OP_VCreate
                    | OP_VDestroy
                    | OP_VRename
                    | OP_LoadAnalysis
                    | OP_DropTable
                    | OP_DropIndex
                    | OP_DropTrigger
                    | OP_JournalMode
                    | OP_DbLock
                    | OP_NoWriter
                    | OP_SqlExec
            ));
        if !ok {
            return Some(format!("opcode {}", sqlite3_opcode_name(op.opcode)));
        }
        match op.opcode {
            OP_CreateBtree if !matches!(op.p3, 1 | 2) => return Some("CreateBtree flags".to_owned()),
            OP_Transaction if op.p2 != 0 && !write => return Some("write transaction".to_owned()),
            OP_IdxInsert if op.p5 & OPFLAG_PREFORMAT != 0 => return Some("OPFLAG_PREFORMAT (index)".to_owned()),
            _ => {}
        }
    }
    None
}

/// `BTREE_FDK_RANGE`
const BTREE_FDK_RANGE: i32 = 10;

/// `vdbeSkipField(mask, iCol, pMem1, pMem2, bIntegrity)`
fn vdbe_skip_field(mask: u64, i_col: usize, m1: &Mem, m2: &Mem, b_integrity: bool) -> bool {
    // BTREE_ULPDISTORTION
    if i_col >= 64 || mask & (1u64 << i_col) == 0 {
        return false;
    }
    if !b_integrity {
        return true;
    }
    if m1.flags & MEM_REAL != 0 && m2.flags & MEM_REAL != 0 {
        let (a, b) = (m1.r.to_bits(), m2.r.to_bits());
        if (if a < b { b - a } else { a - b }) <= 2 {
            return true;
        }
    }
    false
}

/// The b-tree of a cursor: the connection's (`host.btree(iDb)`) or the cursor's own
/// ephemeral one. Borrows the host, so a caller that needs the host between two uses of the
/// b-tree (an application collation runs SQL) asks again for it.
fn btree_in<'a, H: VdbeHost>(
    ephem: &'a mut [Option<EphemBt>],
    host: &'a mut H,
    btx: Option<usize>,
    i_db: i8,
) -> Result<&'a mut Btree> {
    match btx {
        Some(x) => match ephem.get_mut(x).and_then(|e| e.as_mut()) {
            Some(e) => Ok(&mut e.bt),
            None => Err(internal("ephemeral b-tree is closed")),
        },
        None => match host.btree(i_db as usize) {
            Some(b) => Ok(b),
            None => Err(internal("database has no b-tree")),
        },
    }
}

/// `sqlite3BtreeIndexMoveto(pCur, pIdxKey, &res)` of the cursor `pc` with the key `r`. A key
/// that compares with an application collation has its comparisons made here: the search stops
/// at each comparison ([`IndexSeek::lent`]) and the collation's `xCmp` runs with the connection
/// lent to it (vdbeaux.c:4872 `vdbeCompareMemString` runs with the connection mutex held by
/// the thread, so `xCmp` may run SQL), no borrow of the b-tree being held meanwhile. A write
/// of the callback to the searched b-tree is an error (U6, `VdbeHost::index_search_conflict`).
fn index_moveto<H: VdbeHost>(
    host: &mut H,
    ephem: &mut [Option<EphemBt>],
    btx: Option<usize>,
    i_db: i8,
    pgno_root: Pgno,
    cur: &mut BtCursor,
    r: &mut UnpackedRecord<'_>,
) -> Result<i32> {
    if !r.has_custom_collation() {
        return btree_in(ephem, host, btx, i_db)?.bc_index_moveto(cur, r);
    }
    let mut st = IndexSeek::lent();
    host.index_search_enter(i_db as usize, pgno_root);
    let res = loop {
        let step = btree_in(ephem, host, btx, i_db).and_then(|bt| bt.bc_index_seek(cur, &mut st, r));
        match step {
            Err(e) => break Err(e),
            Ok(IndexSeekStep::Done(c)) => break Ok(c),
            Ok(IndexSeekStep::Compare) => {
                let (c, _) = r.answer_probe(st.probe(), Some(&mut *host));
                st.answer(c);
            }
        }
    };
    host.index_search_leave();
    res
}

/// `sqlite3BtreeTransferRow(pDest, pSrc, iKey)` (btree.c:9814-9899): the payload of the row
/// `src` is on goes to `rec` and, when it does not stay on one page of the destination, to the
/// cell and the overflow pages of the destination. The source's reads and the destination's
/// page allocations alternate as in C.
#[allow(clippy::too_many_arguments)]
fn transfer_row<H: VdbeHost>(
    host: &mut H,
    ephem: &mut [Option<EphemBt>],
    src_at: (Option<usize>, i8),
    dst_at: (Option<usize>, i8),
    src: &mut BtCursor,
    dest_is_table: bool,
    key: i64,
    rec: &mut Vec<u8>,
) -> Result<()> {
    rec.clear();
    let mut st = btree_in(ephem, host, src_at.0, src_at.1)?.bc_transfer_src_begin(src)?;
    let mut td = btree_in(ephem, host, dst_at.0, dst_at.1)?.bc_transfer_dest_begin(
        dest_is_table,
        key,
        st.n_payload,
        st.n_local,
    )?;
    let mut res: Result<()> = Ok(());
    let mut chunk = Vec::new();
    if let Some(td) = td.as_mut() {
        loop {
            chunk.clear();
            chunk.resize(td.chunk_len(), 0);
            let step = btree_in(ephem, host, src_at.0, src_at.1)
                .and_then(|bt| bt.bc_transfer_src_read(&mut st, &mut chunk));
            if let Err(e) = step {
                res = Err(e);
                break;
            }
            rec.extend_from_slice(&chunk);
            match btree_in(ephem, host, dst_at.0, dst_at.1).and_then(|bt| bt.bc_transfer_dest_store(td, &chunk)) {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => {
                    res = Err(e);
                    break;
                }
            }
        }
    } else {
        // "memcpy(aOut, aIn, nIn)": the payload stays on the page
        rec.resize(st.n_payload as usize, 0);
        res = btree_in(ephem, host, src_at.0, src_at.1).and_then(|bt| bt.bc_transfer_src_read(&mut st, rec));
    }
    // releasePage(pPageOut); sqlite3PagerUnref(pPageIn);
    if let Some(td) = td {
        if let Ok(bt) = btree_in(ephem, host, dst_at.0, dst_at.1) {
            bt.bc_transfer_dest_finish(td, res.is_ok());
        }
    }
    if let Ok(bt) = btree_in(ephem, host, src_at.0, src_at.1) {
        bt.bc_transfer_src_finish(&mut st);
    }
    res
}

/// `vdbeIsMatchingIndexKey(pCur, bInt, mask, p, &res)`: `Ok(res)`, 0 for a match.
fn vdbe_is_matching_index_key<H: VdbeHost>(
    host: &mut H,
    ephem: &mut [Option<EphemBt>],
    pc: &mut VdbeCursor,
    b_int: bool,
    mask: u64,
    ki: &KeyInfoRt,
    a_mem: &[Mem],
) -> Result<i32> {
    let (btx, i_db) = (pc.btx, pc.i_db);
    let bt = btree_in(ephem, host, btx, i_db)?;
    let n_rec = bt.bc_payload_size(&mut pc.cur)?;
    if n_rec > 0x7fff_ffff {
        return Err(corrupt());
    }
    // (5 extra zero bytes: getVarint32 may read past the end of a corrupt record)
    let mut a_rec = vec![0u8; n_rec as usize + 5];
    bt.bc_payload(&mut pc.cur, 0, &mut a_rec[..n_rec as usize])?;
    let (sz_hdr, mut idx_hdr) = get_varint32(&a_rec, 0);
    if sz_hdr > 98307 {
        // rc = SQLITE_CORRUPT
        return Err(corrupt());
    }
    let mut res = 0;
    let mut idx_rec = sz_hdr;
    // "memset(&m, 0, sizeof(m)); m.enc = p->pKeyInfo->enc;" (vdbeaux.c:5546)
    let mut m = Mem { enc: ki.enc, ..Mem::default() };
    for ii in 0..usize::from(ki.n_all_field) {
        if idx_hdr as u32 >= sz_hdr {
            return Err(corrupt());
        }
        let (i_serial, n) = get_varint32(&a_rec, idx_hdr);
        idx_hdr += n;
        let n_serial = sqlite3_vdbe_serial_type_len(i_serial);
        if idx_rec + n_serial > n_rec {
            return Err(corrupt());
        }
        sqlite3_vdbe_serial_get(&a_rec[idx_rec as usize..], i_serial, &mut m);
        let Some(p_mem) = a_mem.get(ii) else {
            break;
        };
        if !vdbe_skip_field(mask, ii, p_mem, &m, b_int) {
            let coll = ki.a_coll.get(ii).and_then(|c| c.as_deref());
            // (an application collation's xCmp runs with the connection lent)
            res = sqlite3_mem_compare_h(Some(&mut *host), &m, p_mem, coll);
            if res != 0 {
                break;
            }
        }
        idx_rec += n_serial;
    }
    Ok(res)
}

/// `sqlite3VdbeFindIndexKey(pCur, pIdx, p, &res, bIntegrity)` with the mask of `pIdx`
/// computed by the host ([`VdbeHost::index_expr_mask`]): `Ok(res)`, 0 when the cursor was left
/// on a matching entry.
fn find_index_key<H: VdbeHost>(
    host: &mut H,
    ephem: &mut [Option<EphemBt>],
    pc: &mut VdbeCursor,
    mask: u64,
    ki: &KeyInfoRt,
    a_mem: &[Mem],
    b_integrity: bool,
) -> Result<i32> {
    let (btx, i_db) = (pc.btx, pc.i_db);
    let mut res = 1;
    if mask != 0 {
        // Move the cursor back BTREE_FDK_RANGE entries; at EOF scan the whole index.
        let mut done = false;
        let mut ii = 0;
        while !pc.cur.eof() && ii < BTREE_FDK_RANGE {
            done = !btree_in(ephem, host, btx, i_db)?.bc_previous(&mut pc.cur)?;
            ii += 1;
        }
        let mut n_step: i32 = if done {
            res = i32::from(btree_in(ephem, host, btx, i_db)?.bc_first(&mut pc.cur)?);
            -1
        } else {
            BTREE_FDK_RANGE * 2
        };
        while pc.cur.is_valid() {
            let mut ii = 0;
            while ii < n_step || n_step < 0 {
                res = vdbe_is_matching_index_key(host, ephem, pc, b_integrity, mask, ki, a_mem)?;
                if res == 0 {
                    break;
                }
                if !btree_in(ephem, host, btx, i_db)?.bc_next(&mut pc.cur)? {
                    // SQLITE_DONE -> SQLITE_OK
                    break;
                }
                ii += 1;
            }
            if n_step < 0 || res == 0 || b_integrity {
                break;
            }
            // the first, non-exhaustive search failed: search the entire index
            n_step = -1;
            res = i32::from(btree_in(ephem, host, btx, i_db)?.bc_first(&mut pc.cur)?);
        }
    }
    Ok(res)
}

/// `sqlite3VdbeFinishMoveto`
fn finish_moveto(bt: &mut Btree, pc: &mut VdbeCursor) -> Result<()> {
    let res = bt.bc_table_moveto(&mut pc.cur, pc.moveto_target, false)?;
    if res != 0 {
        return Err(corrupt());
    }
    crate::functions::note_search(1);
    pc.deferred_moveto = false;
    pc.cache_status = CACHE_STALE;
    Ok(())
}

/// `btreeRestoreCursorPosition` for a cursor of the machine: an index cursor in
/// `CURSOR_REQUIRESEEK` is sought with its saved key (`btreeMoveto`, the search of
/// [`index_moveto`]).
fn restore_cursor_position<H: VdbeHost>(host: &mut H, ephem: &mut [Option<EphemBt>], pc: &mut VdbeCursor) -> Result<()> {
    if pc.cur.e_state < CURSOR_REQUIRESEEK {
        return Ok(());
    }
    let (btx, i_db) = (pc.btx, pc.i_db);
    let bt = btree_in(ephem, host, btx, i_db)?;
    if bt.bc_needs_index_restore(&pc.cur) {
        let Some(ki) = pc.key_info.clone() else {
            return Err(corrupt());
        };
        let Some(key) = bt.bc_restore_index_begin(&mut pc.cur)? else {
            return Ok(());
        };
        let moved = (|| {
            let mems = sqlite3_vdbe_record_unpack(&ki, &key, usize::from(ki.n_key_field) + 1);
            if mems.is_empty() || mems.len() > usize::from(ki.n_all_field) {
                return Err(corrupt());
            }
            let mut r = UnpackedRecord::new(&ki, &mems, mems.len() as u16, 0);
            r.find_compare();
            index_moveto(&mut *host, ephem, btx, i_db, pc.pgno_root, &mut pc.cur, &mut r)
        })();
        return btree_in(ephem, host, btx, i_db)?.bc_restore_index_end(&mut pc.cur, key, moved);
    }
    bt.bc_cursor_restore(&mut pc.cur).map(|_| ())
}

/// `sqlite3VdbeHandleMovedCursor`
fn handle_moved_cursor<H: VdbeHost>(host: &mut H, ephem: &mut [Option<EphemBt>], pc: &mut VdbeCursor) -> Result<()> {
    let rc = restore_cursor_position(host, ephem, pc);
    let is_different_row = rc.is_err() || !pc.cur.is_valid();
    pc.cache_status = CACHE_STALE;
    // 821617a: `if( p->colCache ) p->pCache->cacheStatus = CACHE_STALE;`
    if let Some(c) = pc.p_cache.as_mut() {
        c.cache_status = CACHE_STALE;
    }
    if is_different_row {
        pc.null_row = true;
    }
    rc
}

/// `sqlite3VdbeCursorRestore`
#[inline]
fn cursor_restore<H: VdbeHost>(host: &mut H, ephem: &mut [Option<EphemBt>], pc: &mut VdbeCursor) -> Result<()> {
    if pc.cur.has_moved() {
        return handle_moved_cursor(host, ephem, pc);
    }
    Ok(())
}

/// `filterHash`
fn filter_hash(a_mem: &[Mem], op: &VdbeOp) -> u64 {
    let mut h: u64 = 0;
    let n = match op.p4 {
        P4::Int32(n) => n,
        _ => 0,
    };
    for i in op.p3..op.p3 + n {
        let p = &a_mem[i as usize];
        if p.flags & (MEM_INT | MEM_INT_REAL) != 0 {
            h = h.wrapping_add(p.i as u64);
        } else if p.flags & MEM_REAL != 0 {
            h = h.wrapping_add(p.int_value() as u64);
        } else if p.flags & MEM_STR != 0 {
            let n = p.z.len();
            h = h.wrapping_add(n as u64);
            if n >= 8 {
                h = h.wrapping_add(u64::from_le_bytes([p.z[0], p.z[1], p.z[2], p.z[3], p.z[4], p.z[5], p.z[6], p.z[7]]));
                let t = &p.z[n - 8..];
                h = h.wrapping_add(u64::from_le_bytes([t[0], t[1], t[2], t[3], t[4], t[5], t[6], t[7]]));
            } else {
                let mut x = [0u8; 8];
                x[..n].copy_from_slice(&p.z);
                h = h.wrapping_add(u64::from_le_bytes(x));
            }
        } else if p.flags & MEM_BLOB != 0 {
            let n = p.z.len();
            if n > 0 {
                let mut x = [0u8; 8];
                let k = n.min(8);
                x[..k].copy_from_slice(&p.z[..k]);
                h = h.wrapping_add(u64::from_le_bytes(x));
            }
            h = h.wrapping_add(n as u64);
            if p.flags & MEM_ZERO != 0 {
                h = h.wrapping_add(p.n_zero as u64);
            }
        }
    }
    h
}

/// A cheap digest of a register for the opcode trace (`--cfg sqliters_dtrace`): the SQL type
/// and value, independent of incidental representations.
pub fn mem_digest(m: &Mem) -> String {
    let f = m.flags;
    if f & (MEM_NULL | MEM_STR | MEM_INT | MEM_REAL | MEM_BLOB | MEM_INT_REAL) == 0 || f & MEM_AGG != 0 {
        return "U".to_owned();
    }
    let fnv = |z: &[u8]| -> u32 {
        let mut h: u32 = 2166136261;
        for &b in z {
            h = (h ^ u32::from(b)).wrapping_mul(16777619);
        }
        h
    };
    if f & MEM_NULL != 0 {
        "N".to_owned()
    } else if f & MEM_INT != 0 {
        format!("I{}", m.i)
    } else if f & MEM_INT_REAL != 0 {
        format!("J{}", m.i)
    } else if f & MEM_REAL != 0 {
        format!("R{:x}", m.r.to_bits())
    } else if f & MEM_STR != 0 {
        format!("S{}:{:x}", m.z.len(), fnv(&m.z))
    } else {
        let nz = if f & MEM_ZERO != 0 { m.n_zero } else { 0 };
        format!("B{}+{}:{:x}", m.z.len(), nz, fnv(&m.z))
    }
}

impl Vdbe {
    /// What `sqlite3VdbeDelete()` frees, for `sqlite3_stmt_status(SQLITE_STMTSTATUS_MEMUSED)`
    /// (vdbeapi.c:2233-2243, `db->pnBytesFreed`): the `Vdbe`, `aOp[]` with its run-time
    /// counters, `aMem[]`, `aVar[]` and `apCsr[]`, counted by the capacity of the containers
    /// the port really holds.
    pub fn memory_used(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.prog.memory_used()
            + self.rt.capacity() * std::mem::size_of::<OpRt>()
            + self.a_mem.capacity() * std::mem::size_of::<Mem>()
            + self.a_var.capacity() * std::mem::size_of::<Mem>()
            + self.ap_csr.capacity() * std::mem::size_of::<Option<Box<VdbeCursor>>>()
    }

    /// Exact bytes currently charged to `SQLITE_STATUS_MEMORY_USED` by this `Vdbe` and its
    /// owned `Mem` buffers (`SQLITE_DBSTATUS_STMT_USED`, `status.c:299-307`).
    pub fn budgeted_bytes(&self) -> usize {
        let own: usize = self
            .mem_guards
            .iter()
            .map(sqliters_types::membudget::MemGuard::tracked_bytes)
            .sum();
        let mems: usize = self.a_mem.iter().map(Mem::budgeted_bytes).sum();
        let vars: usize = self.a_var.iter().map(Mem::budgeted_bytes).sum();
        own + mems + vars
    }

    /// `sqlite3VdbeMakeReady` (the run-time allocation) + `sqlite3VdbeRewind`.
    pub fn new(prog: Arc<Program>) -> Vdbe {
        Self::new_with_guards(prog, Vec::new())
    }

    fn charge_runtime_guards(prog: &Program) -> Result<Vec<sqliters_types::membudget::MemGuard>> {
        let n_mem = prog.n_mem.max(1) as usize;
        let n_cursor = prog.n_cursor.max(0) as usize;
        let n_var = prog.n_var.max(0) as usize;
        let n_op = prog.a_op.len();
        let parts = [
            std::mem::size_of::<Self>(),
            (n_mem + 1) * std::mem::size_of::<Mem>(),
            n_cursor * std::mem::size_of::<Option<Box<VdbeCursor>>>(),
            n_var * std::mem::size_of::<Mem>(),
            n_op * std::mem::size_of::<OpRt>(),
        ];
        let mut guards = Vec::with_capacity(parts.len());
        for sz in parts {
            if sz > 0 {
                let g = sqliters_types::membudget::charge(
                    sz,
                    sqliters_types::membudget::Kind::Heap,
                )
                .map_err(|_| SqliteError::new(ErrorCode::NoMem, "out of memory"))?;
                guards.push(g);
            }
        }
        Ok(guards)
    }

    /// Fallible `sqlite3VdbeMakeReady` (`vdbeaux.c:2257`): charges the real runtime buffers
    /// (`Vdbe`, `aMem[]`, `apCsr[]`, `aVar[]`, `rt[]`) separately to the process memory budget
    /// just like C's separate `sqlite3DbMalloc*` calls, returning `SQLITE_NOMEM` on exhaustion.
    pub fn try_new(prog: Arc<Program>) -> Result<Vdbe> {
        let guards = Self::charge_runtime_guards(&prog)?;
        Ok(Self::new_with_guards(prog, guards))
    }

    /// Releases all budgeted memory, cursors, and scratch state so this `Box<Vdbe>` can be
    /// parked on the connection and rebound to a subsequent statement without re-allocating
    /// its outer `Vec` capacities.
    pub fn recycle_clear(&mut self) {
        self.mem_guards.clear();
        for m in &mut self.a_mem {
            m.set_null();
            if m.z.capacity() > 1024 {
                m.z = Vec::new();
            }
        }
        if self.a_mem.capacity() > 256 {
            self.a_mem.truncate(64);
            self.a_mem.shrink_to(64);
        }
        self.ap_csr.clear();
        for v in &mut self.a_var {
            v.set_null();
            if v.z.capacity() > 1024 {
                v.z = Vec::new();
            }
        }
        self.a_var.clear();
        self.once.clear();
        self.ephem.clear();
        self.a_agg.clear();
        self.a_rowset.clear();
        self.function_aux_data.clear();
        self.rt.clear();
        self.rt_ready = false;
        self.sort_callback_error = None;
        self.scratch.clear();
        self.unpack_scratch.clear();
        self.u_temp.clear();
        self.preformat_cell.clear();
        self.frames.clear();
        self.cur_sub = None;
        self.a_frame.clear();
        self.sub_rt.clear();
        self.tr_sql.clear();
        self.value_lists.clear();
        self.halt_rc = None;
    }

    /// Fallibly rebinds a recycled `Vdbe` to a new `Program`, preserving the exact `MemBudget`
    /// charge sequence of [`Self::try_new`] while reusing existing `Vec` allocations.
    pub fn try_rebind(&mut self, prog: Arc<Program>) -> Result<()> {
        let guards = Self::charge_runtime_guards(&prog)?;
        self.rebind_with_guards(prog, guards);
        Ok(())
    }

    /// Rebinds a recycled `Vdbe` to a new `Program` without extra budget guards (matches [`Self::new`]).
    pub fn rebind(&mut self, prog: Arc<Program>) {
        self.rebind_with_guards(prog, Vec::new());
    }

    fn rebind_with_guards(
        &mut self,
        prog: Arc<Program>,
        mem_guards: Vec<sqliters_types::membudget::MemGuard>,
    ) {
        let n_mem = prog.n_mem.max(1) as usize;
        let n_cursor = prog.n_cursor.max(0) as usize;
        let n_var = prog.n_var.max(0) as usize;
        let n_op = prog.a_op.len();
        self.init_p1 = prog.a_op.first().map_or(0, |op| op.p1);
        self.min_write_file_format = prog.min_write_file_format;
        self.once.clear();
        self.once.extend(prog.a_op.iter().map(|op| if op.opcode == OP_Once { op.p1 } else { 0 }));
        let target_mem = n_mem + 1;
        if self.a_mem.len() < target_mem {
            self.a_mem.resize_with(target_mem, || Mem { flags: MEM_UNDEFINED, enc: 1, ..Mem::default() });
        } else {
            self.a_mem.truncate(target_mem);
        }
        for m in &mut self.a_mem {
            m.set_flags(MEM_UNDEFINED);
            m.enc = 1;
            m.z.clear();
        }
        self.ap_csr.clear();
        self.ap_csr.resize_with(n_cursor, || None);
        self.a_var.clear();
        self.a_var.resize_with(n_var, Mem::null);
        self.rt.clear();
        self.rt.resize_with(n_op, || OpRt::None);
        self.rt_ready = false;
        self.prog = prog;
        self.mem_guards = mem_guards;
        self.pc = 0;
        self.cache_ctr = 1;
        self.result_row = (0, 0);
        self.a_counter = [0; 9];
        self.ephem.clear();
        self.a_agg.clear();
        self.a_rowset.clear();
        self.function_aux_data.clear();
        self.sort_callback_error = None;
        self.schema_mismatch = false;
        self.vtab_stmt_sp_opened = false;
        self.scratch.clear();
        self.unpack_scratch.clear();
        self.u_temp.clear();
        self.preformat_cell.clear();
        self.halted = false;
        self.expired = false;
        self.expired_on_reset = false;
        self.expire_seq = 0;
        self.expire_stamp_unset = true;
        self.expire_stamp = 0;
        self.writer_expire_stamp = 0;
        self.enc = TextEncoding::Utf8;
        self.n_vm_step = 0;
        self.call_steps = 0;
        self.n_change = 0;
        self.progress_limit = u64::MAX;
        self.progress_ops = 0;
        self.tr_pc = usize::MAX;
        self.err_pc = usize::MAX;
        self.frames.clear();
        self.cur_sub = None;
        self.a_frame.clear();
        self.sub_rt.clear();
        self.n_fk_constraint = 0;
        #[cfg(feature = "x-detailed-fk-errors")]
        {
            self.last_fk_detail = None;
        }
        #[cfg(feature = "x-resource-governor")]
        {
            self.gov_steps = 0;
            self.gov_rows = 0;
            self.gov_started = None;
            self.gov_mem_baseline = 0;
        }
        self.tr_sql.clear();
        self.tr_undef = false;
        self.not_halted = false;
        self.reset_schema_on_fault = 0;
        self.halt_rc = None;
        self.value_lists.clear();
    }

    fn new_with_guards(
        prog: Arc<Program>,
        mem_guards: Vec<sqliters_types::membudget::MemGuard>,
    ) -> Vdbe {
        let n_mem = prog.n_mem.max(1) as usize;
        let n_cursor = prog.n_cursor.max(0) as usize;
        let n_var = prog.n_var.max(0) as usize;
        let once: Vec<i32> = prog.a_op.iter().map(|op| if op.opcode == OP_Once { op.p1 } else { 0 }).collect();
        let init_p1 = prog.a_op.first().map_or(0, |op| op.p1);
        let n_op = prog.a_op.len();
        let mwf = prog.min_write_file_format;
        let sort_callback_error = None;
        Vdbe {
            prog,
            mem_guards,
            preformat_cell: Vec::new(),
            a_mem: vec![Mem { flags: MEM_UNDEFINED, enc: 1, ..Mem::default() }; n_mem + 1],
            ap_csr: (0..n_cursor).map(|_| None).collect(),
            a_var: vec![Mem::null(); n_var],
            pc: 0,
            cache_ctr: 1,
            result_row: (0, 0),
            init_p1,
            once,
            a_counter: [0; 9],
            ephem: Vec::new(),
            a_agg: Vec::new(),
            a_rowset: Vec::new(),
            function_aux_data: FunctionAuxDataStore::default(),
            rt: vec![OpRt::None; n_op],
            rt_ready: false,
            sort_callback_error,
            schema_mismatch: false,
            vtab_stmt_sp_opened: false,
            scratch: Vec::new(),
            unpack_scratch: Vec::new(),
            u_temp: Vec::new(),
            min_write_file_format: mwf,
            halted: false,
            expired: false,
            expired_on_reset: false,
            expire_seq: 0,
            expire_stamp_unset: true,
            expire_stamp: 0,
            writer_expire_stamp: 0,
            enc: TextEncoding::Utf8,
            n_vm_step: 0,
            call_steps: 0,
            n_change: 0,
            progress_limit: u64::MAX,
            progress_ops: 0,
            tr_pc: usize::MAX,
            err_pc: usize::MAX,
            frames: Vec::new(),
            cur_sub: None,
            a_frame: Vec::new(),
            sub_rt: Vec::new(),
            n_fk_constraint: 0,
            #[cfg(feature = "x-detailed-fk-errors")]
            last_fk_detail: None,
            #[cfg(feature = "x-resource-governor")]
            gov_steps: 0,
            #[cfg(feature = "x-resource-governor")]
            gov_rows: 0,
            #[cfg(feature = "x-resource-governor")]
            gov_started: None,
            #[cfg(feature = "x-resource-governor")]
            gov_mem_baseline: 0,
            tr_sql: String::new(),
            tr_undef: false,
            not_halted: false,
            reset_schema_on_fault: 0,
            halt_rc: None,
            value_lists: Vec::new(),
        }
    }

    /// `sqlite3_bind_*`: parameter `i` (1-based).
    pub fn bind(&mut self, i: usize, v: &Value) {
        if i >= 1 && i <= self.a_var.len() {
            self.a_var[i - 1].set_from_value(v);
        }
    }

    /// `sqlite3_bind_pointer`: `sqlite3VdbeMemSetPointer`
    pub fn bind_pointer(&mut self, i: usize, pointer: &sqliters_types::RuntimePointer) {
        if i >= 1 && i <= self.a_var.len() {
            self.a_var[i - 1].set_from_runtime_value(&sqliters_types::RuntimeValue::from_pointer(pointer.clone()));
        }
    }

    /// `sqlite3_bind_zeroblob`: `sqlite3VdbeMemSetZeroBlob` (no buffer for the zeros).
    pub fn bind_zeroblob(&mut self, i: usize, n: i32) {
        if i >= 1 && i <= self.a_var.len() {
            self.a_var[i - 1].set_zero_blob(n);
        }
    }

    /// Returns the opcode that failed in the most recent execution step.
    #[doc(hidden)]
    pub fn failed_opcode(&self) -> Option<u8> {
        self.prog.a_op.get(self.err_pc).map(|op| op.opcode)
    }

    /// Address and name of the instruction at the last statement error.
    pub fn failed_op(&self) -> String {
        match self.failed_opcode() {
            Some(opcode) => format!("{}:{}", self.err_pc, sqlite3_opcode_name(opcode)),
            None => "?".to_owned(),
        }
    }

    fn positioned_vtab_cursors(&self) -> impl Iterator<Item = &VCursor> {
        self.ap_csr
            .iter()
            .flatten()
            .filter_map(|c| c.vcur.as_ref())
            .filter(|v| !v.cur.eof())
    }

    /// The virtual tables the statement has an open cursor on that has a current row.
    pub fn positioned_vtabs(&self) -> Vec<Arc<P4Vtab>> {
        self.positioned_vtab_cursors()
            .map(|v| Arc::clone(&v.vt))
            .collect()
    }

    /// The positioned virtual tables whose cursors rely on the host's write guard.
    pub fn positioned_vtabs_needing_write_guard(&self) -> impl Iterator<Item = &P4Vtab> {
        self.positioned_vtab_cursors()
            .filter(|v| v.cur.needs_host_write_guard())
            .map(|v| v.vt.as_ref())
    }

    /// The row `OP_ResultRow` produced (`sqlite3_column_*`).
    pub fn result_row(&self) -> &[Mem] {
        &self.a_mem[self.result_row.0..self.result_row.0 + self.result_row.1]
    }

    /// Binds the collations of the program to the connection.
    fn make_rt<H: VdbeHost>(&mut self, host: &mut H) -> Result<()> {
        let prog = Arc::clone(&self.prog);
        self.rt = Self::bind_ops(&prog.a_op, host, None)?;
        self.rt_ready = true;
        Ok(())
    }

    /// The P4 operands of `a_op` bound to the connection (collations, key infos).
    fn bind_ops<H: VdbeHost>(
        a_op: &[VdbeOp],
        host: &mut H,
        scoped_sort: Option<(usize, &SortCallbackError, bool, Option<usize>)>,
    ) -> Result<Vec<OpRt>> {
        let mut rt = vec![OpRt::None; a_op.len()];
        let find_registered = |name: &str, host: &mut H, workers: bool| {
            let collation = if workers { host.find_worker_sort_collation(name) } else { host.find_collation(name) };
            collation.map(Arc::new).ok_or_else(|| {
                SqliteError::new(ErrorCode::Error, format!("no such collation sequence: {name}"))
            })
        };
        let find = |c: &CollSeq, host: &mut H| -> Result<Arc<CollRt>> {
            // (the CollSeq's xCmp: the application's when it replaced a built-in one)
            // (a sorter of the program may run on worker threads, vdbesort.c: the
            // application's function is called there too)
            if c.app_cmp
                && let Some(collation) = host.find_worker_sort_collation(&c.name)
            {
                return Ok(Arc::new(collation));
            }
            if let Some(mut b) = builtin_coll(&c.name) {
                b.enc = c.enc;
                return Ok(Arc::new(b));
            }
            find_registered(&c.name, host, true)
        };
        for (i, op) in a_op.iter().enumerate() {
            match &op.p4 {
                P4::CollSeq(c) => rt[i] = OpRt::Coll(find(c, host)?),
                P4::KeyInfo(k) => {
                    let k: &KeyInfo = k;
                    let sort = scoped_sort.filter(|(pc, _, _, _)| i == *pc);
                    let has_named = sort.is_some() && k.a_coll.iter().flatten()
                        .any(|coll| sqliters_types::Collation::from_name(&coll.name).is_none());
                    let mut a_coll = Vec::with_capacity(k.a_coll.len());
                    for (field, c) in k.a_coll.iter().enumerate() {
                        a_coll.push(match c {
                            Some(c) if sort.is_some_and(|(_, _, _, binary_slot)| binary_slot == Some(field))
                                && c.name.eq_ignore_ascii_case("BINARY") => {
                                let (_, error, workers, _) = sort.expect("checked sort address");
                                let registered = if c.enc != crate::vdbeaux::SQLITE_UTF8
                                    || (workers && host.sorter_has_stock_collation(&c.name))
                                {
                                    None
                                } else if workers {
                                    Some(find_registered(&c.name, host, true)?)
                                } else {
                                    host.find_collation(&c.name).map(Arc::new)
                                };
                                Some(match registered {
                                    Some(collation) => Arc::new(fallible_sort_collation(collation, error)?),
                                    None => find(c, host)?,
                                })
                            }
                            Some(c) if has_named && matches!(sqliters_types::Collation::from_name(&c.name),
                                Some(sqliters_types::Collation::NoCase | sqliters_types::Collation::RTrim)) => {
                                let (_, error, workers, _) = sort.expect("checked sort address");
                                let registered = if workers {
                                    host.find_worker_sort_collation(&c.name)
                                } else {
                                    host.find_collation(&c.name)
                                };
                                Some(match registered {
                                    Some(collation) => Arc::new(fallible_sort_collation(Arc::new(collation), error)?),
                                    None => find(c, host)?,
                                })
                            }
                            Some(c) if sort.is_some()
                                && if has_named { sqliters_types::Collation::from_name(&c.name).is_none() } else { field == 0 } => {
                                let (_, error, workers, _) = sort.expect("checked sort address");
                                let registered = find_registered(&c.name, host, workers)?;
                                Some(Arc::new(fallible_sort_collation(registered, error)?))
                            }
                            Some(c) => Some(find(c, host)?),
                            None => None,
                        });
                    }
                    rt[i] = OpRt::KeyInfo(Arc::new(KeyInfoRt {
                        enc: k.enc,
                        n_key_field: k.n_key_field,
                        n_all_field: k.n_all_field,
                        a_sort_flags: k.a_sort_flags.clone(),
                        a_coll,
                    }));
                }
                _ => {}
            }
        }
        Ok(rt)
    }

    /// `allocateCursor(p, iCur, nField, eCurType)`
    fn allocate_cursor<H: VdbeHost>(&mut self, host: &mut H, i_cur: usize, n_field: i32, e_cur_type: u8) -> Result<()> {
        if self.ap_csr[i_cur].is_some() {
            self.free_cursor(host, i_cur);
        }
        let n = n_field.max(0) as usize;
        let dummy = Box::new(BtCursor::detached());
        self.ap_csr[i_cur] = Some(Box::new(VdbeCursor {
            vcur: None,
            e_cur_type,
            i_db: 0,
            null_row: false,
            deferred_moveto: false,
            is_table: false,
            is_ephemeral: false,
            use_random_rowid: false,
            is_ordered: false,
            no_reuse: false,
            seek_hit: 0,
            alt_map_op: None,
            btx: None,
            seq_count: 0,
            cache_status: CACHE_STALE,
            seek_result: 0,
            p_alt_cursor: None,
            cur: dummy,
            parked: None,
            sorter: None,
            key_info: None,
            orders: Vec::new(),
            i_hdr_offset: 0,
            pgno_root: 0,
            n_field,
            n_hdr_parsed: 0,
            moveto_target: 0,
            a_offset: vec![0; n + 2],
            a_type: vec![0; n + 2],
            a_row: Vec::new(),
            a_row_ok: false,
            row_on_page: false,
            payload_size: 0,
            sz_row: 0,
            hdr_buf: Vec::new(),
            p_cache: None,
            #[cfg(feature = "cursor-hints")]
            cursor_hint_tbl_csr: None,
            #[cfg(feature = "column-used-mask")]
            mask_used: 0,
        }));
        Ok(())
    }

    /// `sqlite3VdbeFreeCursor(p, p->apCsr[i])`
    fn free_cursor<H: VdbeHost>(&mut self, host: &mut H, i_cur: usize) {
        let Some(pc) = self.ap_csr[i_cur].take() else {
            return;
        };
        self.free_cursor_nn(host, pc);
    }

    /// `sqlite3VdbeFreeCursorNN(p, pCx)`
    fn free_cursor_nn<H: VdbeHost>(&mut self, host: &mut H, mut pc: Box<VdbeCursor>) {
        if let Some(mut vc) = pc.vcur.take() {
            host.vtab_close(&vc.vt, vc.cur.as_mut());
        }
        if pc.e_cur_type == CURTYPE_BTREE {
            if let Some(id) = pc.parked.take()
                && let Some(bt) = host.btree(pc.i_db as usize)
            {
                bt.bc_unpark(id, &mut pc.cur);
            }
            match pc.btx {
                Some(x) => {
                    let mut close = false;
                    if let Some(e) = self.ephem.get_mut(x).and_then(|e| e.as_mut()) {
                        e.bt.bc_close_cursor(&mut pc.cur);
                        e.n_ref -= 1;
                        close = e.n_ref == 0;
                    }
                    if close && let Some(mut e) = self.ephem[x].take() {
                        // sqlite3BtreeClose of a BTREE_SINGLE b-tree with its last cursor
                        let _ = e.bt.close();
                    }
                }
                None => {
                    if let Some(bt) = host.btree(pc.i_db as usize) {
                        bt.bc_close_cursor(&mut pc.cur);
                    }
                }
            }
        }
    }

    /// `closeAllCursors` (`sqlite3VdbeHalt`): the cursors are closed in the order of their
    /// numbers. The end of the read transaction is the core's (`sqlite3VdbeHalt` →
    /// `vdbeCommit` for an autocommit statement).
    pub fn halt<H: VdbeHost>(&mut self, host: &mut H) {
        let mut later: Vec<Box<VdbeCursor>> = Vec::new();
        if !self.frames.is_empty() {
            // "for(pFrame=p->pFrame; pFrame->pParent; pFrame=pFrame->pParent);
            //  sqlite3VdbeFrameRestore(pFrame);": the cursors of the innermost frame are closed,
            // the root frame's state comes back; the frames in between are deleted after the
            // cursors of the main program (`pDelFrame`, `sqlite3VdbeFrameDelete`), outermost
            // first.
            for i in 0..self.ap_csr.len() {
                self.free_cursor(host, i);
            }
            for f in self.frames.iter_mut().skip(1) {
                later.extend(f.ap_csr.drain(..).flatten());
            }
            while let Some(f) = self.frames.pop() {
                self.restore_frame(host, f);
            }
            self.a_frame.clear();
        }
        for i in 0..self.ap_csr.len() {
            self.free_cursor(host, i);
        }
        for pc in later {
            self.free_cursor_nn(host, pc);
        }
        self.a_frame.clear();
        for e in self.ephem.iter_mut() {
            if let Some(mut e) = e.take() {
                let _ = e.bt.close();
            }
        }
        for a in self.a_agg.drain(..) {
            if let Some(AggCtx::Host(Some(id))) = a {
                // (vdbeMemClearExternAndSetNull: an accumulator that was never finalized)
                let _ = host.agg_finalize(id);
            }
        }
        self.a_rowset.clear();
        for mem in &mut self.a_mem {
            mem.clear_pointer();
            mem.owned_text = None;
        }
        self.function_aux_data.clear();
        self.halted = true;
    }

    /// `saveAllCursors(pBt, iRoot, pExcept)` for the cursors of the machine on ephemeral
    /// b-tree `btx`, root `root`, before a write through cursor `except`.
    /// The captured state of `sqlite3VdbePreUpdateHook(p, pCsr, op, zDb, pTab, iKey1, iReg,
    /// iBlobWrite)` (vdbeaux.c:5793): "if( HasRowid(pTab)==0 ){ iKey1 = iKey2 = 0; } else if(
    /// op==SQLITE_UPDATE ){ iKey2 = v->aMem[iReg].u.i; } else { iKey2 = iKey1; }"
    #[allow(clippy::too_many_arguments)]
    fn make_preupdate(
        &self,
        op: i32,
        t: &Arc<crate::vdbeaux::P4Table>,
        key1: i64,
        i_reg: usize,
        blobwrite: i32,
        n_field: i32,
        old_record: Vec<u8>,
    ) -> sqliters_types::PreUpdate {
        let table = t.pre.clone().unwrap_or_default();
        let (mut key1, mut key2) = (key1, key1);
        if table.pk_cols.is_some() {
            key1 = 0;
            key2 = 0;
        } else if op == PREUPDATE_UPDATE {
            key2 = self.a_mem[i_reg].i;
        }
        let (mut new_record, mut new_regs) = (Vec::new(), Vec::new());
        if op == PREUPDATE_INSERT {
            // ExpandBlob(pData)
            let m = &self.a_mem[i_reg];
            new_record = m.z.clone();
            if m.flags & MEM_ZERO != 0 {
                new_record.resize(m.z.len() + m.n_zero.max(0) as usize, 0);
            }
        } else if op == PREUPDATE_UPDATE {
            let end = (i_reg + 1 + n_field.max(0) as usize).min(self.a_mem.len());
            new_regs = self.a_mem[i_reg + 1..end].iter().map(Mem::to_value).collect();
        }
        sqliters_types::PreUpdate::new(
            op,
            self.frames.len() as i32,
            blobwrite,
            key1,
            key2,
            table,
            n_field,
            old_record,
            new_record,
            new_regs,
        )
    }

    fn save_all_cursors(&mut self, btx: usize, root: Pgno, except: usize) -> Result<()> {
        for i in (0..self.ap_csr.len()).rev() {
            if i == except {
                continue;
            }
            if let Some(pc) = self.ap_csr[i].as_deref_mut()
                && pc.e_cur_type == CURTYPE_BTREE
                && pc.btx == Some(btx)
                && pc.pgno_root == root
                && let Some(e) = self.ephem.get_mut(btx).and_then(|e| e.as_mut())
            {
                e.bt.bc_save_for_write(&mut pc.cur)?;
            }
        }
        for f in self.frames.iter_mut().rev() {
            for pc in f.ap_csr.iter_mut().rev().flatten() {
                if pc.e_cur_type == CURTYPE_BTREE
                    && pc.btx == Some(btx)
                    && pc.pgno_root == root
                    && let Some(e) = self.ephem.get_mut(btx).and_then(|e| e.as_mut())
                {
                    e.bt.bc_save_for_write(&mut pc.cur)?;
                }
            }
        }
        Ok(())
    }

    /// `saveAllCursors(pBt, iRoot, pExcept)` for the cursors of the machine on root `root` of
    /// database `i_db`, before a write through cursor `except` (`usize::MAX`: none): the most
    /// recently opened cursor first, as `BtShared.pCursor` lists them.
    fn save_db_cursors<H: VdbeHost>(&mut self, host: &mut H, i_db: i8, root: Pgno, except: usize) -> Result<()> {
        let Some(bt) = host.btree(i_db as usize) else {
            return Ok(());
        };
        for i in (0..self.ap_csr.len()).rev() {
            if i == except {
                continue;
            }
            if let Some(pc) = self.ap_csr[i].as_deref_mut()
                && pc.e_cur_type == CURTYPE_BTREE
                && pc.btx.is_none()
                && pc.i_db == i_db
                && pc.pgno_root == root
            {
                bt.bc_save_for_write(&mut pc.cur)?;
            }
        }
        // the cursors of the frames that called the running trigger program
        for f in self.frames.iter_mut().rev() {
            for pc in f.ap_csr.iter_mut().rev().flatten() {
                if pc.e_cur_type == CURTYPE_BTREE && pc.btx.is_none() && pc.i_db == i_db && pc.pgno_root == root {
                    bt.bc_save_for_write(&mut pc.cur)?;
                }
            }
        }
        Ok(())
    }

    /// `OP_Program` (the part after the recursion and depth checks): a frame for sub-program
    /// `sp`, called by the instruction at `pc` whose `P3` register `reg` keeps the frame
    /// (`pRt`). The sub-program runs from its first instruction afterwards.
    fn push_frame<H: VdbeHost>(&mut self, host: &mut H, sp: Arc<SubProgram>, pc: usize, op: &VdbeOp) -> Result<()> {
        let reg = op.p3 as usize;
        if self.a_frame.len() <= reg {
            self.a_frame.resize_with(reg + 1, || None);
        }
        // "if( (pRt->flags&MEM_Blob)==0 )": a new frame, its registers MEM_Undefined
        let child = match self.a_frame[reg].take() {
            Some(f) if self.a_mem[reg].flags & MEM_BLOB != 0 => f,
            _ => {
                let n_mem = (sp.n_mem + sp.n_csr + i32::from(sp.n_csr == 0)).max(1) as usize;
                let m = &mut self.a_mem[reg];
                m.z.clear();
                m.set_flags(MEM_BLOB);
                if let Some(r) = self.a_rowset.get_mut(reg) {
                    *r = None;
                }
                Box::new(FrameRt {
                    a_mem: vec![Mem { flags: MEM_UNDEFINED, enc: 1, ..Mem::default() }; n_mem + 1],
                    ap_csr: (0..sp.n_csr.max(0)).map(|_| None).collect(),
                    a_agg: Vec::new(),
                    a_rowset: Vec::new(),
                    a_frame: Vec::new(),
                })
            }
        };
        let key = Arc::as_ptr(&sp) as usize;
        let rt = match self.sub_rt.iter().position(|(k, _)| *k == key) {
            Some(i) => self.sub_rt.swap_remove(i).1,
            None => Self::bind_ops(&sp.a_op, host, None)?,
        };
        let FrameRt { a_mem, ap_csr, a_agg, a_rowset, a_frame } = *child;
        let n_op = sp.a_op.len();
        let frame = VdbeFrame {
            parent_sub: self.cur_sub.take(),
            a_mem: std::mem::replace(&mut self.a_mem, a_mem),
            ap_csr: std::mem::replace(&mut self.ap_csr, ap_csr),
            a_agg: std::mem::replace(&mut self.a_agg, a_agg),
            a_rowset: std::mem::replace(&mut self.a_rowset, a_rowset),
            function_aux_data: std::mem::take(&mut self.function_aux_data),
            a_frame: std::mem::replace(&mut self.a_frame, a_frame),
            rt: std::mem::replace(&mut self.rt, rt),
            // "memset(pFrame->aOnce, 0, (pProgram->nOp + 7)/8)"
            once: std::mem::replace(&mut self.once, vec![0; n_op]),
            pc,
            prog_p1: op.p1,
            prog_p2: op.p2,
            reg,
            token: sp.token,
            sub: Arc::clone(&sp),
            last_rowid: host.last_rowid(),
            n_change: self.n_change,
            n_db_change: host.db_changes(),
        };
        self.frames.push(frame);
        self.n_change = 0;
        self.cur_sub = Some(sp);
        Ok(())
    }

    /// `sqlite3VdbeFrameRestore(pFrame)`: the cursors of the running frame are closed and the
    /// state of the frame's parent comes back. The run time of the frame goes back into the
    /// parent's register `P3` of the `OP_Program`.
    fn restore_frame<H: VdbeHost>(&mut self, host: &mut H, f: VdbeFrame) {
        // closeCursorsInFrame(v)
        for i in 0..self.ap_csr.len() {
            self.free_cursor(host, i);
        }
        let child = Box::new(FrameRt {
            a_mem: std::mem::replace(&mut self.a_mem, f.a_mem),
            ap_csr: std::mem::replace(&mut self.ap_csr, f.ap_csr),
            a_agg: std::mem::replace(&mut self.a_agg, f.a_agg),
            a_rowset: std::mem::replace(&mut self.a_rowset, f.a_rowset),
            a_frame: std::mem::replace(&mut self.a_frame, f.a_frame),
        });
        let rt = std::mem::replace(&mut self.rt, f.rt);
        self.function_aux_data = f.function_aux_data;
        self.sub_rt.push((Arc::as_ptr(&f.sub) as usize, rt));
        self.once = f.once;
        self.cur_sub = f.parent_sub;
        if self.a_frame.len() <= f.reg {
            self.a_frame.resize_with(f.reg + 1, || None);
        }
        self.a_frame[f.reg] = Some(child);
        host.set_last_rowid(f.last_rowid);
        self.n_change = f.n_change;
        host.set_db_changes(f.n_db_change);
    }

    /// `aMem[i]` of the root frame (`OP_NewRowid` P3, `OP_MemMax` P1: the AUTOINCREMENT
    /// registers of the main program).
    fn root_mem(&mut self, i: usize) -> &mut Mem {
        match self.frames.first_mut() {
            Some(f) => &mut f.a_mem[i],
            None => &mut self.a_mem[i],
        }
    }

    /// The instructions being run (`p->aOp`).
    fn cur_ops(&self) -> &[VdbeOp] {
        match &self.cur_sub {
            Some(s) => &s.a_op,
            None => &self.prog.a_op,
        }
    }

    /// The collation of the `OP_CollSeq` in front of instruction `i_op`
    /// (`sqlite3GetFuncCollSeq`).
    fn func_coll_seq(&self, i_op: usize) -> Option<Arc<CollRt>> {
        if i_op == 0 {
            return None;
        }
        match &self.rt[i_op - 1] {
            OpRt::Coll(c) => Some(Arc::clone(c)),
            _ => None,
        }
    }

    /// `sqlite3VdbeRewind(p)`: the statement is ready to run (again) from its first
    /// instruction. Bound parameters (`aVar`), the run counter of `OP_Init` and the
    /// `sqlite3_stmt_status` counters are kept, as in C.
    /// vdbeblob.c:89-100, after the program's `OP_Column` read the header: the serial type
    /// `pC->aType[iCol]` (0 when the header does not reach the column) and the offset
    /// `pC->aType[iCol + pC->nField]` of the value of column `i_col` of cursor 0.
    pub fn blob_column(&self, i_col: usize) -> Option<(u32, u32)> {
        let pc = self.ap_csr.first()?.as_ref()?;
        let st = if (pc.n_hdr_parsed as usize) > i_col { *pc.a_type.get(i_col)? } else { 0 };
        Some((st, *pc.a_offset.get(i_col)?))
    }

    /// `pC->uc.pCursor` of cursor 0 (`Incrblob.pCsr`): the cursor parked in the cursor list of
    /// its b-tree while the program is paused at its `OP_ResultRow`.
    pub fn blob_cursor(&mut self) -> Option<&mut BcParked> {
        self.ap_csr.first_mut()?.as_mut()?.parked.as_mut()
    }

    pub fn rewind(&mut self) {
        self.pc = 0;
        self.cache_ctr = 1;
        self.result_row = (0, 0);
        for m in &mut self.a_mem {
            if m.flags != MEM_UNDEFINED || !m.z.is_empty() {
                m.set_flags(MEM_UNDEFINED);
                m.z.clear();
            }
        }
        self.halted = false;
        self.expired = false;
        self.expired_on_reset = false;
        self.expire_stamp_unset = true;
        self.vtab_stmt_sp_opened = false;
        self.n_change = 0;
        // sqlite3VdbeRewind: "p->nFkConstraint = 0"
        self.n_fk_constraint = 0;
        #[cfg(feature = "x-detailed-fk-errors")]
        {
            self.last_fk_detail = None;
        }
        #[cfg(feature = "x-resource-governor")]
        {
            self.gov_steps = 0;
            self.gov_rows = 0;
            self.gov_started = None;
            self.gov_mem_baseline = 0;
        }
        self.tr_pc = usize::MAX;
        self.err_pc = usize::MAX;
        self.not_halted = false;
        self.halt_rc = None;
        self.schema_mismatch = false;
        if let Some(error) = &self.sort_callback_error {
            *error.lock().unwrap() = None;
        }
    }

    fn sort_callback_error(&self) -> Option<SqliteError> {
        self.sort_callback_error.as_ref().and_then(|error| error.lock().unwrap().clone())
    }

    /// A callback's error is distinct from an OP_Transaction schema mismatch.
    #[doc(hidden)]
    pub fn has_sort_callback_error(&self) -> bool {
        self.sort_callback_error.as_ref().is_some_and(|error| error.lock().unwrap().is_some())
    }

    /// Whether this step stopped with the SQLITE_SCHEMA the program itself raised (OP_Transaction's
    /// cookie/generation check, vdbe.c:4376, or an expired statement, vdbe.c:9727).
    #[doc(hidden)]
    pub fn has_schema_mismatch(&self) -> bool {
        self.schema_mismatch
    }

    /// `sqlite3_stmt_status(pStmt, op, resetFlag)` for the counters the machine keeps
    /// (`SQLITE_STMTSTATUS_FULLSCAN_STEP` 1, `SORT` 2, `AUTOINDEX` 3, `VM_STEP` 4, `REPREPARE` 5, `RUN` 6,
    /// `FILTER_MISS` 7, `FILTER_HIT` 8).
    pub fn stmt_status(&mut self, op: usize, reset: bool) -> u32 {
        let Some(c) = self.a_counter.get_mut(op) else {
            return 0;
        };
        let v = *c;
        if reset {
            *c = 0;
        }
        v
    }

    /// The statement is suspended at a result row: its cursors on the b-trees of the
    /// connection join the cursor lists of those b-trees, so that a write or a rollback of
    /// another statement reaches them (`saveAllCursors`, `sqlite3BtreeTripAllCursors`).
    fn park_cursors<H: VdbeHost>(&mut self, host: &mut H) {
        for pc in self.ap_csr.iter_mut().flatten() {
            if pc.e_cur_type == CURTYPE_BTREE
                && pc.btx.is_none()
                && pc.parked.is_none()
                && let Some(bt) = host.btree(pc.i_db as usize)
            {
                pc.parked = Some(bt.bc_park(&mut pc.cur));
            }
        }
    }

    /// The statement runs again: its cursors come back from the cursor lists.
    fn unpark_cursors<H: VdbeHost>(&mut self, host: &mut H) {
        for pc in self.ap_csr.iter_mut().flatten() {
            if let Some(id) = pc.parked.take() {
                match host.btree(pc.i_db as usize) {
                    Some(bt) => {
                        bt.bc_unpark(id, &mut pc.cur);
                    }
                    None => {
                        *pc.cur = BtCursor::detached();
                        pc.cur.e_state = sqliters_btree::btcursor::CURSOR_FAULT;
                        pc.cur.skip_next = 4;
                    }
                }
            }
        }
    }

    /// The progress handler at C's cadence: "while( nVmStep>=nProgressLimit && db->xProgress!=0 )".
    #[cold]
    fn progress_check<H: VdbeHost>(&mut self, host: &mut H) -> Result<()> {
        while self.call_steps >= self.progress_limit && self.progress_ops != 0 {
            self.progress_limit += self.progress_ops;
            if host.progress_invoke()? {
                self.progress_limit = u64::MAX;
                return Err(SqliteError::new(ErrorCode::Interrupt, "interrupted"));
            }
        }
        Ok(())
    }

    /// `p->expired==1` as the opcodes of vdbe.c test it (3460 OP_TypeCheck, 4584 OP_OpenRead,
    /// 5990 OP_Insert, 6152 OP_Delete, 6907/7658 OP_IFindKey). A statement that runs while
    /// another one (a function it calls) expired the statements of the connection is expired
    /// (`sqlite3ExpirePreparedStatements` marks every `Vdbe`, the running one too).
    fn clear_expired<H: VdbeHost>(&mut self, host: &H) {
        // "p->expired = 0;": the expiry that happened so far is accounted for
        self.expired = false;
        if let Some(stamp) = host.c_expire_stamp(self.prog.btree_mask) {
            self.expire_stamp = stamp;
        }
        if let Some(stamp) = host.c_writer_expire_stamp() {
            self.writer_expire_stamp = stamp;
        }
    }

    fn is_expired<H: VdbeHost>(&mut self, host: &H) -> bool {
        if !self.expired && host.c_expire_stamp(self.prog.btree_mask).is_some_and(|stamp| stamp != self.expire_stamp) {
            self.expired = true;
        }
        if !self.expired
            && !self.prog.read_only
            && host.c_writer_expire_stamp().is_some_and(|stamp| stamp != self.writer_expire_stamp)
        {
            self.expired = true;
        }
        self.expired
    }

    /// `sqlite3VdbeExec(p)`: runs until the next result row (`Ok(true)`, `SQLITE_ROW`) or to
    /// the end (`Ok(false)`, `SQLITE_DONE`). On an error the statement has been halted
    /// (`sqlite3VdbeHalt`: its cursors are closed).
    pub fn exec<H: VdbeHost>(&mut self, host: &mut H) -> Result<bool> {
        self.exec_with_success_progress(host, false)
    }

    /// Execute to the next boundary, leaving DONE's final progress check to the caller.
    pub fn exec_defer_done_progress<H: VdbeHost>(&mut self, host: &mut H) -> Result<bool> {
        self.exec_with_success_progress(host, true)
    }

    /// Finish the progress check after the caller has finalized the successful write.
    pub fn complete_done_progress<H: VdbeHost>(&mut self, host: &mut H) -> Result<()> {
        self.progress_check(host)
    }

    fn exec_with_success_progress<H: VdbeHost>(
        &mut self,
        host: &mut H,
        defer_done_progress: bool,
    ) -> Result<bool> {
        if self.halted {
            return Ok(false);
        }
        if self.expire_stamp_unset {
            // the statement starts: expiries of the connection from now on expire it
            self.expire_stamp_unset = false;
            // vdbeapi.c:896 (trunk 4d0c238): p->enc = ENC(db) when the statement starts
            self.enc = host.text_encoding();
            if let Some(stamp) = host.c_expire_stamp(self.prog.btree_mask) {
                self.expire_stamp = stamp;
            }
            if let Some(stamp) = host.c_writer_expire_stamp() {
                self.writer_expire_stamp = stamp;
            }
        }
        self.not_halted = false;
        // A refusal outside the opcode loop (a register setter used by the host) has no
        // statement to end; it must not fail this statement.
        let _ = sqliters_types::membudget::take_malloc_failed();
        self.reset_schema_on_fault = 0;
        self.schema_mismatch = false;
        self.unpark_cursors(host);
        // "if( db->xProgress ){ iPrior = p->aCounter[SQLITE_STMTSTATUS_VM_STEP];
        //   nProgressLimit = db->nProgressOps - (iPrior % db->nProgressOps); }"
        self.call_steps = 0;
        self.progress_ops = host.progress_ops();
        self.progress_limit = if self.progress_ops != 0 {
            self.progress_ops - (u64::from(self.a_counter[SQLITE_STMTSTATUS_VM_STEP]) % self.progress_ops)
        } else {
            u64::MAX
        };
        // vdbeapi.c:939-946 (trunk 0fe0bc3, f600b79): track active VdbeExec and NO_VTAB depth.
        const SQLITE_PREPARE_NO_VTAB: u8 = 0x04;
        let no_vtab = (self.prog.prep_flags & SQLITE_PREPARE_NO_VTAB) != 0;
        host.enter_vdbe_exec();
        if no_vtab {
            host.enter_no_vtab_exec();
        }
        let mut r = self.exec_inner(host);
        if no_vtab {
            host.leave_no_vtab_exec();
        }
        host.leave_vdbe_exec();
        // vdbe.c:9734, 9745: `if( rc==SQLITE_IOERR_NOMEM ) sqlite3OomFault(db);`
        if matches!(&r, Err(e) if e.extended_code == sqliters_types::extended::SQLITE_IOERR_NOMEM) {
            r = Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
        }
        // no_mem: "sqlite3OomFault(db); sqlite3VdbeError(p, "out of memory"); rc = SQLITE_NOMEM_BKPT;"
        // (vdbe.c:9716; also `sqlite3_result_error_nomem`, vdbeapi.c:736: every NOMEM of the
        // statement's own allocations)
        if matches!(&r, Err(e) if e.code == ErrorCode::NoMem) {
            host.oom_fault();
        }
        if r.is_err() && !self.not_halted {
            // abort_due_to_error: sqlite3VdbeHalt(p) runs before falling through to vdbe_return.
            #[cfg(sqliters_dtrace)]
            {
                if sqliters_types::dtrace_enabled() && self.frames.is_empty() && self.tr_pc < self.cur_ops().len() && !self.halted {
                    self.trace_op(self.tr_pc);
                }
            }
            self.halt(host);
            #[cfg(feature = "x-reader-timeout")]
            if matches!(&r, Err(e) if e.code == ErrorCode::Interrupt && e.message == "reader transaction timed out") {
                host.release_timed_out_readers();
            }
        }
        if r.is_err() && self.reset_schema_on_fault > 0 {
            // abort_due_to_error: "if( resetSchemaOnFault>0 ){ sqlite3ResetOneSchema(...) }"
            host.reset_one_schema(self.reset_schema_on_fault - 1);
        }
        // vdbe_return: the progress handler once more, then the step counter.
        // When `defer_done_progress` is true, terminal (`Ok(false)` / `Err`) progress checks
        // are deferred until the caller commits or rolls back the write statement.
        if (!defer_done_progress || matches!(r, Ok(true)))
            && (r.is_ok() || self.halted)
            && self.call_steps >= self.progress_limit
            && self.progress_ops != 0
        {
            if let Err(e) = self.progress_check(host) {
                if let Err(orig) = &r {
                    // vdbe.c:9498: `if( p->zErrMsg==0 )` preserves an earlier error message.
                    r = Err(SqliteError::new(e.code, orig.message.clone()));
                } else {
                    if !self.halted && !self.not_halted {
                        self.halt(host);
                    }
                    r = Err(e);
                }
            }
        }
        self.a_counter[SQLITE_STMTSTATUS_VM_STEP] = self.a_counter[SQLITE_STMTSTATUS_VM_STEP].wrapping_add(self.call_steps as u32);
        match r {
            Ok(true) => {
                self.park_cursors(host);
                Ok(true)
            }
            Ok(false) => Ok(false),
            Err(e) => Err(e),
        }
    }

    #[allow(clippy::too_many_lines, clippy::cognitive_complexity)]
    fn exec_inner<H: VdbeHost>(&mut self, host: &mut H) -> Result<bool> {
        if !self.rt_ready {
            self.make_rt(host)?;
        }
        let prog = Arc::clone(&self.prog);
        let mut pc = self.pc as usize;
        // Locals of sqlite3VdbeExec: they start again at every call.
        let mut i_compare: i32 = 0;
        let mut col_cache_ctr: u32 = 0;
        let limit_length = host.limit_length();
        #[cfg(feature = "x-resource-governor")]
        let (gov_max_steps, gov_max_elapsed, gov_max_rows, gov_max_mem) = host.query_limits();
        #[cfg(feature = "x-resource-governor")]
        if self.gov_started.is_none()
            && (gov_max_elapsed.is_some() || gov_max_mem.is_some())
        {
            self.gov_started = Some(std::time::Instant::now());
            self.gov_mem_baseline = sqliters_types::membudget::memory_used().max(0) as usize;
        }
        #[cfg(feature = "x-reader-timeout")]
        if host.is_reader_timed_out() {
            return Err(SqliteError::new(
                ErrorCode::Interrupt,
                "reader transaction timed out",
            ));
        }
        // vdbe.c:925 (trunk 4d0c238): u8 encoding = p->enc;
        let stmt_enc = self.enc;
        #[cfg(feature = "stmt-scanstatus")]
        let b_stmt_scanstatus = host.stmt_scanstatus_enabled();
        let b_vdbe_trace = host.vdbe_trace_enabled();
        if b_vdbe_trace && pc == 0 && self.frames.is_empty() {
            println!("VDBE Trace:");
        }
        #[cfg(feature = "stmt-scanstatus")]
        let scan_counters = Arc::clone(&prog.scan_counters);
        #[cfg(sqliters_dtrace)]
        let mut tr_prev: Option<usize> = None;

        host.check_interrupt()?;

        macro_rules! jump {
            ($to:expr) => {{
                pc = $to as usize;
                continue;
            }};
        }
        // check_for_interrupt: the interrupt flag, then the progress handler
        macro_rules! check_int {
            () => {{
                host.check_interrupt()?;
                if self.call_steps >= self.progress_limit {
                    self.progress_check(host)?;
                }
            }};
        }
        macro_rules! jump_check {
            ($to:expr) => {{
                pc = $to as usize;
                check_int!();
                continue;
            }};
        }
        macro_rules! csr {
            ($i:expr) => {
                match self.ap_csr[$i as usize].as_deref_mut() {
                    Some(c) => c,
                    None => return Err(internal("cursor not open")),
                }
            };
        }
        // saveAllCursors(pBt, pgnoRoot, pCur) for the cursors of this statement, before a write
        // through cursor $ci
        macro_rules! save_cursors {
            ($ci:expr) => {{
                let (btx, i_db, root) = {
                    let c = csr!($ci);
                    (c.btx, c.i_db, c.pgno_root)
                };
                match btx {
                    Some(x) => self.save_all_cursors(x, root, $ci)?,
                    None => self.save_db_cursors(host, i_db, root, $ci)?,
                }
            }};
        }
        macro_rules! btree_of {
            ($pc:expr) => {
                match $pc.btx {
                    Some(x) => match self.ephem.get_mut(x).and_then(|e| e.as_mut()) {
                        Some(e) => &mut e.bt,
                        None => return Err(internal("ephemeral b-tree is closed")),
                    },
                    None => match host.btree($pc.i_db as usize) {
                        Some(b) => b,
                        None => return Err(internal("database has no b-tree")),
                    },
                }
            };
        }

        // `sqlite3BtreeIndexMoveto(pCur, pIdxKey, &res)` of the cursor `$pc` with the key `$r`
        // ([`index_moveto`]).
        macro_rules! index_moveto {
            ($pc:expr, $r:expr) => {
                index_moveto(&mut *host, &mut self.ephem, $pc.btx, $pc.i_db, $pc.pgno_root, &mut $pc.cur, &mut $r)?
            };
        }

        // One pass per frame switch: `a_op` is `p->aOp` (the main program or the sub-program of
        // the innermost frame).
        'frames: loop {
        let hold_sub = self.cur_sub.clone();
        let a_op: &[VdbeOp] = match &hold_sub {
            Some(s) => &s.a_op,
            None => &prog.a_op,
        };
        loop {
            let op = &a_op[pc];
            if b_vdbe_trace {
                let name = crate::opcodes::sqlite3_opcode_name(op.opcode);
                let p4 = crate::vdbeaux::sqlite3_vdbe_display_p4(op).unwrap_or_default();
                println!(
                    "{pc:4} {name:<13} {:4} {:4} {:4} {p4:<13} {:02x}",
                    op.p1, op.p2, op.p3, op.p5
                );
            }
            #[cfg(sqliters_dtrace)]
            {
                if sqliters_types::dtrace_enabled() {
                    if let Some(pp) = tr_prev {
                        self.trace_op(pp);
                    }
                    tr_prev = Some(pc);
                    self.tr_pc = pc;
                }
            }
            // "if( db->mallocFailed ) goto no_mem": a register buffer the previous opcode
            // could not allocate (`Mem::account()`)
            if sqliters_types::membudget::take_malloc_failed() {
                self.err_pc = pc;
                return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
            }
            self.n_vm_step += 1;
            self.call_steps += 1;
            self.err_pc = pc;
            #[cfg(feature = "x-resource-governor")]
            {
                self.gov_steps = self.gov_steps.saturating_add(1);
                if let Some(max_steps) = gov_max_steps
                    && self.gov_steps > max_steps
                {
                    return Err(SqliteError::new(
                        ErrorCode::Interrupt,
                        "query exceeded max_vm_steps limit",
                    ));
                }
                if (self.gov_steps & 63) == 0 {
                    if let Some(max_elapsed) = gov_max_elapsed
                        && let Some(started) = self.gov_started
                        && started.elapsed() >= max_elapsed
                    {
                        return Err(SqliteError::new(
                            ErrorCode::Interrupt,
                            "query timed out (max_elapsed exceeded)",
                        ));
                    }
                    if let Some(max_mem) = gov_max_mem {
                        let global_delta = (sqliters_types::membudget::memory_used().max(0)
                            as usize)
                            .saturating_sub(self.gov_mem_baseline);
                        let reg_bytes: usize = self.a_mem.iter().map(|m| m.z.len()).sum();
                        if global_delta.max(reg_bytes) > max_mem {
                            return Err(SqliteError::new(
                                ErrorCode::NoMem,
                                "query exceeded max_memory_bytes limit",
                            ));
                        }
                    }
                }
            }
            #[cfg(feature = "x-reader-timeout")]
            if (self.call_steps & 63) == 0 && host.is_reader_timed_out() {
                return Err(SqliteError::new(
                    ErrorCode::Interrupt,
                    "reader transaction timed out",
                ));
            }
            // vdbe.c:1009-1015, 9672-9676, 9761-9765 (`SQLITE_ENABLE_STMT_SCANSTATUS`):
            // count per-instruction executions and elapsed time via RAII drop guard.
            #[cfg(feature = "stmt-scanstatus")]
            struct CycleGuard<'a> {
                slot: Option<(&'a std::sync::atomic::AtomicI64, std::time::Instant)>,
            }
            #[cfg(feature = "stmt-scanstatus")]
            impl Drop for CycleGuard<'_> {
                #[inline]
                fn drop(&mut self) {
                    if let Some((counter, t0)) = self.slot {
                        let dt = (t0.elapsed().as_nanos() as i64).max(1);
                        counter.fetch_add(dt, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
            #[cfg(feature = "stmt-scanstatus")]
            let _scan_cycle_guard = if b_stmt_scanstatus && hold_sub.is_none() {
                if let Some(exec_slot) = scan_counters.n_exec.get(pc) {
                    exec_slot.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                CycleGuard {
                    slot: scan_counters.n_cycle.get(pc).map(|c| (c, std::time::Instant::now())),
                }
            } else {
                CycleGuard { slot: None }
            };
            // "Check to see if we need to simulate an interrupt" (SQLITE_TEST)
            if crate::functions::test_interrupt_tick() {
                host.interrupt_connection();
            }
            match op.opcode {
                OP_Goto => {
                    // vdbe.c:1125-1135 (SQLITE_DEBUG): "when the p5 flags is set on an OP_Goto, that
                    // means we should really jump back to the preceding OP_ReleaseReg instruction"
                    if op.p5 != 0 && sqliters_types::debug_enabled() {
                        jump_check!(op.p2 - 1)
                    }
                    jump_check!(op.p2)
                }

                // vdbe.c:8386–8393: OP_Expire.
                OP_Expire => {
                    if op.p1 == 0 {
                        host.expire_prepared_statements(op.p2 != 0);
                    }
                    if op.p2 != 0 {
                        self.expired_on_reset = true;
                    } else {
                        self.expired = true;
                    }
                }

                OP_Gosub => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    m.set_flags(MEM_INT);
                    m.i = pc as i64;
                    jump_check!(op.p2);
                }

                OP_Return => {
                    let m = &self.a_mem[op.p1 as usize];
                    if m.flags & MEM_INT != 0 {
                        pc = m.i as usize;
                    }
                }

                OP_InitCoroutine => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    m.i = i64::from(op.p3 - 1);
                    m.set_flags(MEM_INT);
                    if op.p2 != 0 {
                        jump!(op.p2);
                    }
                }

                OP_EndCoroutine => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    let caller = &a_op[m.i as usize];
                    m.i = pc as i64 - 1;
                    jump!(caller.p2);
                }

                OP_Yield => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    m.set_flags(MEM_INT);
                    let pc_dest = m.i as usize;
                    m.i = pc as i64;
                    pc = pc_dest;
                }

                OP_HaltIfNull | OP_Halt => {
                    if op.opcode == OP_HaltIfNull && self.a_mem[op.p3 as usize].flags & MEM_NULL == 0 {
                        pc += 1;
                        continue;
                    }
                    if !self.frames.is_empty() && op.p1 == 0 {
                        // Halt the sub-program: control returns to the parent frame.
                        let f = self.frames.pop().ok_or_else(|| internal("frame"))?;
                        // sqlite3VdbeSetChanges(db, p->nChange)
                        host.set_changes(self.n_change);
                        let mut pcx = f.pc;
                        if op.p2 == OE_IGNORE {
                            // the sub-program throws IGNORE: P2 of the calling OP_Program
                            pcx = (f.prog_p2 - 1) as usize;
                        }
                        self.restore_frame(host, f);
                        #[cfg(sqliters_dtrace)]
                        {
                            // (C prints the halted instruction against the parent's aOp: out of
                            // range, unless the parent runs the same sub-program — recursion)
                            let same = match (&hold_sub, &self.cur_sub) {
                                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                                _ => false,
                            };
                            if !same {
                                tr_prev = None;
                            }
                        }
                        pc = pcx + 1;
                        continue 'frames;
                    }
                    #[cfg(sqliters_dtrace)]
                    {
                        // (in a frame C prints the halted instruction against the main program's
                        // aOp, which sqlite3VdbeHalt has restored: out of range)
                        if sqliters_types::dtrace_enabled() && self.frames.is_empty() {
                            self.trace_op(pc);
                        }
                        // (printed once: not again on the error path of `exec`)
                        self.tr_pc = usize::MAX;
                    }
                    self.pc = pc as i32;
                    if op.p1 != 0 {
                        // p->rc = pOp->p1: the error of the program
                        // `sqlite3VdbeError()` is `sqlite3VMPrintf()` (printf.c:1479-1488): `zBase[70]`,
                        // `mxAlloc = aLimit[SQLITE_LIMIT_LENGTH]`; a TOOBIG result is NULL (`zErrMsg`
                        // stays NULL, vdbe.c:1391-1411). At run time `db->pParse` is NULL, so
                        // `sqlite3ErrorToParser()` has nothing to do.
                        let lim = usize::try_from(limit_length).unwrap_or(0);
                        let vm = |fmt: &[u8], args: &[Value]| -> Option<Vec<u8>> { crate::printf::sqlite3_vmprintf(fmt, args, lim).ok() };
                        let msg: Option<Vec<u8>> = if op.p3 > 0 && !op.p4.is_used() {
                            let m = &self.a_mem[op.p3 as usize];
                            let mut t = m.clone();
                            if t.flags & (MEM_STR | MEM_BLOB) == 0 && t.flags & MEM_NULL == 0 {
                                t.stringify(false);
                            }
                            // sqlite3ValueText requests UTF-8 before reporting the error.
                            t.change_encoding(sqliters_types::TextEncoding::Utf8 as u8);
                            vm(b"%s", &[Value::RawText(t.z.to_vec())])
                        } else if op.p5 != 0 {
                            const AZ: [&str; 4] = ["NOT NULL", "UNIQUE", "CHECK", "FOREIGN KEY"];
                            let first = vm(b"%s constraint failed", &[Value::Text(AZ[(op.p5 as usize - 1).min(3)].to_owned())]);
                            if let Some(z) = p4_text(&op.p4) {
                                // p->zErrMsg = sqlite3MPrintf(db, "%z: %s", p->zErrMsg, pOp->p4.z)
                                let zf = first.map_or(Value::Null, |f| Value::RawText(f));
                                vm(b"%z: %s", &[zf, Value::RawText(z.to_vec())])
                            } else {
                                #[cfg(feature = "x-detailed-fk-errors")]
                                if op.p5 == 4
                                    && let Some(detail) = self.last_fk_detail.as_deref()
                                {
                                    let zf = first.map_or(Value::Null, |f| Value::RawText(f));
                                    vm(b"%z: %s", &[zf, Value::RawText(detail.as_bytes().to_vec())])
                                } else {
                                    first
                                }
                                #[cfg(not(feature = "x-detailed-fk-errors"))]
                                {
                                    first
                                }
                            }
                        } else {
                            vm(b"%s", &[Value::RawText(p4_text(&op.p4).unwrap_or(&[]).to_vec())])
                        };
                        // TOOBIG leaves p->zErrMsg NULL: sqlite3_errmsg() is then sqlite3ErrStr(rc)
                        // (vdbeaux.c sqlite3VdbeTransferError -> sqlite3Error(db, rc); main.c sqlite3_errmsg)
                        let msg = msg.unwrap_or_else(|| error_code_of((op.p1 & 0xff) as u8).as_str().as_bytes().to_vec());
                        let msg = String::from_utf8(msg).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
                        let code = (op.p1 & 0xff) as u8;
                        let ec = error_code_of(code);
                        let mut e = SqliteError::with_extended(op.p1, msg);
                        e.code = ec;
                        // p->errorAction = (u8)pOp->p2
                        e.conflict_effect = match op.p2 {
                            OE_ROLLBACK => ConflictResolutionEffect::Rollback,
                            OE_FAIL => ConflictResolutionEffect::Fail,
                            _ => ConflictResolutionEffect::Abort,
                        };
                        return Err(e);
                    }
                    self.halt(host);
                    return Ok(false);
                }

                OP_Integer => {
                    let m = &mut self.a_mem[op.p2 as usize];
                    m.set_flags(MEM_INT);
                    m.i = i64::from(op.p1);
                }

                OP_Int64 => {
                    let m = &mut self.a_mem[op.p2 as usize];
                    m.set_flags(MEM_INT);
                    m.i = int32_to_64(op.p1, op.p3);
                }

                OP_Real => {
                    let m = &mut self.a_mem[op.p2 as usize];
                    m.set_flags(MEM_REAL);
                    m.r = f64::from_bits(int32_to_64(op.p1, op.p3) as u64);
                }

                OP_String8 | OP_String => {
                    let (rewritten, z) = match &self.rt[pc] {
                        OpRt::LimitTextString8(bytes) => (false, bytes.as_slice()),
                        OpRt::LimitTextString(bytes) => (true, bytes.as_slice()),
                        _ => (false, p4_text(&op.p4).unwrap_or(&[])),
                    };
                    // sqlite3Strlen30(pOp->p4.z)
                    let n = if rewritten {
                        z.len()
                    } else if op.opcode == OP_String8 {
                        z.iter().position(|&b| b == 0).unwrap_or(z.len())
                    } else {
                        (op.p1.max(0) as usize).min(z.len())
                    };
                    if !rewritten && n as i64 > i64::from(limit_length) {
                        return Err(too_big());
                    }
                    let limit_literal = false;
                    let is_blob = op.p3 > 0 && self.a_mem[op.p3 as usize].i == i64::from(op.p5);
                    let encoding = stmt_enc;
                    let m = &mut self.a_mem[op.p2 as usize];
                    m.z.clear();
                    if !rewritten && op.opcode == OP_String8 && encoding != sqliters_types::TextEncoding::Utf8 {
                        m.z = crate::utf::translate_bytes(&z[..n], 1, encoding as u8);
                        if m.z.len() as i64 > i64::from(limit_length) {
                            // C replaces P4 before the encoded length check and keeps OP_String8 on failure.
                            if limit_literal {
                                self.rt[pc] = OpRt::LimitTextString8(Arc::new(m.z.clone()));
                            }
                            return Err(too_big());
                        }
                    } else {
                        m.z.extend_from_slice(&z[..n]);
                    }
                    if !rewritten && limit_literal {
                        self.rt[pc] = OpRt::LimitTextString(Arc::new(m.z.clone()));
                    }
                    m.enc = encoding as u8;
                    m.set_flags(if is_blob { MEM_BLOB | MEM_TERM } else { MEM_STR | MEM_TERM });
                    crate::functions::note_max_blobsize(&self.a_mem[op.p2 as usize]);
                }

                OP_BeginSubrtn | OP_Null => {
                    let null_flag = if op.p1 != 0 { MEM_NULL | MEM_CLEARED } else { MEM_NULL };
                    for i in op.p2 as usize..=op.p2.max(op.p3) as usize {
                        if self.a_mem[i].flags & MEM_AGG != 0
                            && let Some(AggCtx::Host(Some(id))) =
                                self.a_agg.get_mut(i).and_then(Option::take)
                        {
                            // sqlite3VdbeMemSetNull releases the previous accumulator.
                            let _ = host.agg_finalize(id);
                        }
                        self.a_mem[i].set_null();
                        self.a_mem[i].flags = null_flag;
                    }
                }

                OP_SoftNull => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    m.flags = (m.flags & !(MEM_UNDEFINED | MEM_AFF_MASK)) | MEM_NULL;
                }

                OP_Blob => {
                    // vdbe.c:1643 (trunk 29f99a5): raise SQLITE_TOOBIG if longer than SQLITE_LIMIT_LENGTH
                    if op.p1 > limit_length {
                        return Err(too_big());
                    }
                    let encoding = stmt_enc as u8;
                    let m = &mut self.a_mem[op.p2 as usize];
                    match &op.p4 {
                        P4::Dynamic(z) => {
                            let n = (op.p1.max(0) as usize).min(z.len());
                            m.set_blob(&z[..n]);
                            // "pOut->enc = encoding;"
                            m.enc = encoding;
                        }
                        P4::Static(z) => {
                            let z = z.as_bytes();
                            let n = (op.p1.max(0) as usize).min(z.len());
                            m.set_blob(&z[..n]);
                            m.enc = encoding;
                        }
                        _ => {
                            m.set_zero_blob(op.p1);
                            m.expand_blob();
                        }
                    }
                    m.enc = encoding;
                    crate::functions::note_max_blobsize(&self.a_mem[op.p2 as usize]);
                }

                OP_Variable => {
                    let v = &self.a_var[op.p1 as usize - 1];
                    if v.too_big(limit_length) {
                        return Err(too_big());
                    }
                    let mut m = v.clone();
                    m.flags |= MEM_FROM_BIND;
                    self.a_mem[op.p2 as usize] = m;
                    crate::functions::note_max_blobsize(&self.a_mem[op.p2 as usize]);
                }

                OP_Move => {
                    let mut n = op.p3;
                    let mut p1 = op.p1 as usize;
                    let mut p2 = op.p2 as usize;
                    loop {
                        // sqlite3VdbeMemMove(pOut, pIn1)
                        let v = std::mem::replace(&mut self.a_mem[p1], Mem::null());
                        self.a_mem[p2] = v;
                        if !self.a_agg.is_empty() || !self.a_rowset.is_empty() {
                            self.move_side(p1, p2);
                        }
                        p1 += 1;
                        p2 += 1;
                        n -= 1;
                        if n <= 0 {
                            break;
                        }
                    }
                }

                OP_Copy => {
                    let mut n = op.p3;
                    let mut p1 = op.p1 as usize;
                    let mut p2 = op.p2 as usize;
                    loop {
                        let v = self.a_mem[p1].clone();
                        let out = &mut self.a_mem[p2];
                        *out = v;
                        // sqlite3VdbeMemCopy() -> sqlite3VdbeMemMakeWriteable()
                        out.account();
                        if out.flags & MEM_SUBTYPE != 0 && op.p5 & 0x0002 != 0 {
                            out.clear_pointer();
                            out.flags &= !MEM_SUBTYPE;
                        }
                        if n == 0 {
                            break;
                        }
                        n -= 1;
                        p1 += 1;
                        p2 += 1;
                    }
                }

                OP_SCopy => {
                    let v = self.a_mem[op.p1 as usize].clone();
                    self.a_mem[op.p2 as usize] = v;
                }

                OP_IntCopy => {
                    let v = self.a_mem[op.p1 as usize].i;
                    self.a_mem[op.p2 as usize].set_int64(v);
                }

                OP_ResultRow => {
                    if sqliters_types::membudget::take_malloc_failed() {
                        return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
                    }
                    #[cfg(feature = "x-resource-governor")]
                    {
                        self.gov_rows = self.gov_rows.saturating_add(1);
                        if let Some(max_rows) = gov_max_rows
                            && self.gov_rows > max_rows
                        {
                            return Err(SqliteError::new(
                                ErrorCode::Interrupt,
                                "query exceeded max_result_rows limit",
                            ));
                        }
                    }
                    self.cache_ctr = (self.cache_ctr.wrapping_add(2)) | 1;
                    self.result_row = (op.p1 as usize, op.p2 as usize);
                    #[cfg(sqliters_dtrace)]
                    {
                        if sqliters_types::dtrace_enabled() {
                            self.trace_op(pc);
                        }
                    }
                    self.pc = pc as i32 + 1;
                    return Ok(true);
                }

                OP_Concat => {
                    let (p1, p2, p3) = (op.p1 as usize, op.p2 as usize, op.p3 as usize);
                    let flags1 = self.a_mem[p1].flags;
                    let encoding = stmt_enc;
                    if (flags1 | self.a_mem[p2].flags) & MEM_NULL != 0 {
                        self.a_mem[p3].set_null();
                    } else {
                        // (the string forms are computed on copies: C restores the flags of
                        // the operands afterwards)
                        let mut a = self.a_mem[p1].clone();
                        if a.flags & (MEM_STR | MEM_BLOB) == 0 {
                            a.stringify(false);
                            if encoding != sqliters_types::TextEncoding::Utf8 {
                                let text = String::from_utf8_lossy(&a.z).into_owned();
                                a.z.clear();
                                encoding.encode_into(&text, &mut a.z);
                                a.enc = encoding as u8;
                            }
                        } else if a.flags & MEM_ZERO != 0 {
                            a.expand_blob();
                        }
                        let mut b = self.a_mem[p2].clone();
                        if b.flags & (MEM_STR | MEM_BLOB) == 0 {
                            b.stringify(false);
                            if encoding != sqliters_types::TextEncoding::Utf8 {
                                let text = String::from_utf8_lossy(&b.z).into_owned();
                                b.z.clear();
                                encoding.encode_into(&text, &mut b.z);
                                b.enc = encoding as u8;
                            }
                        } else if b.flags & MEM_ZERO != 0 {
                            b.expand_blob();
                        }
                        let n_byte = a.z.len() as i64 + b.z.len() as i64;
                        if n_byte > i64::from(limit_length) {
                            return Err(too_big());
                        }
                        let out = &mut self.a_mem[p3];
                        let mut z = b.z;
                        z.extend_from_slice(&a.z);
                        if encoding != sqliters_types::TextEncoding::Utf8 { z.truncate(z.len() & !1); }
                        out.z = z;
                        out.set_type_flag(MEM_STR);
                        out.flags |= MEM_TERM;
                        out.enc = encoding as u8;
                        // "if( sqlite3VdbeMemGrow(pOut, (int)nByte+3, pOut==pIn2) ) goto no_mem"
                        out.account();
                    }
                    crate::functions::note_max_blobsize(&self.a_mem[op.p3 as usize]);
                }

                OP_Add | OP_Subtract | OP_Multiply | OP_Divide | OP_Remainder => {
                    let (p1, p2, p3) = (op.p1 as usize, op.p2 as usize, op.p3 as usize);
                    let mut type1 = self.a_mem[p1].flags;
                    let mut type2 = self.a_mem[p2].flags;
                    // 0: int result in i_b, 1: fp math, 2: null
                    let mut state = 1u8;
                    let mut i_b: i64 = 0;
                    let mut int_math = type1 & type2 & MEM_INT != 0;
                    if !int_math {
                        if (type1 | type2) & MEM_NULL != 0 {
                            state = 2;
                        } else {
                            type1 = self.a_mem[p1].numeric_type();
                            type2 = self.a_mem[p2].numeric_type();
                            if type1 & type2 & MEM_INT != 0 {
                                int_math = true;
                            }
                        }
                    }
                    if int_math {
                        let i_a = self.a_mem[p1].i;
                        i_b = self.a_mem[p2].i;
                        state = 0;
                        match op.opcode {
                            OP_Add => match i_b.checked_add(i_a) {
                                Some(v) => i_b = v,
                                None => state = 1,
                            },
                            OP_Subtract => match i_b.checked_sub(i_a) {
                                Some(v) => i_b = v,
                                None => state = 1,
                            },
                            OP_Multiply => match i_b.checked_mul(i_a) {
                                Some(v) => i_b = v,
                                None => state = 1,
                            },
                            OP_Divide => {
                                if i_a == 0 {
                                    state = 2;
                                } else if i_a == -1 && i_b == SMALLEST_INT64 {
                                    state = 1;
                                } else {
                                    i_b /= i_a;
                                }
                            }
                            _ => {
                                if i_a == 0 {
                                    state = 2;
                                } else {
                                    let d = if i_a == -1 { 1 } else { i_a };
                                    i_b %= d;
                                }
                            }
                        }
                    }
                    if state == 1 {
                        // fp_math
                        let r_a = self.a_mem[p1].real_value();
                        let mut r_b = self.a_mem[p2].real_value();
                        let mut null = false;
                        match op.opcode {
                            OP_Add => r_b += r_a,
                            OP_Subtract => r_b -= r_a,
                            OP_Multiply => r_b *= r_a,
                            OP_Divide => {
                                if r_a == 0.0 {
                                    null = true;
                                } else {
                                    r_b /= r_a;
                                }
                            }
                            _ => {
                                let mut i_a = self.a_mem[p1].int_value();
                                let i_b2 = self.a_mem[p2].int_value();
                                if i_a == 0 {
                                    null = true;
                                } else {
                                    if i_a == -1 {
                                        i_a = 1;
                                    }
                                    r_b = (i_b2 % i_a) as f64;
                                }
                            }
                        }
                        if null || r_b.is_nan() {
                            state = 2;
                        } else {
                            let out = &mut self.a_mem[p3];
                            out.r = r_b;
                            out.set_type_flag(MEM_REAL);
                        }
                    } else if state == 0 {
                        let out = &mut self.a_mem[p3];
                        out.i = i_b;
                        out.set_type_flag(MEM_INT);
                    }
                    if state == 2 {
                        self.a_mem[p3].set_null();
                    }
                }

                OP_CollSeq => {
                    if op.p1 != 0 {
                        self.a_mem[op.p1 as usize].set_int64(0);
                    }
                }

                OP_BitAnd | OP_BitOr | OP_ShiftLeft | OP_ShiftRight => {
                    let (p1, p2, p3) = (op.p1 as usize, op.p2 as usize, op.p3 as usize);
                    if (self.a_mem[p1].flags | self.a_mem[p2].flags) & MEM_NULL != 0 {
                        self.a_mem[p3].set_null();
                    } else {
                        let mut i_a = self.a_mem[p2].int_value();
                        let mut i_b = self.a_mem[p1].int_value();
                        let mut o = op.opcode;
                        if o == OP_BitAnd {
                            i_a &= i_b;
                        } else if o == OP_BitOr {
                            i_a |= i_b;
                        } else if i_b != 0 {
                            // If shifting by a negative amount, shift in the other direction
                            if i_b < 0 {
                                o = 2 * OP_ShiftLeft + 1 - o;
                                i_b = if i_b > -64 { -i_b } else { 64 };
                            }
                            if i_b >= 64 {
                                i_a = if i_a >= 0 || o == OP_ShiftLeft { 0 } else { -1 };
                            } else {
                                let mut u_a = i_a as u64;
                                if o == OP_ShiftLeft {
                                    u_a <<= i_b;
                                } else {
                                    u_a >>= i_b;
                                    // Sign-extend on a right shift of a negative number
                                    if i_a < 0 {
                                        u_a |= u64::MAX << (64 - i_b);
                                    }
                                }
                                i_a = u_a as i64;
                            }
                        }
                        let out = &mut self.a_mem[p3];
                        out.i = i_a;
                        out.set_type_flag(MEM_INT);
                    }
                }

                OP_AddImm => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    m.integerify();
                    m.i = m.i.wrapping_add(i64::from(op.p2));
                }

                OP_MustBeInt => {
                    if !self.a_mem[op.p1 as usize].must_be_integer() {
                        if op.p2 == 0 {
                            return Err(SqliteError::new(ErrorCode::Mismatch, "datatype mismatch"));
                        }
                        jump!(op.p2);
                    }
                }

                OP_RealAffinity => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    if m.flags & (MEM_INT | MEM_INT_REAL) != 0 {
                        m.realify();
                    }
                }

                OP_Cast => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    m.expand_blob();
                    m.cast_with_encoding(op.p2 as u8, stmt_enc as u8);
                    crate::functions::note_max_blobsize(&self.a_mem[op.p1 as usize]);
                }

                OP_Eq | OP_Ne | OP_Lt | OP_Le | OP_Gt | OP_Ge => {
                    let (p1, p3) = (op.p1 as usize, op.p3 as usize);
                    let mut flags1 = self.a_mem[p1].flags;
                    let mut flags3 = self.a_mem[p3].flags;
                    let (lt, eq, gt) = match op.opcode {
                        OP_Eq => (false, true, false),
                        OP_Ne => (true, false, true),
                        OP_Lt => (true, false, false),
                        OP_Le => (true, true, false),
                        OP_Gt => (false, false, true),
                        _ => (false, true, true),
                    };
                    if flags1 & flags3 & MEM_INT != 0 {
                        // Common case of comparison of two integers
                        let a = self.a_mem[p3].i;
                        let b = self.a_mem[p1].i;
                        if a > b {
                            if gt {
                                jump!(op.p2);
                            }
                            i_compare = 1;
                        } else if a < b {
                            if lt {
                                jump!(op.p2);
                            }
                            i_compare = -1;
                        } else {
                            if eq {
                                jump!(op.p2);
                            }
                            i_compare = 0;
                        }
                        pc += 1;
                        continue;
                    }
                    let res: i32;
                    if (flags1 | flags3) & MEM_NULL != 0 {
                        // One or both operands are NULL
                        if op.p5 & SQLITE_NULLEQ != 0 {
                            // If SQLITE_NULLEQ is set (which will only happen if the operator
                            // is OP_Eq or OP_Ne) then take the jump or not depending on
                            // whether or not both operands are null.
                            if flags1 & flags3 & MEM_NULL != 0 && flags3 & MEM_CLEARED == 0 {
                                res = 0; // Operands are equal
                            } else {
                                res = if flags3 & MEM_NULL != 0 { -1 } else { 1 }; // Operands are not equal
                            }
                        } else {
                            // SQLITE_NULLEQ is clear and at least one operand is NULL, then
                            // the result is always NULL. The jump is taken if the
                            // SQLITE_JUMPIFNULL bit is set.
                            if op.p5 & SQLITE_JUMPIFNULL != 0 {
                                jump!(op.p2);
                            }
                            i_compare = 1; // Operands are not equal
                            pc += 1;
                            continue;
                        }
                    } else {
                        // Neither operand is NULL and we couldn't do the special high-speed
                        // integer comparison case. So do a general-case comparison.
                        let affinity = (op.p5 as u8) & SQLITE_AFF_MASK;
                        if affinity >= SQLITE_AFF_NUMERIC {
                            if (flags1 | flags3) & MEM_STR != 0 {
                                if flags1 & (MEM_INT | MEM_INT_REAL | MEM_REAL | MEM_STR) == MEM_STR {
                                    self.a_mem[p1].apply_numeric_affinity(0);
                                    flags3 = self.a_mem[p3].flags;
                                }
                                if flags3 & (MEM_INT | MEM_INT_REAL | MEM_REAL | MEM_STR) == MEM_STR {
                                    self.a_mem[p3].apply_numeric_affinity(0);
                                }
                            }
                        } else if affinity == SQLITE_AFF_TEXT && (flags1 | flags3) & MEM_STR != 0 {
                            if flags1 & MEM_STR != 0 {
                                self.a_mem[p1].flags &= !(MEM_INT | MEM_REAL | MEM_INT_REAL);
                            } else if flags1 & (MEM_INT | MEM_REAL | MEM_INT_REAL) != 0 {
                                self.a_mem[p1].stringify(true);
                                flags1 = (self.a_mem[p1].flags & !MEM_TYPE_MASK) | (flags1 & MEM_TYPE_MASK);
                            }
                            if flags3 & MEM_STR != 0 {
                                self.a_mem[p3].flags &= !(MEM_INT | MEM_REAL | MEM_INT_REAL);
                            } else if flags3 & (MEM_INT | MEM_REAL | MEM_INT_REAL) != 0 {
                                self.a_mem[p3].stringify(true);
                                flags3 = (self.a_mem[p3].flags & !MEM_TYPE_MASK) | (flags3 & MEM_TYPE_MASK);
                            }
                        }
                        let coll = match &self.rt[pc] {
                            OpRt::Coll(c) => Some(&**c),
                            _ => None,
                        };
                        res = sqlite3_mem_compare_h(Some(&mut *host), &self.a_mem[p3], &self.a_mem[p1], coll);
                    }
                    let res2 = if res < 0 {
                        lt
                    } else if res == 0 {
                        eq
                    } else {
                        gt
                    };
                    i_compare = res;
                    // Undo any changes made by applyAffinity() to the input registers.
                    self.a_mem[p3].flags = flags3;
                    self.a_mem[p1].flags = flags1;
                    if res2 {
                        jump!(op.p2);
                    }
                }

                OP_ElseEq => {
                    if i_compare == 0 {
                        jump!(op.p2);
                    }
                }

                OP_Permutation => {}

                OP_Compare => {
                    let a_permute: Option<&[u32]> = if op.p5 & OPFLAG_PERMUTE == 0 {
                        None
                    } else {
                        match &a_op[pc - 1].p4 {
                            P4::IntArray(a) => Some(a),
                            _ => None,
                        }
                    };
                    let n = op.p3 as usize;
                    let OpRt::KeyInfo(key_info) = &self.rt[pc] else {
                        return Err(internal("OP_Compare without KeyInfo"));
                    };
                    let (p1, p2) = (op.p1 as usize, op.p2 as usize);
                    for i in 0..n {
                        let idx = a_permute.map_or(i, |a| a[i] as usize);
                        let coll = key_info.a_coll.get(i).and_then(|c| c.as_deref());
                        let sf = key_info.a_sort_flags.get(i).copied().unwrap_or(0);
                        let b_rev = sf & KEYINFO_ORDER_DESC != 0;
                        i_compare = sqlite3_mem_compare_h(Some(&mut *host), &self.a_mem[p1 + idx], &self.a_mem[p2 + idx], coll);
                        if i_compare != 0 {
                            if sf & KEYINFO_ORDER_BIGNULL != 0
                                && (self.a_mem[p1 + idx].flags & MEM_NULL != 0 || self.a_mem[p2 + idx].flags & MEM_NULL != 0)
                            {
                                i_compare = -i_compare;
                            }
                            if b_rev {
                                i_compare = -i_compare;
                            }
                            break;
                        }
                    }
                }

                OP_Jump => {
                    if i_compare < 0 {
                        jump!(op.p1);
                    } else if i_compare == 0 {
                        jump!(op.p2);
                    } else {
                        jump!(op.p3);
                    }
                }

                OP_And | OP_Or => {
                    let b = |m: &Mem| -> usize {
                        if m.flags & (MEM_INT | MEM_INT_REAL) != 0 {
                            usize::from(m.i != 0)
                        } else if m.flags & MEM_NULL != 0 {
                            2
                        } else {
                            usize::from(m.real_value() != 0.0)
                        }
                    };
                    let v1 = b(&self.a_mem[op.p1 as usize]);
                    let v2 = b(&self.a_mem[op.p2 as usize]);
                    let v = if op.opcode == OP_And {
                        const AND_LOGIC: [u8; 9] = [0, 0, 0, 0, 1, 2, 0, 2, 2];
                        AND_LOGIC[v1 * 3 + v2]
                    } else {
                        const OR_LOGIC: [u8; 9] = [0, 1, 2, 1, 1, 1, 2, 1, 2];
                        OR_LOGIC[v1 * 3 + v2]
                    };
                    let out = &mut self.a_mem[op.p3 as usize];
                    if v == 2 {
                        out.set_type_flag(MEM_NULL);
                    } else {
                        out.i = i64::from(v);
                        out.set_type_flag(MEM_INT);
                    }
                }

                OP_IsTrue => {
                    let p4 = match op.p4 {
                        P4::Int32(i) => i,
                        _ => 0,
                    };
                    let v = i64::from(self.a_mem[op.p1 as usize].boolean_value(op.p3 != 0)) ^ i64::from(p4);
                    self.a_mem[op.p2 as usize].set_int64(v);
                }

                OP_Not => {
                    let m = &self.a_mem[op.p1 as usize];
                    if m.flags & MEM_NULL == 0 {
                        let v = i64::from(!m.boolean_value(false));
                        self.a_mem[op.p2 as usize].set_int64(v);
                    } else {
                        self.a_mem[op.p2 as usize].set_null();
                    }
                }

                OP_BitNot => {
                    let m = &self.a_mem[op.p1 as usize];
                    if m.flags & MEM_NULL == 0 {
                        let v = !m.int_value();
                        self.a_mem[op.p2 as usize].set_int64(v);
                    } else {
                        self.a_mem[op.p2 as usize].set_null();
                    }
                }

                OP_Once => {
                    if !self.frames.is_empty() {
                        // pFrame->aOnce: one bit per instruction, cleared at every OP_Program
                        if self.once[pc] != 0 {
                            jump!(op.p2);
                        }
                        self.once[pc] = 1;
                    } else {
                        if self.init_p1 == self.once[pc] {
                            jump!(op.p2);
                        }
                        self.once[pc] = self.init_p1;
                    }
                }

                OP_If => {
                    if self.a_mem[op.p1 as usize].boolean_value(op.p3 != 0) {
                        jump!(op.p2);
                    }
                }

                OP_IfNot => {
                    if !self.a_mem[op.p1 as usize].boolean_value(op.p3 == 0) {
                        jump!(op.p2);
                    }
                }

                // P4 keeps the root payload directly. The first zero is C's
                // partial-check marker and its row-count cell remains zero.
                OP_IntegrityCk => {
                    // Do an analysis of the database file P5 and store a text description of
                    // the problems found in register P1+1 (NULL when there are none). P1 holds
                    // the number of errors still allowed, P3 starts the registers that receive
                    // the entry count of each tree. P4 lists the root pages (C's aRoot[1..]: a
                    // first entry 0 makes it a partial check of one table).
                    let P4::IntArray(roots) = &op.p4 else {
                        return Err(internal("IntegrityCk without roots"));
                    };
                    let n_root = op.p2 as usize;
                    let roots = &roots[..n_root.min(roots.len())];
                    let partial = roots.first() == Some(&0);
                    let budget = op.p1 as usize;
                    let counts = op.p3 as usize;
                    let errors_left = self.a_mem[budget].int_value();
                    let mx_err = usize::try_from(errors_left.saturating_add(1)).unwrap_or(0);
                    let bt = host
                        .btree(usize::from(op.p5))
                        .ok_or_else(|| internal("IntegrityCk without its b-tree"))?;
                    // sqlite3BtreeIntegrityCheck(db, db->aDb[pOp->p5].pBt, &aRoot[1],
                    //     &aMem[pOp->p3], nRoot, (int)pnErr->u.i+1, &nErr, &z)
                    let report = if partial {
                        bt.integrity_check_report(&roots[1..], true, mx_err)?
                    } else {
                        bt.integrity_check_report(roots, false, mx_err)?
                    };
                    // "sqlite3MemSetArrayInt64(aCnt, i, sCheck.nRow)" for every tree reached (the
                    // leading 0 of a partial check counts nothing)
                    let offset = usize::from(partial);
                    let reached = if report.n_checked == 0 { 0 } else { report.n_checked + offset };
                    for i in 0..reached {
                        let n = if i < offset { 0 } else { report.row_counts[i - offset] };
                        self.a_mem[counts + i].set_int64(n);
                    }
                    self.a_mem[budget + 1].set_null();
                    if !report.messages.is_empty() {
                        // "pnErr->u.i -= nErr-1"
                        self.a_mem[budget].set_int64(errors_left - (report.messages.len() as i64 - 1));
                        let message = report.messages.join("\n");
                        self.a_mem[budget + 1].set_str(message.as_bytes());
                        self.a_mem[budget + 1].change_encoding(stmt_enc as u8);
                    }
                    check_int!();
                    crate::functions::note_max_blobsize(&self.a_mem[(op.p1 + 1) as usize]);
                }

                OP_IsNull => {
                    if self.a_mem[op.p1 as usize].flags & MEM_NULL != 0 {
                        jump!(op.p2);
                    }
                }

                OP_IsType => {
                    let type_mask: u16;
                    if op.p1 >= 0 {
                        let pc_ = csr!(op.p1);
                        if (op.p3 as u32) < pc_.n_hdr_parsed {
                            let serial_type = pc_.a_type[op.p3 as usize];
                            if serial_type >= 12 {
                                type_mask = if serial_type & 1 != 0 { 0x04 } else { 0x08 };
                            } else {
                                const A_MASK: [u8; 12] = [0x10, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x2, 0x01, 0x01, 0x10, 0x10];
                                type_mask = u16::from(A_MASK[serial_type as usize]);
                            }
                        } else {
                            let p4 = match op.p4 {
                                P4::Int32(i) => i,
                                _ => 1,
                            };
                            type_mask = 1 << (p4 - 1);
                        }
                    } else {
                        type_mask = 1 << (self.a_mem[op.p3 as usize].value_type() - 1);
                    }
                    if type_mask & op.p5 != 0 {
                        jump!(op.p2);
                    }
                }

                OP_ZeroOrNull => {
                    if self.a_mem[op.p1 as usize].flags & MEM_NULL != 0 || self.a_mem[op.p3 as usize].flags & MEM_NULL != 0 {
                        self.a_mem[op.p2 as usize].set_null();
                    } else {
                        self.a_mem[op.p2 as usize].set_int64(0);
                    }
                }

                OP_NotNull => {
                    if self.a_mem[op.p1 as usize].flags & MEM_NULL == 0 {
                        jump!(op.p2);
                    }
                }

                OP_IfNullRow => {
                    if let Some(c) = self.ap_csr[op.p1 as usize].as_deref()
                        && c.null_row
                    {
                        // trunk b739568: "if( pOp->p3>0 ) sqlite3VdbeMemSetNull(aMem + pOp->p3);"
                        if op.p3 > 0 {
                            self.a_mem[op.p3 as usize].set_null();
                        }
                        jump!(op.p2);
                    }
                }

                OP_Offset => {
                    let p3 = op.p3 as usize;
                    match self.ap_csr[op.p1 as usize].as_deref_mut() {
                        Some(pc_) if pc_.e_cur_type == CURTYPE_BTREE => {
                            let bt = btree_of!(pc_);
                            if pc_.deferred_moveto {
                                finish_moveto(bt, pc_)?;
                            }
                            if pc_.cur.eof() {
                                self.a_mem[p3].set_null();
                            } else {
                                let v = bt.bc_offset(&mut pc_.cur)?;
                                self.a_mem[p3].set_int64(v);
                            }
                        }
                        _ => self.a_mem[p3].set_null(),
                    }
                }

                OP_Column => {
                    const SMALL_LEN: [u8; 12] = [0, 1, 2, 3, 4, 6, 8, 8, 0, 0, 0, 0];
                    #[inline(always)]
                    fn small_or_blob_len(t: u32) -> u64 {
                        if t < 12 {
                            u64::from(SMALL_LEN[t as usize])
                        } else {
                            u64::from((t - 12) >> 1)
                        }
                    }
                    #[inline(always)]
                    fn decode_hdr_slice(
                        pc_: &mut VdbeCursor,
                        z_data: &[u8],
                        p2: u32,
                    ) -> bool {
                        let mut i = pc_.n_hdr_parsed as usize;
                        let mut offset64 = u64::from(pc_.a_offset[i]);
                        let mut z_hdr = pc_.i_hdr_offset as usize;
                        let z_end_hdr = pc_.a_offset[0] as usize;
                        let max_i = pc_.a_type.len() - 1;
                        let target_i = (p2 as usize + 1).min(max_i);
                        let z_safe_end = z_end_hdr.min(z_data.len());
                        while i + 4 <= target_i && z_hdr + 4 <= z_safe_end {
                            let w = u32::from_le_bytes([
                                z_data[z_hdr],
                                z_data[z_hdr + 1],
                                z_data[z_hdr + 2],
                                z_data[z_hdr + 3],
                            ]);
                            if (w & 0x8080_8080) != 0 {
                                break;
                            }
                            let t0 = w & 0xff;
                            let t1 = (w >> 8) & 0xff;
                            let t2 = (w >> 16) & 0xff;
                            let t3 = w >> 24;
                            pc_.a_type[i] = t0;
                            offset64 += small_or_blob_len(t0);
                            pc_.a_offset[i + 1] = (offset64 & 0xffff_ffff) as u32;
                            pc_.a_type[i + 1] = t1;
                            offset64 += small_or_blob_len(t1);
                            pc_.a_offset[i + 2] = (offset64 & 0xffff_ffff) as u32;
                            pc_.a_type[i + 2] = t2;
                            offset64 += small_or_blob_len(t2);
                            pc_.a_offset[i + 3] = (offset64 & 0xffff_ffff) as u32;
                            pc_.a_type[i + 3] = t3;
                            offset64 += small_or_blob_len(t3);
                            pc_.a_offset[i + 4] = (offset64 & 0xffff_ffff) as u32;
                            i += 4;
                            z_hdr += 4;
                        }
                        while i as u32 <= p2 && z_hdr < z_end_hdr && i < max_i {
                            let mut tt = u32::from(z_data.get(z_hdr).copied().unwrap_or(0));
                            if tt < 0x80 {
                                z_hdr += 1;
                                offset64 += small_or_blob_len(tt);
                            } else {
                                let (v, n) = get_varint32(z_data, z_hdr);
                                z_hdr += n;
                                tt = v;
                                offset64 += u64::from(sqlite3_vdbe_serial_type_len(tt));
                            }
                            pc_.a_type[i] = tt;
                            i += 1;
                            pc_.a_offset[i] = (offset64 & 0xffff_ffff) as u32;
                        }
                        if (z_hdr >= z_end_hdr && (z_hdr > z_end_hdr || offset64 != u64::from(pc_.payload_size)))
                            || offset64 > u64::from(pc_.payload_size)
                        {
                            if pc_.a_offset[0] == 0 {
                                i = 0;
                                z_hdr = z_end_hdr;
                            } else {
                                return false;
                            }
                        }
                        pc_.n_hdr_parsed = i as u32;
                        pc_.i_hdr_offset = z_hdr as u32;
                        true
                    }

                    let mut ci = op.p1 as usize;
                    let mut p2 = op.p2 as u32;
                    let p3 = op.p3 as usize;
                    let encoding = stmt_enc as u8;
                    'col: loop {
                        // op_column_restart:
                        let pc_ = csr!(ci);
                        let mut read_header_direct = false;
                        // Fast zero-copy path for B-Tree cursors whose current row is on-page:
                        // avoids copying 100-200 bytes per row into `pc_.a_row`.
                        if pc_.e_cur_type == CURTYPE_BTREE && !pc_.null_row {
                            let fresh = pc_.cache_status != self.cache_ctr;
                            if fresh {
                                if pc_.deferred_moveto {
                                    if let Some(ao) = pc_.alt_map_op
                                        && let P4::IntArray(map) = &a_op[ao].p4
                                    {
                                        let i_map = map.get(p2 as usize).copied().unwrap_or(0);
                                        if i_map > 0
                                            && let Some(alt) = pc_.p_alt_cursor
                                        {
                                            ci = alt;
                                            p2 = i_map - 1;
                                            continue 'col;
                                        }
                                    }
                                    let bt = btree_of!(pc_);
                                    finish_moveto(bt, pc_)?;
                                } else if pc_.cur.has_moved() {
                                    handle_moved_cursor(&mut *host, &mut self.ephem, &mut *pc_)?;
                                    continue 'col;
                                }
                            } else if pc_.cur.has_moved() {
                                handle_moved_cursor(&mut *host, &mut self.ephem, &mut *pc_)?;
                                continue 'col;
                            }

                            if fresh || pc_.row_on_page {
                                let bt = btree_in(&mut self.ephem, host, pc_.btx, pc_.i_db)?;
                                let local: &[u8] = if fresh {
                                    let (psz, slice) = bt.bc_payload_local(&mut pc_.cur)?;
                                    pc_.payload_size = psz;
                                    pc_.sz_row = slice.len() as u32;
                                    pc_.a_row_ok = true;
                                    pc_.row_on_page = true;
                                    pc_.cache_status = self.cache_ctr;
                                    let b0 = slice.first().copied().unwrap_or(0);
                                    if b0 < 0x80 {
                                        pc_.a_offset[0] = u32::from(b0);
                                        pc_.i_hdr_offset = 1;
                                    } else {
                                        let (v, n) = get_varint32(slice, 0);
                                        pc_.a_offset[0] = v;
                                        pc_.i_hdr_offset = n as u32;
                                    }
                                    pc_.n_hdr_parsed = 0;
                                    if pc_.sz_row < pc_.a_offset[0] {
                                        pc_.a_row_ok = false;
                                        pc_.row_on_page = false;
                                        pc_.sz_row = 0;
                                        if pc_.a_offset[0] > 98307 || pc_.a_offset[0] > pc_.payload_size {
                                            if a_op[0].p3 > 0 {
                                                pc = (a_op[0].p3 - 1) as usize;
                                                break 'col;
                                            }
                                            return Err(corrupt());
                                        }
                                        // Header spills onto overflow pages: fall through to overflow path.
                                        &[]
                                    } else {
                                        read_header_direct = true;
                                        slice
                                    }
                                } else {
                                    bt.bc_payload_fetch(&pc_.cur)?
                                };

                                if pc_.row_on_page {
                                    if (read_header_direct || pc_.n_hdr_parsed <= p2)
                                        && (read_header_direct || pc_.i_hdr_offset < pc_.a_offset[0])
                                        && !decode_hdr_slice(pc_, local, p2)
                                    {
                                        if a_op[0].p3 > 0 {
                                            pc = (a_op[0].p3 - 1) as usize;
                                            break 'col;
                                        }
                                        return Err(corrupt());
                                    }
                                    if pc_.n_hdr_parsed <= p2 {
                                        match &op.p4 {
                                            P4::Mem(v) => {
                                                self.a_mem[p3].set_from_value(v);
                                                self.a_mem[p3].change_encoding(encoding);
                                            }
                                            _ => self.a_mem[p3].set_null(),
                                        }
                                        break 'col;
                                    }
                                    let t = pc_.a_type[p2 as usize];
                                    let off = pc_.a_offset[p2 as usize] as usize;
                                    if pc_.sz_row >= pc_.a_offset[p2 as usize + 1] {
                                        let dest = &mut self.a_mem[p3];
                                        if t >= 12 {
                                            let len = ((t - 12) / 2) as usize;
                                            if len as i64 > i64::from(limit_length) {
                                                return Err(too_big());
                                            }
                                            dest.z.clear();
                                            dest.z.extend_from_slice(&local[off..off + len]);
                                            dest.enc = encoding;
                                            dest.set_flags(if t & 1 != 0 { MEM_STR | MEM_TERM } else { MEM_BLOB });
                                        } else {
                                            sqlite3_vdbe_serial_get(&local[off.min(local.len())..], t, dest);
                                        }
                                        break 'col;
                                    }
                                    // Requested column spills onto overflow pages: fall through below
                                    // after releasing the `local` borrow on `bt`.
                                }
                            }
                        } else if pc_.cache_status != self.cache_ctr {
                            pc_.row_on_page = false;
                            if pc_.null_row {
                                if pc_.e_cur_type == CURTYPE_PSEUDO && pc_.seek_result > 0 {
                                    let reg = &self.a_mem[pc_.seek_result as usize];
                                    pc_.a_row.clear();
                                    pc_.a_row.extend_from_slice(&reg.z);
                                    pc_.payload_size = reg.z.len() as u32;
                                    pc_.sz_row = pc_.payload_size;
                                    pc_.a_row_ok = true;
                                } else {
                                    self.a_mem[p3].set_null();
                                    break 'col;
                                }
                            } else {
                                if pc_.deferred_moveto {
                                    if let Some(ao) = pc_.alt_map_op
                                        && let P4::IntArray(map) = &a_op[ao].p4
                                    {
                                        let i_map = map.get(p2 as usize).copied().unwrap_or(0);
                                        if i_map > 0
                                            && let Some(alt) = pc_.p_alt_cursor
                                        {
                                            ci = alt;
                                            p2 = i_map - 1;
                                            continue 'col;
                                        }
                                    }
                                    let bt = btree_of!(pc_);
                                    finish_moveto(bt, pc_)?;
                                } else if pc_.cur.has_moved() {
                                    handle_moved_cursor(&mut *host, &mut self.ephem, &mut *pc_)?;
                                    continue 'col;
                                }
                                let bt = btree_of!(pc_);
                                pc_.payload_size = bt.bc_payload_size(&mut pc_.cur)?;
                                let local = bt.bc_payload_fetch(&pc_.cur)?;
                                pc_.a_row.clear();
                                pc_.a_row.extend_from_slice(local);
                                pc_.sz_row = pc_.a_row.len() as u32;
                                pc_.a_row_ok = true;
                            }
                            pc_.cache_status = self.cache_ctr;
                            let b0 = pc_.a_row.first().copied().unwrap_or(0);
                            if b0 < 0x80 {
                                pc_.a_offset[0] = u32::from(b0);
                                pc_.i_hdr_offset = 1;
                            } else {
                                let (v, n) = get_varint32(&pc_.a_row, 0);
                                pc_.a_offset[0] = v;
                                pc_.i_hdr_offset = n as u32;
                            }
                            pc_.n_hdr_parsed = 0;
                            if pc_.sz_row < pc_.a_offset[0] {
                                pc_.a_row_ok = false;
                                pc_.sz_row = 0;
                                if pc_.a_offset[0] > 98307 || pc_.a_offset[0] > pc_.payload_size {
                                    if a_op[0].p3 > 0 {
                                        pc = (a_op[0].p3 - 1) as usize;
                                        break 'col;
                                    }
                                    return Err(corrupt());
                                }
                            } else {
                                read_header_direct = true;
                            }
                        }

                        // Make sure at least the first p2+1 entries of the header have been
                        // parsed and valid information is in aOffset[] and pC->aType[].
                        let t: u32;
                        if read_header_direct || pc_.n_hdr_parsed <= p2 {
                            // If there is more header available for parsing in the record,
                            // try to extract additional fields up through the p2+1-th field
                            if read_header_direct || pc_.i_hdr_offset < pc_.a_offset[0] {
                                if !pc_.a_row_ok {
                                    let bt = btree_of!(pc_);
                                    let a0 = pc_.a_offset[0];
                                    sqlite3_vdbe_mem_from_btree_zero_offset(bt, &mut pc_.cur, a0, &mut pc_.hdr_buf)?;
                                }
                                let ok = if pc_.a_row_ok {
                                    let a_row = std::mem::take(&mut pc_.a_row);
                                    let r = decode_hdr_slice(pc_, &a_row, p2);
                                    pc_.a_row = a_row;
                                    r
                                } else {
                                    let hdr_buf = std::mem::take(&mut pc_.hdr_buf);
                                    let r = decode_hdr_slice(pc_, &hdr_buf, p2);
                                    pc_.hdr_buf = hdr_buf;
                                    r
                                };
                                if !ok {
                                    if a_op[0].p3 > 0 {
                                        pc = (a_op[0].p3 - 1) as usize;
                                        break 'col;
                                    }
                                    return Err(corrupt());
                                }
                            }
                            // If after trying to extract new entries from the header,
                            // nHdrParsed is still not up to p2, that means that the record
                            // has fewer than p2 columns. So the result will be either the
                            // default value or a NULL.
                            if pc_.n_hdr_parsed <= p2 {
                                match &op.p4 {
                                    P4::Mem(v) => {
                                        // C pre-encodes sqlite3ColumnDefault in ENC(db).
                                        self.a_mem[p3].set_from_value(v);
                                        self.a_mem[p3].change_encoding(encoding);
                                    }
                                    _ => self.a_mem[p3].set_null(),
                                }
                                break 'col;
                            }
                            t = pc_.a_type[p2 as usize];
                        } else {
                            t = pc_.a_type[p2 as usize];
                        }

                        // Extract the content for the p2+1-th column.
                        let off = pc_.a_offset[p2 as usize] as usize;
                        if !pc_.row_on_page && pc_.sz_row >= pc_.a_offset[p2 as usize + 1] {
                            // This is the common case where the desired content fits on the
                            // original page - where the content is not on overflow pages.
                            let dest = &mut self.a_mem[p3];
                            if t >= 12 {
                                let len = ((t - 12) / 2) as usize;
                                if len as i64 > i64::from(limit_length) {
                                    return Err(too_big());
                                }
                                dest.z.clear();
                                dest.z.extend_from_slice(&pc_.a_row[off..off + len]);
                                dest.enc = encoding;
                                dest.set_flags(if t & 1 != 0 { MEM_STR | MEM_TERM } else { MEM_BLOB });
                            } else {
                                sqlite3_vdbe_serial_get(&pc_.a_row[off.min(pc_.a_row.len())..], t, dest);
                            }
                        } else {
                            // vdbe.c:3353: overflow results carry the database encoding.
                            self.a_mem[p3].enc = encoding;
                            let p5 = op.p5 & OPFLAG_BYTELENARG;
                            if (p5 != 0 && (p5 == OPFLAG_TYPEOFARG || (t >= 12 && (t & 1 == 0 || p5 == OPFLAG_BYTELENARG))))
                                || sqlite3_vdbe_serial_type_len(t) == 0
                            {
                                // Content is irrelevant for (1) the typeof() function, (2)
                                // the length(X) function if X is a blob, and (3) if the
                                // content length is zero. So we might as well use bogus
                                // content rather than reading content from disk.
                                let dest = &mut self.a_mem[p3];
                                if t >= 12 {
                                    let len = ((t - 12) / 2) as usize;
                                    dest.z.clear();
                                    dest.z.resize(len, 0);
                                    dest.set_flags(if t & 1 != 0 { MEM_STR } else { MEM_BLOB });
                                } else {
                                    sqlite3_vdbe_serial_get(&[0u8; 8], t, dest);
                                }
                                dest.enc = encoding;
                            } else {
                                // vdbeColumnFromOverflow
                                let len = sqlite3_vdbe_serial_type_len(t);
                                if i64::from(len) > i64::from(limit_length) {
                                    return Err(too_big());
                                }
                                let bt = btree_of!(pc_);
                                let dest = &mut self.a_mem[p3];
                                if len > 4000 && pc_.key_info.is_none() {
                                    // Cache large column values that are on overflow pages.
                                    // The cache is initialized on first use and is valid as
                                    // long as the cursor has not moved.
                                    let i_off_now = bt.bc_offset(&mut pc_.cur)?;
                                    let hit = pc_.p_cache.as_ref().is_some_and(|c| {
                                        c.i_col == p2
                                            && c.cache_status == self.cache_ctr
                                            && c.col_cache_ctr == col_cache_ctr
                                            && c.i_type == t
                                            && c.i_offset == i_off_now
                                    });
                                    if !hit {
                                        // "pCache->pCValue = sqlite3RCStrNew(len+3); if( pCache->pCValue==0 )
                                        //  rc = SQLITE_NOMEM_BKPT;"
                                        pc_.p_cache = None;
                                        let guard = sqliters_types::membudget::charge(
                                            len as usize + 3,
                                            sqliters_types::membudget::Kind::Heap,
                                        )
                                        .map_err(|_| SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()))?;
                                        let mut buf = vec![0u8; len as usize];
                                        bt.bc_payload(&mut pc_.cur, off as u32, &mut buf)?;
                                        pc_.p_cache = Some(Box::new(VdbeTxtBlbCache {
                                            _guard: guard,
                                            p_c_value: buf,
                                            i_offset: i_off_now,
                                            i_col: p2,
                                            cache_status: self.cache_ctr,
                                            col_cache_ctr,
                                            i_type: t,
                                        }));
                                    }
                                    let c = pc_.p_cache.as_ref().map(|c| &c.p_c_value[..]).unwrap_or(&[]);
                                    dest.z.clear();
                                    dest.z.extend_from_slice(c);
                                    dest.set_flags(if t & 1 != 0 { MEM_STR | MEM_TERM } else { MEM_BLOB });
                                    dest.enc = encoding;
                                } else {
                                    let buf = sqlite3_vdbe_mem_from_btree(bt, &mut pc_.cur, off as u32, len)?;
                                    sqlite3_vdbe_serial_get(&buf, t, dest);
                                    dest.enc = encoding;
                                }
                            }
                        }
                        break 'col;
                    }
                    // "sqlite3VdbeMemGrow(pDest, len+2, 0) ... goto no_mem": the copy of the
                    // column value (`pDest->zMalloc`) is on the budget
                    self.a_mem[p3].account();
                    crate::functions::note_max_blobsize(&self.a_mem[p3 as usize]);
                }

                OP_Affinity => {
                    let z_aff = p4_text(&op.p4).unwrap_or(&[]);
                    let mut i = op.p1 as usize;
                    for &aff in z_aff {
                        if aff == 0 {
                            break;
                        }
                        let m = &mut self.a_mem[i];
                        m.apply_affinity(aff);
                        if aff == SQLITE_AFF_REAL && m.flags & MEM_INT != 0 {
                            // (trunk 581417a) "For REAL affinity, if P5 is non-zero and the
                            // value is an integer that fits in 6 bytes ..., mark the value as
                            // MEM_IntReal. Otherwise ... convert the value to a Mem_Real value."
                            if op.p5 != 0 && m.i <= 140_737_488_355_327 && m.i >= -140_737_488_355_328 {
                                m.flags |= MEM_INT_REAL;
                                m.flags &= !MEM_INT;
                            } else {
                                m.r = m.i as f64;
                                m.flags |= MEM_REAL;
                                m.flags &= !(MEM_INT | MEM_STR);
                            }
                        }
                        i += 1;
                    }
                }

                OP_TypeCheck => {
                    // Apply affinities to the range of P2 registers beginning with P1. Take
                    // the affinities from the Table object in P4. If any value cannot be
                    // coerced into the correct type, then raise an error.
                    let P4::Table(t) = &op.p4 else {
                        return Err(internal("OP_TypeCheck without a table"));
                    };
                    if self.is_expired(host) {
                        // "if( p->expired==1 ) goto abort_due_to_expired;" (vdbe.c:3460)
                        self.schema_mismatch = true;
                        return Err(SqliteError::new(ErrorCode::Schema, "database schema has changed"));
                    }
                    let Some(tab) = host.table_info(&t.name) else {
                        return Err(internal("OP_TypeCheck: table not found"));
                    };
                    let mut r = op.p1 as usize;
                    let (mut i, n_col) = if op.p3 < 2 { (0, tab.cols.len()) } else { ((op.p3 - 2) as usize, (op.p3 - 1) as usize) };
                    while i < n_col {
                        let col = &tab.cols[i];
                        if col.generated && op.p3 < 2 {
                            if col.is_virtual {
                                i += 1;
                                continue;
                            }
                            if op.p3 != 0 {
                                r += 1;
                                i += 1;
                                continue;
                            }
                        }
                        let m = &mut self.a_mem[r];
                        m.apply_affinity(col.affinity);
                        if m.flags & MEM_NULL == 0 {
                            let ok = match col.e_ctype {
                                COLTYPE_BLOB => m.flags & MEM_BLOB != 0,
                                COLTYPE_INTEGER | COLTYPE_INT => m.flags & MEM_INT != 0,
                                COLTYPE_TEXT => m.flags & MEM_STR != 0,
                                COLTYPE_REAL => {
                                    if m.flags & MEM_INT != 0 {
                                        // When applying REAL affinity, if the result is still
                                        // an MEM_Int that will fit in 6 bytes, then change the
                                        // type to MEM_IntReal so that we keep the
                                        // high-resolution integer value but know that the
                                        // type really wants to be REAL.
                                        if m.i <= 140_737_488_355_327 && m.i >= -140_737_488_355_328 && op.p3 < 2 {
                                            m.flags |= MEM_INT_REAL;
                                            m.flags &= !MEM_INT;
                                        } else {
                                            m.r = m.i as f64;
                                            m.flags |= MEM_REAL;
                                            m.flags &= !MEM_INT;
                                        }
                                        true
                                    } else {
                                        m.flags & (MEM_REAL | MEM_INT_REAL) != 0
                                    }
                                }
                                // COLTYPE_ANY, COLTYPE_CUSTOM: accept anything
                                _ => true,
                            };
                            if !ok {
                                // vdbe_type_error:
                                const STD_TYPE: [&str; 6] = ["ANY", "BLOB", "INT", "INTEGER", "REAL", "TEXT"];
                                // vdbeMemTypeName: azTypes[sqlite3_value_type(pMem)-1]
                                let ty = if m.flags & MEM_NULL != 0 {
                                    "NULL"
                                } else if m.flags & (MEM_INT | MEM_INT_REAL) != 0 && m.flags & MEM_REAL == 0 && m.flags & MEM_INT_REAL == 0 {
                                    "INT"
                                } else if m.flags & (MEM_REAL | MEM_INT_REAL) != 0 {
                                    "REAL"
                                } else if m.flags & MEM_STR != 0 {
                                    "TEXT"
                                } else {
                                    "BLOB"
                                };
                                // vdbe.c:3540 sqlite3VdbeError(): sqlite3VMPrintf (zBase 70, mxAlloc = LIMIT_LENGTH); TOOBIG
                                // leaves zErrMsg NULL and the message is sqlite3ErrStr(rc)
                                let msg = crate::printf::db_message(
                                    b"cannot store %s value in %s column %s.%s",
                                    &[
                                        Value::Text(ty.to_owned()),
                                        Value::Text(STD_TYPE[(usize::from(col.e_ctype)).clamp(1, 6) - 1].to_owned()),
                                        Value::RawText(tab.name.as_bytes().to_vec()),
                                        Value::RawText(col.name.as_bytes().to_vec()),
                                    ],
                                    limit_length,
                                    ErrorCode::Constraint,
                                );
                                // rc = SQLITE_CONSTRAINT_DATATYPE
                                let mut e = SqliteError::with_extended(3091, msg);
                                e.code = ErrorCode::Constraint;
                                return Err(e);
                            }
                        }
                        r += 1;
                        i += 1;
                    }
                }

                OP_MakeRecord => {
                    #[cfg(feature = "null-trim")]
                    let mut n_field = op.p2 as usize;
                    #[cfg(not(feature = "null-trim"))]
                    let n_field = op.p2 as usize;
                    let d0 = op.p1 as usize;
                    // Apply the requested affinity to all inputs
                    if let Some(z_aff) = p4_text(&op.p4) {
                        for (k, &aff) in z_aff.iter().enumerate() {
                            if aff == 0 || k >= n_field {
                                break;
                            }
                            let rec = &mut self.a_mem[d0 + k];
                            rec.apply_affinity(aff);
                            if aff == SQLITE_AFF_REAL && rec.flags & MEM_INT != 0 {
                                rec.flags |= MEM_INT_REAL;
                                rec.flags &= !MEM_INT;
                            }
                        }
                    }
                    // vdbe.c:3707-3718: trim trailing NULLs past P5 when SQLITE_ENABLE_NULL_TRIM
                    #[cfg(feature = "null-trim")]
                    if op.p5 != 0 {
                        let min_fields = op.p5 as usize;
                        while n_field > min_fields
                            && self.a_mem[d0 + n_field - 1].flags & MEM_NULL != 0
                        {
                            n_field -= 1;
                        }
                    }
                    // C cells reaching record serialization carry database encoding.
                    let enc_u8 = stmt_enc as u8;
                    for cell in &mut self.a_mem[d0..d0 + n_field] {
                        if (cell.flags & MEM_STR) != 0 && cell.enc != enc_u8 {
                            cell.change_encoding(enc_u8);
                        }
                    }
                    // Loop through the elements that will make up the record to figure out
                    // how much space is required for the new record.
                    let mut n_data: u64 = 0;
                    let mut n_hdr: usize = 0;
                    let mut n_zero: i64 = 0;
                    let mut stack_types = [0u32; 32];
                    let types_slice: &mut [u32] = if n_field <= stack_types.len() {
                        &mut stack_types[..n_field]
                    } else {
                        self.u_temp.clear();
                        self.u_temp.resize(n_field, 0);
                        &mut self.u_temp[..n_field]
                    };
                    for k in (0..n_field).rev() {
                        let rec = &mut self.a_mem[d0 + k];
                        if rec.flags & MEM_NULL != 0 {
                            types_slice[k] = if rec.flags & MEM_ZERO != 0 { 10 } else { 0 };
                            n_hdr += 1;
                        } else if rec.flags & (MEM_INT | MEM_INT_REAL) != 0 {
                            // Figure out whether to use 1, 2, 4, 6 or 8 bytes.
                            let i = rec.i;
                            let uu: u64 = if i < 0 { !(i as u64) } else { i as u64 };
                            n_hdr += 1;
                            if uu <= 127 {
                                if (i & 1) == i && self.min_write_file_format >= 4 {
                                    types_slice[k] = 8 + uu as u32;
                                } else {
                                    n_data += 1;
                                    types_slice[k] = 1;
                                }
                            } else if uu <= 32767 {
                                n_data += 2;
                                types_slice[k] = 2;
                            } else if uu <= 8388607 {
                                n_data += 3;
                                types_slice[k] = 3;
                            } else if uu <= 2147483647 {
                                n_data += 4;
                                types_slice[k] = 4;
                            } else if uu <= 140737488355327 {
                                n_data += 6;
                                types_slice[k] = 5;
                            } else {
                                n_data += 8;
                                if rec.flags & MEM_INT_REAL != 0 {
                                    // If the value is IntReal and is going to take up 8 bytes
                                    // to store as an integer, then we might as well make it
                                    // an 8-byte floating point value
                                    rec.r = rec.i as f64;
                                    rec.flags &= !MEM_INT_REAL;
                                    rec.flags |= MEM_REAL;
                                    types_slice[k] = 7;
                                } else {
                                    types_slice[k] = 6;
                                }
                            }
                        } else if rec.flags & MEM_REAL != 0 {
                            n_hdr += 1;
                            n_data += 8;
                            types_slice[k] = 7;
                        } else {
                            let mut len = rec.z.len() as u32;
                            let mut serial_type = len * 2 + 12 + u32::from(rec.flags & MEM_STR != 0);
                            if rec.flags & MEM_ZERO != 0 {
                                serial_type += rec.n_zero as u32 * 2;
                                if n_data != 0 {
                                    rec.expand_blob();
                                    len += rec.n_zero as u32;
                                } else {
                                    n_zero += i64::from(rec.n_zero);
                                }
                            }
                            n_data += u64::from(len);
                            n_hdr += if serial_type < 0x80 {
                                1
                            } else {
                                sqlite3_varint_len(u64::from(serial_type))
                            };
                            types_slice[k] = serial_type;
                        }
                    }
                    // EVIDENCE-OF: R-22564-11647 The header begins with a single varint
                    // which determines the total number of bytes in the header. The varint
                    // value is the size of the header in bytes including the size varint
                    // itself.
                    if n_hdr <= 126 {
                        // The common case
                        n_hdr += 1;
                    } else {
                        // Rare case of a really large header
                        let n_varint = sqlite3_varint_len(n_hdr as u64);
                        n_hdr += n_varint;
                        if n_varint < sqlite3_varint_len(n_hdr as u64) {
                            n_hdr += 1;
                        }
                    }
                    let n_byte = n_hdr as i64 + n_data as i64;
                    if n_byte + n_zero > i64::from(limit_length) {
                        return Err(too_big());
                    }
                    let mut z = std::mem::take(&mut self.scratch);
                    z.clear();
                    z.reserve(n_byte as usize);
                    if n_hdr < 0x80 {
                        z.push(n_hdr as u8);
                    } else {
                        put_varint(&mut z, n_hdr as u64);
                    }
                    for &st in types_slice.iter() {
                        if st < 0x80 {
                            z.push(st as u8);
                        } else {
                            put_varint(&mut z, u64::from(st));
                        }
                    }
                    for (k, &serial_type) in types_slice.iter().enumerate() {
                        let rec = &self.a_mem[d0 + k];
                        if serial_type <= 7 {
                            if serial_type != 0 {
                                let v: u64 = if serial_type == 7 { rec.r.to_bits() } else { rec.i as u64 };
                                let len = sqlite3_vdbe_serial_type_len(serial_type) as usize;
                                z.extend_from_slice(&v.to_be_bytes()[8 - len..]);
                            }
                        } else if serial_type >= 12 {
                            z.extend_from_slice(&rec.z);
                        }
                    }
                    let out = &mut self.a_mem[op.p3 as usize];
                    std::mem::swap(&mut out.z, &mut z);
                    self.scratch = z;
                    out.set_flags(MEM_BLOB);
                    if n_zero != 0 {
                        out.n_zero = n_zero as i32;
                        out.flags |= MEM_ZERO;
                    }
                    // "if( sqlite3VdbeMemClearAndResize(pOut, (int)nByte) ) goto no_mem"
                    out.account();
                    crate::functions::note_max_blobsize(&self.a_mem[op.p3 as usize]);
                }

                OP_Count => {
                    let pc_ = csr!(op.p1);
                    let bt = btree_of!(pc_);
                    let n_entry = if op.p3 != 0 { bt.bc_row_count_est(&pc_.cur) } else { bt.bc_count(&mut pc_.cur)? };
                    let out = &mut self.a_mem[op.p2 as usize];
                    out.set_flags(MEM_INT);
                    out.i = n_entry;
                    check_int!();
                }

                OP_Transaction => {
                    // "if( pOp->p2 && (db->flags & (SQLITE_QueryOnly|SQLITE_CorruptRdOnly))!=0 )"
                    if op.p2 != 0 && (host.query_only() || host.corrupt_rdonly()) {
                        if host.query_only() {
                            return Err(SqliteError::new(ErrorCode::ReadOnly, "attempt to write a readonly database"));
                        }
                        return Err(SqliteError::new(ErrorCode::Corrupt, "database disk image is malformed"));
                    }
                    let r = if op.p2 != 0 { host.begin_write_trans(op.p1 as usize, op.p2) } else { host.begin_read_trans(op.p1 as usize) };
                    let (i_meta, i_gen) = match r {
                        Ok(x) => x,
                        Err(e) if e.code == ErrorCode::Busy => {
                            // "if( (rc&0xff)==SQLITE_BUSY ){ p->pc = (int)(pOp - aOp); p->rc = rc;
                            //   goto vdbe_return; }"
                            self.pc = pc as i32;
                            self.not_halted = true;
                            return Err(e);
                        }
                        Err(e) => return Err(e),
                    };
                    let p4 = match op.p4 {
                        P4::Int32(i) => i,
                        _ => 0,
                    };
                    if op.p5 != 0 && (i_meta as i32 != op.p3 || i_gen != p4) {
                        host.schema_mismatch(op.p1 as usize, i_meta);
                        self.schema_mismatch = true;
                        return Err(SqliteError::new(ErrorCode::Schema, "database schema has changed"));
                    }
                    // vdbe.c:4367-4369: run sqlite3VtabSavepoint(SAVEPOINT_BEGIN) before
                    // sqlite3BtreeBeginStmt on i_db, after the schema cookie check succeeds.
                    if op.p2 != 0 && self.prog.uses_stmt_journal {
                        let first = !self.vtab_stmt_sp_opened;
                        self.vtab_stmt_sp_opened = true;
                        host.open_vtab_stmt_savepoint(op.p1 as usize, first)?;
                    }
                }

                OP_Savepoint => {
                    // vdbe.c:4041 (trunk ddce6cc): a virtual table xSync, xCommit, or xRollback
                    // method may not start or end a savepoint, since the transaction is ending.
                    if host.vtab_in_sync() {
                        return Err(SqliteError::new(
                            ErrorCode::Locked,
                            "cannot use savepoints while a virtual table transaction is ending",
                        ));
                    }
                    let p1 = op.p1;
                    let z_name = p4_text(&op.p4).map(|z| String::from_utf8_lossy(z).into_owned()).unwrap_or_default();
                    if p1 == SAVEPOINT_BEGIN {
                        if host.n_vdbe_write() > 0 {
                            // A new savepoint cannot be created if there are active write
                            // statements (i.e. open read/write incremental blob handles).
                            return Err(SqliteError::new(ErrorCode::Busy, "cannot open savepoint - SQL statements in progress"));
                        }
                        // "rc = sqlite3VtabSavepoint(db, SAVEPOINT_BEGIN, db->nStatement+db->nSavepoint);
                        //  if( rc!=SQLITE_OK ) goto abort_due_to_error;"
                        host.vtab_savepoint(SAVEPOINT_BEGIN, 0)?;
                        // "if( db->autoCommit ){ db->autoCommit = 0; db->isTransactionSavepoint = 1; }
                        //  else{ db->nSavepoint++; }" (+ pNew->nDeferredCons, nDeferredImmCons)
                        let transaction = host.auto_commit();
                        host.savepoint_open(&z_name, transaction)?;
                    } else {
                        // Find the named savepoint. If there is no such savepoint, then an
                        // an error is returned to the user.
                        let Some(k) = host.savepoint_find(&z_name) else {
                            // vdbe.c:4091 sqlite3VdbeError(p, "no such savepoint: %s", zName)
                            let msg = crate::printf::db_message(b"no such savepoint: %s", &[Value::RawText(z_name.as_bytes().to_vec())], limit_length, ErrorCode::Error);
                            return Err(SqliteError::new(ErrorCode::Error, msg));
                        };
                        if host.n_vdbe_write() > 0 && p1 == SAVEPOINT_RELEASE {
                            return Err(SqliteError::new(
                                ErrorCode::Busy,
                                "cannot release savepoint - SQL statements in progress",
                            ));
                        }
                        // Determine whether or not this is a transaction savepoint. If so,
                        // and this is a RELEASE command, then the current transaction is
                        // committed.
                        let is_transaction = host.savepoint_is_transaction(k);
                        if is_transaction && p1 == SAVEPOINT_RELEASE {
                            if host.fk_deferred_pending()? {
                                // "if( (rc = sqlite3VdbeCheckFkDeferred(p))!=SQLITE_OK ) goto vdbe_return;"
                                self.not_halted = true;
                                #[cfg(feature = "x-detailed-fk-errors")]
                                {
                                    let detail = host.last_deferred_fk_detail();
                                    return Err(fk_error_with_detail(detail.as_deref()));
                                }
                                #[cfg(not(feature = "x-detailed-fk-errors"))]
                                return Err(fk_error());
                            }
                            host.set_auto_commit(true);
                            match host.halt_transaction(true) {
                                Err(e) => {
                                    // "if( sqlite3VdbeHalt(p)==SQLITE_BUSY ){ p->pc = (int)(pOp - aOp);
                                    //   db->autoCommit = 0; p->rc = rc = SQLITE_BUSY; goto vdbe_return; }"
                                    host.set_auto_commit(false);
                                    self.pc = pc as i32;
                                    self.not_halted = true;
                                    return Err(e);
                                }
                                Ok(Some(e)) => {
                                    // "rc = p->rc; if( rc ){ db->autoCommit = 0; }" ... "if( rc ) goto
                                    // abort_due_to_error;" (the statement has halted)
                                    host.set_auto_commit(false);
                                    self.halt(host);
                                    self.halt_rc = Some(e.clone());
                                    return Err(e);
                                }
                                Ok(None) => {
                                    // "db->isTransactionSavepoint = 0;" (the VM halted:
                                    // p->eVdbeState==VDBE_HALT_STATE)
                                    host.set_transaction_savepoint(false);
                                    self.halt(host);
                                }
                            }
                        } else {
                            let is_schema_change;
                            if p1 == SAVEPOINT_ROLLBACK {
                                host.index_search_rollback_conflict()?;
                                is_schema_change = host.savepoint_schema_change(k);
                                for ii in 0..host.n_db() {
                                    host.trip_all_cursors(ii, !is_schema_change)?;
                                }
                            } else {
                                is_schema_change = false;
                            }
                            for ii in 0..host.n_db() {
                                host.btree_savepoint(ii, p1, k)?;
                            }
                            if is_schema_change {
                                host.savepoint_schema_reset(k)?;
                            }
                        }
                        // Regardless of whether this is a RELEASE or ROLLBACK, destroy all
                        // savepoints nested inside of the savepoint being operated on; a
                        // RELEASE destroys the savepoint too, a ROLLBACK TO restores the
                        // deferred constraint counters it saved.
                        host.savepoint_close(k, p1 == SAVEPOINT_RELEASE);
                        if !is_transaction || p1 == SAVEPOINT_ROLLBACK {
                            host.vtab_savepoint(p1, k)?;
                        }
                    }
                    if self.halted {
                        // "if( p->eVdbeState==VDBE_HALT_STATE ){ rc = SQLITE_DONE; goto vdbe_return; }"
                        return Ok(false);
                    }
                }

                OP_AutoCommit => {
                    let desired_auto_commit = op.p1 != 0;
                    let i_rollback = op.p2 != 0;
                    if desired_auto_commit != host.auto_commit() {
                        if i_rollback {
                            host.index_search_rollback_conflict()?;
                            host.rollback_all()?;
                            host.set_auto_commit(true);
                        } else if desired_auto_commit && host.n_vdbe_write() > 0 {
                            // If this instruction implements a COMMIT and other VMs are writing
                            // return an error indicating that the other VMs must complete first.
                            return Err(SqliteError::new(
                                ErrorCode::Busy,
                                "cannot commit transaction - SQL statements in progress",
                            ));
                        } else if host.fk_deferred_pending()? {
                            // "else if( (rc = sqlite3VdbeCheckFkDeferred(p))!=SQLITE_OK ){ goto vdbe_return; }"
                            self.not_halted = true;
                            #[cfg(feature = "x-detailed-fk-errors")]
                            {
                                let detail = host.last_deferred_fk_detail();
                                return Err(fk_error_with_detail(detail.as_deref()));
                            }
                            #[cfg(not(feature = "x-detailed-fk-errors"))]
                            return Err(fk_error());
                        } else {
                            host.set_auto_commit(desired_auto_commit);
                        }
                        let read_only = self.prog.read_only;
                        match host.halt_transaction(read_only) {
                            Err(e) => {
                                // "if( sqlite3VdbeHalt(p)==SQLITE_BUSY ){ p->pc = (int)(pOp - aOp);
                                //   db->autoCommit = (u8)(1-desiredAutoCommit); p->rc = rc = SQLITE_BUSY;
                                //   goto vdbe_return; }"
                                host.set_auto_commit(!desired_auto_commit);
                                self.pc = pc as i32;
                                self.not_halted = true;
                                return Err(e);
                            }
                            Ok(rc) => {
                                self.halt(host);
                                // sqlite3CloseSavepoints(db)
                                host.close_savepoints();
                                // "if( p->rc==SQLITE_OK ){ rc = SQLITE_DONE; }else{ rc = SQLITE_ERROR; }"
                                if let Some(e) = rc {
                                    self.halt_rc = Some(e.clone());
                                    return Err(e);
                                }
                                return Ok(false);
                            }
                        }
                    }
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        if !desired_auto_commit {
                            "cannot start a transaction within a transaction"
                        } else if i_rollback {
                            "cannot rollback - no transaction is active"
                        } else {
                            "cannot commit - no transaction is active"
                        },
                    ));
                }

                OP_Vacuum => {
                    // "rc = sqlite3RunVacuum(&p->zErrMsg, db, pOp->p1, pOp->p2 ? &aMem[pOp->p2] : 0);
                    // if( rc ) goto abort_due_to_error;"
                    let into = (op.p2 != 0).then(|| self.a_mem[op.p2 as usize].to_value());
                    host.vacuum(op.p1 as usize, into)?;
                }

                OP_IncrVacuum => {
                    // "rc = sqlite3BtreeIncrVacuum(pBt); if( rc ){ if( rc!=SQLITE_DONE ) goto
                    // abort_due_to_error; rc = SQLITE_OK; goto jump_to_p2; }"
                    if !host.incr_vacuum(op.p1 as usize)? {
                        jump_check!(op.p2);
                    }
                }

                OP_Checkpoint => {
                    // "aRes[0] = 0; aRes[1] = aRes[2] = -1; rc = sqlite3Checkpoint(db, pOp->p1,
                    // pOp->p2, &aRes[1], &aRes[2]); if( rc ){ if( rc!=SQLITE_BUSY ) goto
                    // abort_due_to_error; rc = SQLITE_OK; aRes[0] = 1; }"
                    let (busy, n_log, n_ckpt) = host.checkpoint(op.p1 as usize, op.p2)?;
                    let p3 = op.p3 as usize;
                    for (i, v) in [busy, n_log, n_ckpt].into_iter().enumerate() {
                        self.a_mem[p3 + i].set_int64(v);
                    }
                }

                OP_Pagecount => {
                    // out2: r[P2]=sqlite3BtreeLastPage(db->aDb[P1].pBt)
                    let n = host.btree_last_page(op.p1 as usize)?;
                    let out = &mut self.a_mem[op.p2 as usize];
                    out.set_flags(MEM_INT);
                    out.i = i64::from(n);
                }

                OP_MaxPgcnt => {
                    // Do not let the maximum page count fall below the current page count, and
                    // do not change it when P3 is 0.
                    let i_db = op.p1 as usize;
                    let mut new_max = 0u32;
                    if op.p3 != 0 {
                        new_max = host.btree_last_page(i_db)?;
                        if new_max < op.p3 as u32 {
                            new_max = op.p3 as u32;
                        }
                    }
                    let n = host.btree_max_page_count(i_db, new_max)?;
                    let out = &mut self.a_mem[op.p2 as usize];
                    out.set_flags(MEM_INT);
                    out.i = i64::from(n);
                }

                OP_ReadCookie => {
                    let v = host.get_meta(op.p1 as usize, op.p3)?;
                    let out = &mut self.a_mem[op.p2 as usize];
                    out.set_flags(MEM_INT);
                    out.i = i64::from(v as i32);
                }

                OP_SetCookie => {
                    // "if( pOp->p2==BTREE_SCHEMA_VERSION && db->pParse )" (vdbe.c:4436)
                    if op.p2 == 1 && host.parse_active() {
                        return Err(schema_busy());
                    }
                    host.set_cookie(op.p1 as usize, op.p2, op.p3, op.p5)?;
                    if op.p1 == 1 {
                        // Ticket #1644: TEMP schema change expires other VMs, but not self.
                        self.clear_expired(host);
                        self.expired_on_reset = false;
                    }
                }

                OP_SqlExec => {
                    // (zErr || rc: "sqlite3VdbeError(p, "%s", zErr); goto abort_due_to_error;" -
                    // the nested statement's error)
                    let sql = p4_text(&op.p4).map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default();
                    // vdbe.c:7397 sqlite3VdbeError(p, "%s", zErr)
                    host.sql_exec(op.p1, op.p2, &sql).map_err(|e| vdbe_error_s(e, limit_length))?;
                }

                OP_DbLock => {
                    // "if( db->nVdbeRead>1 ){ rc = SQLITE_LOCKED; p->errorAction = OE_Abort;
                    // goto abort_due_to_error; }"
                    if host.other_statement_reading() {
                        return Err(locked_abort());
                    }
                }

                OP_NoWriter => {
                    // "if( sqlite3VdbeOtherWriter(db, p, (Pgno)pOp->p1, pOp->p2) ){ rc =
                    // SQLITE_LOCKED; p->errorAction = OE_Abort; goto abort_due_to_error; }"
                    if host.other_writer(op.p1 as u32, op.p2 as usize) {
                        return Err(locked_abort());
                    }
                }

                OP_Destroy => {
                    if host.parse_active() {
                        return Err(schema_busy()); // vdbe.c:7193
                    }
                    // (out2Prerelease: pOut->flags = MEM_Null)
                    self.a_mem[op.p2 as usize].set_null();
                    let i_db = op.p3 as usize;
                    // sqlite3BtreeDropTable -> sqlite3BtreeClearTable (btree.c:10447, 10385):
                    // "rc = saveAllCursors(pBt, (Pgno)iTable, 0)" gives back the pages the open
                    // cursors on the table hold, so that clearDatabasePage (btree.c:10320) finds
                    // only its own reference.
                    self.save_db_cursors(host, i_db as i8, op.p1 as Pgno, usize::MAX)?;
                    let i_moved = host.destroy_btree(i_db, op.p1 as u32)?;
                    let out = &mut self.a_mem[op.p2 as usize];
                    out.set_flags(MEM_INT);
                    out.i = i64::from(i_moved);
                    if i_moved != 0 {
                        // All OP_Destroy operations occur on the same btree
                        self.reset_schema_on_fault = i_db + 1;
                    }
                }

                OP_VCreate => {
                    // zTab = sqlite3_value_text(&sMem), a copy of the static string in P2
                    let name = match self.a_mem[op.p2 as usize].to_value() {
                        Value::Text(t) => t,
                        other => other.to_text_lossy(),
                    };
                    host.vtab_create(op.p1 as usize, &name)?;
                }

                OP_VDestroy => {
                    if host.parse_active() {
                        return Err(schema_busy()); // vdbe.c:8664
                    }
                    // db->nVDestroy++; rc = sqlite3VtabCallDestroy(db, pOp->p1, pOp->p4.z);
                    // db->nVDestroy--;
                    let name = p4_text(&op.p4).map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default();
                    host.vtab_destroy(op.p1 as usize, &name)?;
                }

                OP_VRename => {
                    // pVtab = pOp->p4.pVtab->pVtab; pName = &aMem[pOp->p1];
                    // rc = sqlite3VdbeChangeEncoding(pName, SQLITE_UTF8);
                    // rc = pVtab->pModule->xRename(pVtab, pName->z);
                    let P4::Vtab(vt) = &op.p4 else {
                        return Err(internal("OP_VRename without P4_VTAB"));
                    };
                    let name = match self.a_mem[op.p1 as usize].to_value() {
                        Value::Text(t) => t,
                        other => other.to_text_lossy(),
                    };
                    host.vtab_rename(vt, &name)?;
                    // "p->expired = 0;" (the ALTER TABLE statements of xRename expired every
                    // statement of the connection, this one included)
                    self.clear_expired(host);
                }

                OP_LoadAnalysis => {
                    if host.parse_active() {
                        return Err(schema_busy()); // vdbe.c:7511
                    }
                    host.load_analysis(op.p1 as usize)?;
                }

                OP_DropTable | OP_DropIndex | OP_DropTrigger => {
                    if host.parse_active() {
                        return Err(schema_busy()); // vdbe.c:7527, 7543, 7559
                    }
                    let name = p4_text(&op.p4).map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default();
                    host.unlink_schema_object(op.opcode, op.p1 as usize, &name)?;
                }

                OP_CreateBtree => {
                    let pgno = host.create_btree(op.p1 as usize, op.p3)?;
                    let out = &mut self.a_mem[op.p2 as usize];
                    out.set_flags(MEM_INT);
                    out.i = i64::from(pgno);
                }

                OP_ParseSchema => {
                    if host.parse_active() {
                        return Err(schema_busy()); // vdbe.c:7428
                    }
                    let z_where = p4_text(&op.p4).map(|b| b.to_vec());
                    self.park_cursors(host);
                    let res = host.parse_schema(op.p1 as usize, z_where.as_deref(), op.p5);
                    if res.is_ok() {
                        self.unpark_cursors(host);
                    }
                    if z_where.is_none() {
                        // "sqlite3InitOne(...); db->mDbFlags |= DBFLAG_SchemaChange; p->expired = 0;"
                        // (vdbe.c:7457: the other statements are expired, this one is not)
                        self.clear_expired(host);
                    }
                    res?;
                }

                OP_JournalMode => {
                    // Change the journal mode of database P1 to P3 (PAGER_JOURNALMODE_QUERY -1:
                    // no change) and store the final journal mode's name in register P2.
                    let mode = if op.p3 == -1 {
                        host.journal_mode_name(op.p1 as usize)
                    } else {
                        host.set_journal_mode(op.p1 as usize, op.p3)?
                    };
                    let out = &mut self.a_mem[op.p2 as usize];
                    out.set_str(mode.as_bytes());
                    out.change_encoding(stmt_enc as u8);
                }

                OP_ReopenIdx | OP_OpenRead | OP_OpenWrite => {
                    let ci = op.p1 as usize;
                    let mut reopened = false;
                    if op.opcode == OP_ReopenIdx
                        && let Some(c) = self.ap_csr[ci].as_deref_mut()
                        && c.pgno_root == op.p2 as u32
                    {
                        c.cur.clear_cursor();
                        reopened = true;
                    }
                    if !reopened {
                        if self.is_expired(host) {
                            // "if( p->expired==1 ){ rc = SQLITE_ABORT_ROLLBACK; goto abort_due_to_error; }"
                            return Err(SqliteError::with_extended(516, "abort due to ROLLBACK"));
                        }
                        let i_db = op.p3;
                        let mut p2 = op.p2 as Pgno;
                        if op.opcode == OP_OpenWrite && op.p5 & OPFLAG_P2ISREG == 0 {
                            host.index_search_conflict(i_db as usize, p2)?;
                        }
                        if op.opcode == OP_OpenWrite {
                            // "if( pDb->pSchema->file_format < p->minWriteFileFormat ){
                            // p->minWriteFileFormat = pDb->pSchema->file_format; }"
                            let ff = host.schema_file_format(i_db as usize);
                            if ff < self.min_write_file_format {
                                self.min_write_file_format = ff;
                            }
                        }
                        if op.opcode == OP_OpenWrite && op.p5 & OPFLAG_P2ISREG != 0 {
                            let m = &mut self.a_mem[op.p2 as usize];
                            m.integerify();
                            p2 = m.i as Pgno;
                        }
                        let (n_field, key_info) = match (&op.p4, &self.rt[pc]) {
                            (P4::KeyInfo(k), OpRt::KeyInfo(rt)) => (i32::from(k.n_all_field), Some(Arc::clone(rt))),
                            (P4::Int32(n), _) => (*n, None),
                            _ => (0, None),
                        };
                        self.allocate_cursor(host, ci, n_field, CURTYPE_BTREE)?;
                        let Some(bt) = host.btree(i_db as usize) else {
                            return Err(internal("database has no b-tree"));
                        };
                        let cur = bt.bc_cursor(p2, op.opcode == OP_OpenWrite, key_info.is_some())?;
                        let c = csr!(ci);
                        c.i_db = i_db as i8;
                        c.null_row = true;
                        c.is_ordered = true;
                        c.pgno_root = p2;
                        *c.cur = cur;
                        c.is_table = key_info.is_none();
                        c.key_info = key_info;
                    }
                    // open_cursor_set_hints:
                    let c = csr!(ci);
                    c.cur.hint_flags((op.p5 & (OPFLAG_BULKCSR | OPFLAG_SEEKEQ)) as u8);
                }

                OP_OpenDup => {
                    let ci = op.p1 as usize;
                    let (n_field, key_info, orders, is_table, pgno_root, is_ordered, btx) = {
                        let orig = csr!(op.p2);
                        orig.no_reuse = true;
                        (orig.n_field, orig.key_info.clone(), orig.orders.clone(), orig.is_table, orig.pgno_root, orig.is_ordered, orig.btx)
                    };
                    let Some(x) = btx else {
                        return Err(internal("OP_OpenDup of a cursor that is not ephemeral"));
                    };
                    self.allocate_cursor(host, ci, n_field, CURTYPE_BTREE)?;
                    let Some(e) = self.ephem.get_mut(x).and_then(|e| e.as_mut()) else {
                        return Err(internal("ephemeral b-tree is closed"));
                    };
                    e.n_ref += 1;
                    let cur = e.bt.bc_cursor(pgno_root, true, key_info.is_some())?;
                    let c = csr!(ci);
                    c.null_row = true;
                    c.is_ephemeral = true;
                    c.key_info = key_info;
                    c.orders = orders;
                    c.is_table = is_table;
                    c.pgno_root = pgno_root;
                    c.is_ordered = is_ordered;
                    c.btx = Some(x);
                    c.no_reuse = true;
                    *c.cur = cur;
                }

                OP_OpenAutoindex | OP_OpenEphemeral => {
                    let ci = op.p1 as usize;
                    if op.p3 > 0 {
                        // Make register P3 point to an empty string
                        self.a_mem[op.p3 as usize].z.clear();
                    }
                    let reuse = match self.ap_csr[ci].as_deref() {
                        Some(c) => !c.no_reuse && op.p2 <= c.n_field && c.btx.is_some(),
                        None => false,
                    };
                    if reuse {
                        // If the ephemeral table is already open and has no duplicates from
                        // OP_OpenDup, then erase all existing content so that the table is
                        // empty again, rather than creating a new table.
                        let (x, root) = {
                            let c = csr!(ci);
                            c.seq_count = 0;
                            c.cache_status = CACHE_STALE;
                            (c.btx.unwrap_or(0), c.pgno_root)
                        };
                        self.save_all_cursors(x, root, usize::MAX)?;
                        let Some(e) = self.ephem.get_mut(x).and_then(|e| e.as_mut()) else {
                            return Err(internal("ephemeral b-tree is closed"));
                        };
                        e.bt.clear_tree(root)?;
                    } else {
                        self.allocate_cursor(host, ci, op.p2, CURTYPE_BTREE)?;
                        let mut bt = host.open_ephemeral()?;
                        let key_info = match &self.rt[pc] {
                            OpRt::KeyInfo(k) => Some(Arc::clone(k)),
                            _ => None,
                        };
                        let (root, is_table, orders) = match &key_info {
                            Some(k) => {
                                let root = bt.create_index()?;
                                (root, false, key_sort_orders(k))
                            }
                            // vdbe.c OP_OpenEphemeral: "If a transient table is required, just use
                            // the automatically created table with root-page 1 (an
                            // BLOB_INTKEY table)": pCx->pgnoRoot = SCHEMA_ROOT.
                            None => (1, true, Vec::new()),
                        };
                        let cur = bt.bc_cursor(root, true, key_info.is_some())?;
                        let x = match self.ephem.iter().position(Option::is_none) {
                            Some(x) => {
                                self.ephem[x] = Some(EphemBt { bt, n_ref: 1 });
                                x
                            }
                            None => {
                                self.ephem.push(Some(EphemBt { bt, n_ref: 1 }));
                                self.ephem.len() - 1
                            }
                        };
                        let c = csr!(ci);
                        c.is_ephemeral = true;
                        c.btx = Some(x);
                        c.key_info = key_info;
                        c.orders = orders;
                        c.pgno_root = root;
                        c.is_table = is_table;
                        *c.cur = cur;
                        c.is_ordered = op.p5 != BTREE_UNORDERED;
                        // (trunk 349d143) "if( pOp->opcode==OP_OpenAutoindex )
                        // sqlite3BtreeCursorHintFlags(pCx->uc.pCursor, BTREE_SEEK_EQ);"
                        if op.opcode == OP_OpenAutoindex {
                            c.cur.hint_flags(BTREE_SEEK_EQ);
                        }
                    }
                    csr!(ci).null_row = true;
                }

                OP_SorterOpen => {
                    let ci = op.p1 as usize;
                    self.allocate_cursor(host, ci, op.p2, CURTYPE_SORTER)?;
                    let OpRt::KeyInfo(k) = &self.rt[pc] else {
                        return Err(internal("OP_SorterOpen without KeyInfo"));
                    };
                    let (pgsz, cache_size, temp_in_memory) = host.sorter_config();
                    let mut sorter = VdbeSorter::init(k, op.p3, pgsz, cache_size, temp_in_memory);
                    sorter.alloc_a_memory()?;
                    sorter.set_vfs(host.sorter_vfs());
                    sorter.set_spill_sink(host.sorter_spill_sink());
                    // sqlite3VdbeSorterInit(): "if( sqlite3TempInMemory(db) || ... ) nWorker = 0;
                    // else nWorker = db->aLimit[SQLITE_LIMIT_WORKER_THREADS]", at most
                    // SORTER_MAX_MERGE_COUNT-1
                    let worker_count = host.sorter_worker_threads().min(15);
                    let within_worker_limit = worker_count <= 8;
                    if !temp_in_memory && worker_count > 0 {
                        sorter.enable_workers(worker_count as usize);
                        if within_worker_limit {
                            sorter.set_worker_mmap_limit(host.share_sorter_mmap_limit());
                        }
                    }
                    let c = csr!(ci);
                    c.key_info = Some(Arc::clone(k));
                    c.sorter = Some(Box::new(sorter));
                }

                OP_SequenceTest => {
                    let c = csr!(op.p1);
                    let v = c.seq_count;
                    c.seq_count += 1;
                    if v == 0 {
                        jump!(op.p2);
                    }
                }

                OP_OpenPseudo => {
                    let ci = op.p1 as usize;
                    self.allocate_cursor(host, ci, op.p3, CURTYPE_PSEUDO)?;
                    let c = csr!(ci);
                    c.null_row = true;
                    c.seek_result = op.p2;
                    c.is_table = true;
                    c.cur.e_state = sqliters_btree::btcursor::CURSOR_VALID;
                }

                OP_Close => {
                    self.free_cursor(host, op.p1 as usize);
                }

                OP_ColumnsUsed => {
                    #[cfg(feature = "column-used-mask")]
                    {
                        // vdbe.c:4953-4958: pC->maskUsed = INT32_TO_64(pOp->p2, pOp->p3)
                        let pc_ = csr!(op.p1);
                        debug_assert_eq!(pc_.e_cur_type, CURTYPE_BTREE);
                        pc_.mask_used = (op.p2 as u32 as u64) | ((op.p3 as u32 as u64) << 32);
                    }
                }

                OP_SeekLT | OP_SeekLE | OP_SeekGE | OP_SeekGT => {
                    let pc_ = csr!(op.p1);
                    let mut oc = op.opcode;
                    let mut eq_only = false;
                    pc_.null_row = false;
                    pc_.deferred_moveto = false;
                    pc_.cache_status = CACHE_STALE;
                    let mut res: i32;
                    let mut skip_to_not_found = false;
                    if pc_.is_table {
                        // The OPFLAG_SEEKEQ/BTREE_SEEK_EQ flag is only set on index cursors.
                        // The input value in P3 might be of any type: integer, real, string,
                        // blob, or NULL. But it needs to be an integer before we can do the
                        // seek, so convert it.
                        let in3 = &mut self.a_mem[op.p3 as usize];
                        let flags3 = in3.flags;
                        if flags3 & (MEM_INT | MEM_REAL | MEM_INT_REAL | MEM_STR) == MEM_STR {
                            in3.apply_numeric_affinity(0);
                        }
                        let i_key = in3.int_value(); // Get the integer key value
                        let new_type = in3.flags; // Record the type after applying numeric affinity
                        in3.flags = flags3; // But convert the type back to its original
                        res = 0;
                        // If the P3 value could not be converted into an integer without
                        // loss of information, then special processing is required...
                        let mut done = false;
                        if new_type & (MEM_INT | MEM_INT_REAL) == 0 {
                            if new_type & MEM_REAL == 0 {
                                if new_type & MEM_NULL != 0 || oc >= OP_SeekGE {
                                    jump!(op.p2);
                                }
                                res = i32::from(btree_of!(pc_).bc_last(&mut pc_.cur)?);
                                skip_to_not_found = true;
                                done = true;
                            } else {
                                let c = sqlite3_int_float_compare(i_key, in3.r);
                                // If the approximation iKey is larger than the actual real
                                // search term, substitute >= for > and < for <=. e.g. if the
                                // search term is 4.9 and the integer approximation 5:
                                //        (x >  4.9)    ->     (x >= 5)
                                //        (x <= 4.9)    ->     (x <  5)
                                if c > 0 {
                                    if (oc & 0x0001) == (OP_SeekGT & 0x0001) {
                                        oc -= 1;
                                    }
                                }
                                // If the approximation iKey is smaller than the actual real
                                // search term, substitute <= for < and > for >=.
                                else if c < 0 && (oc & 0x0001) == (OP_SeekLT & 0x0001) {
                                    oc += 1;
                                }
                            }
                        }
                        if !done {
                            res = btree_of!(pc_).bc_table_moveto(&mut pc_.cur, i_key, false)?;
                            pc_.moveto_target = i_key; // Used by OP_Delete
                        }
                    } else {
                        // For a cursor with the OPFLAG_SEEKEQ/BTREE_SEEK_EQ hint, only the
                        // OP_SeekGE and OP_SeekLE opcodes are allowed, and these must be
                        // immediately followed by an OP_IdxGT or OP_IdxLT opcode,
                        // respectively, with the same key.
                        if pc_.cur.has_hint(BTREE_SEEK_EQ) {
                            eq_only = true;
                        }
                        let n_field = match op.p4 {
                            P4::Int32(n) => n as usize,
                            _ => 0,
                        };
                        let Some(ki) = pc_.key_info.as_deref() else {
                            return Err(internal("index cursor without KeyInfo"));
                        };
                        // The next line of code computes as follows, only faster:
                        //   if( oc==OP_SeekGT || oc==OP_SeekLE ){ r.default_rc = -1; }
                        //   else{ r.default_rc = +1; }
                        let default_rc: i8 = if (1 & (oc - OP_SeekLT)) != 0 { -1 } else { 1 };
                        let p3 = op.p3 as usize;
                        let mut r = UnpackedRecord::new(ki, &self.a_mem[p3..p3 + n_field], n_field as u16, default_rc);
                        r.find_compare();
                        res = index_moveto!(pc_, r);
                        if eq_only && !r.eq_seen {
                            skip_to_not_found = true;
                        }
                    }
                    if !skip_to_not_found {
                        crate::functions::note_search(1);
                        if oc >= OP_SeekGE {
                            if res < 0 || (res == 0 && oc == OP_SeekGT) {
                                res = i32::from(!btree_of!(pc_).bc_next(&mut pc_.cur)?);
                            } else {
                                res = 0;
                            }
                        } else if res > 0 || (res == 0 && oc == OP_SeekLT) {
                            res = i32::from(!btree_of!(pc_).bc_previous(&mut pc_.cur)?);
                        } else {
                            // res might be negative because the table is empty. Check to see
                            // if this is the case.
                            res = i32::from(pc_.cur.eof());
                        }
                    }
                    // seek_not_found:
                    if res != 0 {
                        jump!(op.p2);
                    } else if eq_only {
                        pc += 1; // Skip the OP_IdxLt or OP_IdxGT that follows
                    }
                }

                OP_SeekScan => {
                    // pOp[1] is the OP_SeekGE that follows
                    let nxt = &a_op[pc + 1];
                    let pc_ = csr!(nxt.p1);
                    if pc_.cur.is_valid() {
                        let mut n_step = op.p1;
                        let Some(ki) = pc_.key_info.as_deref() else {
                            return Err(internal("index cursor without KeyInfo"));
                        };
                        let n_field = match nxt.p4 {
                            P4::Int32(n) => n as usize,
                            _ => 0,
                        };
                        let p3 = nxt.p3 as usize;
                        // 0: fall through to the OP_SeekGE; 1: jump to P2 of this opcode;
                        // 2: jump to P2 of the OP_SeekGE
                        let outcome: u8;
                        loop {
                            let mut r = UnpackedRecord::new(ki, &self.a_mem[p3..p3 + n_field], n_field as u16, 0);
                            let res = if r.has_custom_collation() {
                                sqlite3_vdbe_idx_key_read(btree_of!(pc_), &mut pc_.cur, &mut self.scratch)?;
                                let n = self.scratch.len();
                                host.index_search_enter(pc_.i_db as usize, pc_.pgno_root);
                                let rc = r.compare_with_host(&self.scratch, n, Some(&mut *host));
                                host.index_search_leave();
                                rc
                            } else {
                                sqlite3_vdbe_idx_key_compare(btree_of!(pc_), &mut pc_.cur, &mut r, &mut self.scratch)?
                            };
                            if res > 0 && op.p5 == 0 {
                                outcome = 2;
                                break;
                            }
                            if res >= 0 {
                                outcome = 1;
                                break;
                            }
                            if n_step <= 0 {
                                outcome = 0;
                                break;
                            }
                            n_step -= 1;
                            pc_.cache_status = CACHE_STALE;
                            if !btree_of!(pc_).bc_next(&mut pc_.cur)? {
                                outcome = 2;
                                break;
                            }
                        }
                        if outcome == 1 {
                            jump!(op.p2);
                        } else if outcome == 2 {
                            // seekscan_search_fail: Jump to SeekGE.P2, ending the loop
                            jump!(nxt.p2);
                        }
                    }
                }

                OP_SeekHit => {
                    let c = csr!(op.p1);
                    if i32::from(c.seek_hit) < op.p2 {
                        c.seek_hit = op.p2 as u16;
                    } else if i32::from(c.seek_hit) > op.p3 {
                        c.seek_hit = op.p3 as u16;
                    }
                }

                OP_IfNoHope | OP_NoConflict | OP_NotFound | OP_Found => {
                    let p4i = match op.p4 {
                        P4::Int32(n) => n,
                        _ => 0,
                    };
                    let pc_ = csr!(op.p1);
                    if op.opcode == OP_IfNoHope && i32::from(pc_.seek_hit) >= p4i {
                        pc += 1;
                        continue;
                    }
                    // "#ifdef SQLITE_TEST if( pOp->opcode!=OP_NoConflict ) sqlite3_found_count++;"
                    if op.opcode != OP_NoConflict {
                        crate::functions::note_found();
                    }
                    let Some(ki) = pc_.key_info.clone() else {
                        return Err(internal("index cursor without KeyInfo"));
                    };
                    let p3 = op.p3 as usize;
                    let n_field = p4i.max(0) as usize;
                    if n_field > 0 {
                        let mut r = UnpackedRecord::new(&ki, &self.a_mem[p3..p3 + n_field], n_field as u16, 0);
                        // OP_Found tests DISTINCT before OP_MakeRecord normalizes text.
                        // A default supplied for an old row can still use a different encoding.
                        let mixed_encoding_distinct_probe = op.opcode == OP_Found && pc_.is_ephemeral && !pc_.is_ordered
                            && matches!(ki.enc, 2 | 3)
                            && ki.a_coll.first().is_some_and(|coll| {
                                coll.as_ref().is_some_and(|coll| coll.is_binary && coll.enc == ki.enc)
                            })
                            && r.a_mem[0].flags & MEM_STR != 0 && r.a_mem[0].enc != ki.enc;
                        if !mixed_encoding_distinct_probe {
                            r.find_compare();
                        }
                        pc_.seek_result = index_moveto!(pc_, r);
                    } else {
                        // Composite key generated by OP_MakeRecord
                        self.a_mem[p3].expand_blob();
                        let mems = sqlite3_vdbe_record_unpack(&ki, &self.a_mem[p3].z, usize::from(ki.n_key_field) + 1);
                        let mut r = UnpackedRecord::new(&ki, &mems, mems.len() as u16, 0);
                        if mems.is_empty() {
                            return Err(corrupt());
                        }
                        r.find_compare();
                        pc_.seek_result = index_moveto!(pc_, r);
                    }
                    let already_exists = pc_.seek_result == 0;
                    pc_.null_row = !already_exists;
                    pc_.deferred_moveto = false;
                    pc_.cache_status = CACHE_STALE;
                    if op.opcode == OP_Found {
                        if already_exists {
                            jump!(op.p2);
                        }
                    } else {
                        if !already_exists {
                            jump!(op.p2);
                        }
                        if op.opcode == OP_NoConflict {
                            // For the OP_NoConflict opcode, take the jump if any of the input
                            // fields are NULL, since any key with a NULL will conflict with
                            // any other key.
                            if self.a_mem[p3..p3 + n_field].iter().any(|m| m.flags & MEM_NULL != 0) {
                                jump!(op.p2);
                            }
                        }
                        if op.opcode == OP_IfNoHope {
                            pc_.seek_hit = p4i as u16;
                        }
                    }
                }

                OP_SeekRowid | OP_NotExists => {
                    let in3 = &self.a_mem[op.p3 as usize];
                    let i_key: i64;
                    if op.opcode == OP_SeekRowid && in3.flags & (MEM_INT | MEM_INT_REAL) == 0 {
                        // If pIn3->u.i does not contain an integer, compute iKey as the
                        // integer value of pIn3. Jump to P2 if pIn3 cannot be converted into
                        // an integer without loss of information. Take care to avoid changing
                        // the datatype of pIn3, however, as it is used by other parts of the
                        // prepared statement.
                        let mut x = in3.clone();
                        if x.flags & MEM_STR != 0 {
                            x.apply_numeric_affinity(INTAFF_FROMTEXT);
                        }
                        if x.flags & MEM_INT != 0 {
                            i_key = x.i;
                        } else if x.flags & MEM_REAL == 0 || x.r < -9223372036854775808.0 || x.r > 9223372036854774784.0 || {
                            let k = sqlite3_real_to_i64(x.r);
                            k as f64 != x.r
                        } {
                            jump!(op.p2);
                        } else {
                            i_key = sqlite3_real_to_i64(x.r);
                        }
                    } else {
                        i_key = in3.i;
                    }
                    // notExistsWithKey:
                    let pc_ = csr!(op.p1);
                    let bt = btree_of!(pc_);
                    let r = bt.bc_table_moveto(&mut pc_.cur, i_key, false);
                    pc_.moveto_target = i_key; // Used by OP_Delete
                    pc_.null_row = false;
                    pc_.cache_status = CACHE_STALE;
                    pc_.deferred_moveto = false;
                    let res = r?;
                    pc_.seek_result = res;
                    if res != 0 {
                        if op.p2 == 0 {
                            return Err(corrupt());
                        }
                        jump!(op.p2);
                    }
                }

                OP_Sequence => {
                    let c = csr!(op.p1);
                    let v = c.seq_count;
                    c.seq_count += 1;
                    let out = &mut self.a_mem[op.p2 as usize];
                    out.set_flags(MEM_INT);
                    out.i = v;
                }

                OP_NewRowid => {
                    let pc_ = csr!(op.p1);
                    let bt = btree_of!(pc_);
                    let mut v: i64 = 0;
                    const MAX_ROWID: i64 = i64::MAX;
                    if !pc_.use_random_rowid {
                        let res = bt.bc_last(&mut pc_.cur)?;
                        if res {
                            v = 1; // IMP: R-61914-48074
                        } else {
                            v = bt.bc_integer_key(&mut pc_.cur)?;
                            if v == MAX_ROWID {
                                pc_.use_random_rowid = true;
                            } else {
                                v += 1; // IMP: R-29538-34987
                            }
                        }
                    }
                    if op.p3 != 0 {
                        // AUTOINCREMENT: the register of the largest rowid so far, in the root
                        // frame when a trigger program runs
                        let m = match self.frames.first_mut() {
                            Some(f) => &mut f.a_mem[op.p3 as usize],
                            None => &mut self.a_mem[op.p3 as usize],
                        };
                        m.integerify();
                        if m.i == MAX_ROWID || pc_.use_random_rowid {
                            return Err(SqliteError::new(ErrorCode::Full, "database or disk is full")); // IMP: R-17817-00630
                        }
                        if v < m.i + 1 {
                            v = m.i + 1;
                        }
                        m.i = v;
                    }
                    if pc_.use_random_rowid {
                        // IMP: R-07677-41881 The largest ROWID is in use: random rowids until
                        // an unused one is found.
                        let mut cnt = 0;
                        let mut res;
                        loop {
                            v = host.randomness();
                            v &= MAX_ROWID >> 1;
                            v += 1; // Ensure that v is greater than zero
                            let bt = btree_of!(pc_);
                            res = bt.bc_table_moveto(&mut pc_.cur, v, false)?;
                            cnt += 1;
                            if !(res == 0 && cnt < 100) {
                                break;
                            }
                        }
                        if res == 0 {
                            return Err(SqliteError::new(ErrorCode::Full, "database or disk is full")); // IMP: R-38219-53002
                        }
                    }
                    pc_.deferred_moveto = false;
                    pc_.cache_status = CACHE_STALE;
                    // (trunk ee31b82) "pC->seekResult = 0;  /* Cursor moved.  Results are
                    // stale. */"
                    pc_.seek_result = 0;
                    let out = &mut self.a_mem[op.p2 as usize];
                    out.set_flags(MEM_INT);
                    out.i = v;
                }

                OP_Insert => 'op_insert: {
                    let ci = op.p1 as usize;
                    let n_key = self.a_mem[op.p3 as usize].i;
                    // "if( pOp->p4type==P4_TABLE && HAS_UPDATE_HOOK(db) ) pTab = pOp->p4.pTab"
                    // (HAS_UPDATE_HOOK: xPreUpdateCallback||xUpdateCallback)
                    let has_pre = host.has_preupdate_hook();
                    let mut hook_tab = match &op.p4 {
                        P4::Table(t) if has_pre || host.has_update_hook() => Some(Arc::clone(t)),
                        _ => None,
                    };
                    if hook_tab.is_some() && self.is_expired(host) {
                        // "if( p->expired==1 ) goto abort_due_to_expired;" (vdbe.c:5990)
                        self.schema_mismatch = true;
                        return Err(SqliteError::new(ErrorCode::Schema, "database schema has changed"));
                    }
                    if has_pre && let Some(t) = &hook_tab {
                        // Invoke the pre-update hook, if any
                        if op.p5 & OPFLAG_ISUPDATE == 0 {
                            let c = csr!(ci);
                            let i_db = c.i_db as usize;
                            let n_field = c.n_field;
                            let pu = self.make_preupdate(PREUPDATE_INSERT, t, n_key, op.p2 as usize, -1, n_field, Vec::new())
                                .with_encoding(stmt_enc);
                            host.preupdate_hook(i_db, &t.name, &pu)?;
                        }
                        if !host.has_update_hook() || t.no_cols {
                            // Prevent post-update hook from running in cases when it should not
                            hook_tab = None;
                        }
                    }
                    if op.p5 & OPFLAG_ISNOOP != 0 {
                        break 'op_insert;
                    }
                    if op.p5 & OPFLAG_NCHANGE != 0 {
                        self.n_change += 1;
                        if op.p5 & OPFLAG_LASTROWID != 0 {
                            host.set_last_rowid(n_key);
                        }
                    }
                    save_cursors!(ci);
                    let c = csr!(ci);
                    let seek_result = if op.p5 & OPFLAG_USESEEKRESULT != 0 { c.seek_result } else { 0 };
                    let bt = btree_of!(c);
                    // BTREE_PREFORMAT: the cell sqlite3BtreeTransferRow prepared (OP_RowCell)
                    let preformat = op.p5 & OPFLAG_PREFORMAT != 0;
                    let data: &[u8] = if preformat { &self.preformat_cell } else { &self.a_mem[op.p2 as usize].z };
                    bt.bc_set_preformat(preformat);
                    // "if( pData->flags & MEM_Zero ){ x.nZero = pData->u.nZero; }else{ x.nZero = 0; }"
                    let dm = &self.a_mem[op.p2 as usize];
                    if !preformat && dm.flags & MEM_ZERO != 0 {
                        bt.bc_set_zero(dm.n_zero.max(0) as usize);
                    }
                    let rc = bt.bc_insert(
                        &mut c.cur,
                        n_key,
                        data,
                        (op.p5 & (OPFLAG_APPEND | OPFLAG_SAVEPOSITION)) as u8,
                        seek_result,
                        None,
                    );
                    bt.bc_set_preformat(false);
                    c.deferred_moveto = false;
                    c.cache_status = CACHE_STALE;
                    col_cache_ctr = col_cache_ctr.wrapping_add(1);
                    rc?;
                    // sqlite3BtreeInsert: "if( pCur->pKeyInfo==0 ){ ... if( p->hasIncrblobCur ){
                    // invalidateIncrblobCursors(p, pCur->pgnoRoot, pX->nKey, 0); }"
                    if c.is_table && host.has_incrblob() {
                        host.invalidate_incrblob(c.i_db as usize, c.pgno_root, n_key, false);
                    }
                    // Invoke the update-hook if required.
                    if let Some(t) = hook_tab {
                        let i_db = c.i_db as usize;
                        let op_code = if op.p5 & OPFLAG_ISUPDATE != 0 { 23 } else { 18 };
                        host.update_hook(op_code, i_db, &t.name, n_key)?;
                    }
                }

                OP_RowCell => {
                    // rc = sqlite3BtreeTransferRow(pDest->uc.pCursor, pSrc->uc.pCursor, iKey):
                    // the cell of the destination is built here, its overflow pages allocated
                    // between the reads of the source's; the OP_Insert / OP_IdxInsert with
                    // OPFLAG_PREFORMAT that follows stores it.
                    let key = if op.p3 != 0 { self.a_mem[op.p3 as usize].i } else { 0 };
                    let dest_is_table = csr!(op.p1).is_table;
                    let (dst_btx, dst_db) = {
                        let d = csr!(op.p1);
                        (d.btx, d.i_db)
                    };
                    let src = csr!(op.p2);
                    if !src.cur.is_valid() {
                        return Err(corrupt());
                    }
                    let (src_btx, src_db) = (src.btx, src.i_db);
                    let mut rec = std::mem::take(&mut self.preformat_cell);
                    let res = transfer_row(
                        host,
                        &mut self.ephem,
                        (src_btx, src_db),
                        (dst_btx, dst_db),
                        &mut src.cur,
                        dest_is_table,
                        key,
                        &mut rec,
                    );
                    self.preformat_cell = rec;
                    res?;
                }

                OP_VOpen => {
                    // vdbe.c:8732 (trunk f600b79)
                    if host.no_vtab_exec() {
                        return Err(SqliteError::new(
                            ErrorCode::Error,
                            "unsafe use of a virtual table",
                        ));
                    }
                    let P4::Vtab(vt) = &op.p4 else {
                        return Err(internal("OP_VOpen without P4_VTAB"));
                    };
                    let ci = op.p1 as usize;
                    // a cursor already open on this table is reused
                    let reuse = self.ap_csr[ci]
                        .as_deref()
                        .is_some_and(|c| c.e_cur_type == CURTYPE_VTAB && c.vcur.as_ref().is_some_and(|v| v.vt.id == vt.id));
                    if !reuse {
                        let cur = host.vtab_open(vt)?;
                        self.allocate_cursor(host, ci, 0, CURTYPE_VTAB)?;
                        csr!(ci).vcur = Some(VCursor { vt: Arc::clone(vt), cur });
                    }
                }

                OP_VInitIn => {
                    // "pRhs->pCsr = pC->uc.pCursor; pRhs->pOut = &aMem[pOp->p3]; pOut->flags =
                    //  MEM_Null; sqlite3VdbeMemSetPointer(pOut, pRhs, "ValueList", ...)"
                    let out = &mut self.a_mem[op.p2 as usize];
                    out.set_null();
                    out.flags = MEM_NULL | MEM_SUBTYPE;
                    out.e_subtype = b'p';
                    let reg = op.p2 as usize;
                    self.value_lists.retain(|(r, _)| *r != reg);
                    self.value_lists.push((reg, op.p1 as usize));
                }

                OP_VCheck => {
                    // "pOut = &aMem[pOp->p2]; sqlite3VdbeMemSetNull(pOut);" then
                    // "rc = pModule->xIntegrity(pVtab, db->aDb[pOp->p1].zDbSName, pTab->zName,
                    //  pOp->p3, &zErr)"
                    self.a_mem[op.p2 as usize].set_null();
                    let name = match &op.p4 {
                        P4::Table(t) => t.name.clone(),
                        P4::Vtab(v) => v.name.clone(),
                        _ => return Err(internal("OP_VCheck without P4_TABLEREF")),
                    };
                    let vt = P4Vtab { name, ..P4Vtab::default() };
                    if let Some(z_err) = host.vtab_integrity(&vt, &op.p1.to_string(), op.p3 != 0)? {
                        self.a_mem[op.p2 as usize].set_str(z_err.as_bytes());
                    }
                }

                OP_VFilter => {
                    let p3 = op.p3 as usize;
                    let i_query = self.a_mem[p3].i as i32;
                    let n_arg = self.a_mem[p3 + 1].i.max(0) as usize;
                    let args: Vec<Value> = self.a_mem[p3 + 2..p3 + 2 + n_arg].iter().map(Mem::to_module_value).collect();
                    let mut pointers = Vec::new();
                    for (i, mem) in self.a_mem[p3 + 2..p3 + 2 + n_arg].iter().enumerate() {
                        if let Some(pointer) = mem.typed_pointer() {
                            pointers.resize(n_arg, None);
                            pointers[i] = Some(pointer.clone());
                        }
                    }
                    // the arguments that are ValueList pointers of OP_VInitIn: the values of
                    // their cursors (what sqlite3_vtab_in_first / _next return)
                    let mut in_lists: Vec<Option<Vec<Value>>> = vec![None; n_arg];
                    for (ai, slot) in in_lists.iter_mut().enumerate() {
                        let reg = p3 + 2 + ai;
                        let m = &self.a_mem[reg];
                        if m.flags & MEM_SUBTYPE != 0
                            && m.e_subtype == b'p'
                            && m.typed_pointer().is_none()
                            && let Some(&(_, ci)) = self.value_lists.iter().find(|(r, _)| *r == reg)
                        {
                            let c = csr!(ci);
                            let ki = c.key_info.clone();
                            let bt = btree_of!(c);
                            let mut vals = Vec::new();
                            let mut eof = bt.bc_first(&mut c.cur)?;
                            while !eof {
                                let n = bt.bc_payload_size(&mut c.cur)? as usize;
                                let mut key = vec![0u8; n];
                                bt.bc_payload(&mut c.cur, 0, &mut key)?;
                                if let Some(ki) = &ki {
                                    let mems = sqliters_vdbe_record_first(ki, &key);
                                    vals.push(mems);
                                }
                                eof = !bt.bc_next(&mut c.cur)?;
                            }
                            c.cache_status = CACHE_STALE;
                            *slot = Some(vals);
                        }
                    }
                    let idx_str = p4_text(&op.p4).map(|z| String::from_utf8_lossy(z).into_owned());
                    // sqlite3_value_subtype(apArg[i]) (json_each / json_tree of a JSON argument)
                    let subtypes: Vec<u8> = self.a_mem[p3 + 2..p3 + 2 + n_arg]
                        .iter()
                        .map(|m| if m.flags & MEM_SUBTYPE != 0 { m.e_subtype } else { 0 })
                        .collect();
                    // Sync live statement counters & memused before xFilter (sqlite_stmt, stmt.c:218).
                    self.a_counter[SQLITE_STMTSTATUS_VM_STEP] =
                        self.a_counter[SQLITE_STMTSTATUS_VM_STEP].wrapping_add(self.call_steps as u32);
                    self.call_steps = 0;
                    host.sync_running_stmt_status(&self.a_counter, self.memory_used());
                    let c = csr!(op.p1);
                    let Some(vc) = c.vcur.as_mut() else {
                        return Err(internal("OP_VFilter on a cursor that is not a virtual-table cursor"));
                    };
                    if subtypes.iter().any(|&t| t != 0) {
                        vc.cur.set_arg_subtypes(&subtypes);
                    }
                    vc.cur.set_arg_pointers(&pointers);
                    host.vtab_filter_in(&vc.vt, vc.cur.as_mut(), i_query, idx_str.as_deref(), &args, &in_lists)?;
                    let res = host.vtab_eof(&vc.vt, vc.cur.as_mut());
                    c.null_row = false;
                    if res {
                        jump!(op.p2);
                    }
                }

                OP_VColumn => {
                    let c = csr!(op.p1);
                    let p3 = op.p3 as usize;
                    if c.null_row {
                        self.a_mem[p3].set_null();
                    } else {
                        let Some(vc) = c.vcur.as_mut() else {
                            return Err(internal("OP_VColumn on a cursor that is not a virtual-table cursor"));
                        };
                        if op.p5 & OPFLAG_NOCHNG != 0 && host.vtab_column_skips_nochange(&vc.vt, op.p2 as usize) {
                            // "sqlite3VdbeMemSetNull(pDest); pDest->flags = MEM_Null|MEM_Zero;
                            //  pDest->u.nZero = 0;" (the module leaves the result unset)
                            let m = &mut self.a_mem[p3];
                            m.set_null();
                            m.set_flags(MEM_NULL | MEM_ZERO);
                            m.n_zero = 0;
                        } else {
                            let v = host.vtab_column(&vc.vt, vc.cur.as_mut(), op.p2 as usize)?;
                            // (sqlite3_result_subtype of xColumn: json_each / json_tree 'J')
                            let st = vc.cur.column_subtype(op.p2 as usize);
                            let m = &mut self.a_mem[p3];
                            m.set_from_value(&v);
                            if matches!(v, Value::Text(_))
                                && let Some(raw) = vc.cur.column_raw_text(op.p2 as usize)
                            {
                                *m = mem_from_runtime(RuntimeValue::from_utf8_text(raw));
                            }
                            if st != 0 {
                                m.flags |= MEM_SUBTYPE;
                                m.e_subtype = st;
                            }
                            // (sqlite3_result_pointer of xColumn: sqlite3VdbeMemSetPointer)
                            if let Some(ptr) = vc.cur.column_pointer(op.p2 as usize) {
                                *m = mem_from_runtime(RuntimeValue::from_pointer(ptr));
                            }
                        }
                    }
                    crate::functions::note_max_blobsize(&self.a_mem[op.p3 as usize]);
                }

                OP_VNext => {
                    let c = csr!(op.p1);
                    if c.null_row {
                        pc += 1;
                        continue;
                    }
                    let Some(vc) = c.vcur.as_mut() else {
                        return Err(internal("OP_VNext on a cursor that is not a virtual-table cursor"));
                    };
                    host.vtab_next(&vc.vt, vc.cur.as_mut())?;
                    if !host.vtab_eof(&vc.vt, vc.cur.as_mut()) {
                        jump!(op.p2);
                    }
                }

                OP_VBegin => {
                    // vdbe.c:8656 (trunk f600b79)
                    if host.no_vtab_exec() {
                        return Err(SqliteError::new(
                            ErrorCode::Error,
                            "unsafe use of a virtual table",
                        ));
                    }
                    // rc = sqlite3VtabBegin(db, pVTab); sqlite3VtabImportErrmsg(p, pVTab->pVtab)
                    // (sqlite3VtabBegin(db, 0) - CREATE VIRTUAL TABLE - is SQLITE_OK unless a
                    // module's xSync runs, which no statement of this connection can do here)
                    if let P4::Vtab(vt) = &op.p4 {
                        host.vtab_begin(vt)?;
                    }
                }

                OP_VUpdate => {
                    let P4::Vtab(vt) = &op.p4 else {
                        return Err(internal("OP_VUpdate without P4_VTAB"));
                    };
                    let n_arg = op.p2 as usize;
                    let p3 = op.p3 as usize;
                    let args: Vec<Value> = self.a_mem[p3..p3 + n_arg].iter().map(Mem::to_module_value).collect();
                    // sqlite3_value_nochange(): "(p->flags&(MEM_Null|MEM_Zero))==(MEM_Null|MEM_Zero)"
                    let nochange: Vec<bool> = self.a_mem[p3..p3 + n_arg]
                        .iter()
                        .map(|m| m.flags & (MEM_NULL | MEM_ZERO) == (MEM_NULL | MEM_ZERO))
                        .collect();
                    let on_conflict = op.p5 as u8;
                    let r = host.vtab_update(vt, &args, &nochange, on_conflict);
                    let r = match r {
                        Ok(rowid) => {
                            if op.p1 != 0 {
                                host.set_last_rowid(rowid);
                                // vdbe.c:9148 (trunk 42c971b): if argv[1] was NULL, store the
                                // rowid chosen by xUpdate into register P3+1 where RETURNING
                                // can see it.
                                if n_arg > 1 && (self.a_mem[p3 + 1].flags & MEM_NULL) != 0 {
                                    self.a_mem[p3 + 1].set_int64(rowid);
                                }
                            }
                            self.n_change += 1;
                            Ok(())
                        }
                        Err(mut e) if e.code == ErrorCode::Constraint && host.vtab_constraint_support(vt) => {
                            if i32::from(on_conflict) == OE_IGNORE {
                                Ok(())
                            } else {
                                // p->errorAction = ((pOp->p5==OE_Replace) ? OE_Abort : pOp->p5)
                                e.conflict_effect = match i32::from(on_conflict) {
                                    OE_ROLLBACK => ConflictResolutionEffect::Rollback,
                                    OE_FAIL => ConflictResolutionEffect::Fail,
                                    _ => ConflictResolutionEffect::Abort,
                                };
                                Err(e)
                            }
                        }
                        Err(e) => {
                            self.n_change += 1;
                            Err(e)
                        }
                    };
                    r?;
                }

                OP_Delete => 'op_delete: {
                    let ci = op.p1 as usize;
                    let has_incrblob = host.has_incrblob();
                    save_cursors!(ci);
                    let has_pre = host.has_preupdate_hook();
                    let hook_tab = match &op.p4 {
                        P4::Table(t) if has_pre || host.has_update_hook() => Some(Arc::clone(t)),
                        _ => None,
                    };
                    if hook_tab.is_some() && self.is_expired(host) {
                        // "if( p->expired==1 ) goto abort_due_to_expired;" (vdbe.c:6152)
                        self.schema_mismatch = true;
                        return Err(SqliteError::new(ErrorCode::Schema, "database schema has changed"));
                    }
                    let c = csr!(ci);
                    let bt = btree_of!(c);
                    if hook_tab.is_some() && op.p5 & OPFLAG_SAVEPOSITION != 0 && c.is_table {
                        // pC->movetoTarget = sqlite3BtreeIntegerKey(pC->uc.pCursor)
                        c.moveto_target = bt.bc_integer_key(&mut c.cur)?;
                    }
                    if has_pre && let Some(t) = &hook_tab {
                        // Invoke the pre-update-hook if required.
                        let (i_db, target, n_field) = (c.i_db as usize, c.moveto_target, c.n_field);
                        let n = bt.bc_payload_size(&mut c.cur).unwrap_or(0) as usize;
                        let mut rec = vec![0u8; n];
                        if bt.bc_payload(&mut c.cur, 0, &mut rec).is_err() {
                            rec.clear();
                        }
                        let isupd = op.p2 as u16 & OPFLAG_ISUPDATE != 0;
                        let pu = self.make_preupdate(
                            if isupd { PREUPDATE_UPDATE } else { PREUPDATE_DELETE },
                            t,
                            target,
                            op.p3 as usize,
                            if isupd { 0 } else { -1 },
                            n_field,
                            rec,
                        )
                        .with_encoding(stmt_enc);
                        host.preupdate_hook(i_db, &t.name, &pu)?;
                    }
                    if op.p2 as u16 & OPFLAG_ISNOOP != 0 {
                        break 'op_delete;
                    }
                    let c = csr!(ci);
                    let restored = c.cur.e_state >= CURSOR_REQUIRESEEK && btree_of!(c).bc_needs_index_restore(&c.cur);
                    if restored {
                        // (sqlite3BtreeDelete: btreeRestoreCursorPosition of an index cursor)
                        restore_cursor_position(&mut *host, &mut self.ephem, &mut *c)?;
                    }
                    let bt = btree_of!(c);
                    // sqlite3BtreeDelete: "if( pCur->pKeyInfo==0 && p->hasIncrblobCur ){
                    // invalidateIncrblobCursors(p, pCur->pgnoRoot, pCur->info.nKey, 0); }"
                    let blob_row = if c.is_table && has_incrblob {
                        Some(bt.bc_integer_key(&mut c.cur)?)
                    } else {
                        None
                    };
                    // btree.c:9569-9573: "if( rc || pCur->eState!=CURSOR_VALID ) return rc;" after
                    // the restore: a cursor whose entry another cursor on the same tree already
                    // deleted (two indexes sharing a root page) is not on it any more, and
                    // sqlite3BtreeDelete returns SQLITE_OK without deleting.
                    let restored_off_entry = restored && c.cur.e_state != CURSOR_VALID;
                    let rc = if restored_off_entry {
                        Ok(())
                    } else {
                        bt.bc_delete(&mut c.cur, op.p5 as u8)
                    };
                    c.cache_status = CACHE_STALE;
                    col_cache_ctr = col_cache_ctr.wrapping_add(1);
                    c.seek_result = 0;
                    rc?;
                    if let Some(row) = blob_row {
                        host.invalidate_incrblob(c.i_db as usize, c.pgno_root, row, false);
                    }
                    if op.p2 as u16 & OPFLAG_NCHANGE != 0 {
                        self.n_change += 1;
                        // "if( db->xUpdateCallback && ALWAYS(pTab!=0) && HasRowid(pTab) )"
                        if let Some(t) = hook_tab {
                            let (i_db, target) = (c.i_db as usize, c.moveto_target);
                            host.update_hook(9, i_db, &t.name, target)?;
                        }
                    }
                }

                OP_SorterCompare => {
                    let c = csr!(op.p1);
                    let n_key_col = match op.p4 {
                        P4::Int32(n) => n,
                        _ => 0,
                    };
                    let (Some(s), Some(ki)) = (c.sorter.as_ref(), c.key_info.as_ref()) else {
                        return Err(internal("not a sorter"));
                    };
                    let res = s.compare_with_h(ki, &self.a_mem[op.p3 as usize].z, n_key_col, Some(&mut *host));
                    if res != 0 {
                        jump!(op.p2);
                    }
                }

                OP_SorterData => {
                    {
                        let c = csr!(op.p1);
                        let Some(s) = c.sorter.as_ref() else {
                            return Err(internal("not a sorter"));
                        };
                        let out = &mut self.a_mem[op.p2 as usize];
                        out.z.clear();
                        out.z.extend_from_slice(s.rowkey());
                        out.set_type_flag(MEM_BLOB);
                    }
                    csr!(op.p3).cache_status = CACHE_STALE;
                }

                OP_RowData => {
                    let pc_ = csr!(op.p1);
                    let bt = btree_of!(pc_);
                    let n = bt.bc_payload_size(&mut pc_.cur)?;
                    if i64::from(n) > i64::from(limit_length) {
                        return Err(too_big());
                    }
                    let out = &mut self.a_mem[op.p2 as usize];
                    sqlite3_vdbe_mem_from_btree_zero_offset(bt, &mut pc_.cur, n, &mut out.z)?;
                    out.set_flags(MEM_BLOB);
                    crate::functions::note_max_blobsize(&self.a_mem[op.p2 as usize]);
                }

                OP_Rowid => {
                    let pc_ = csr!(op.p1);
                    let p2 = op.p2 as usize;
                    if pc_.null_row {
                        self.a_mem[p2].set_null();
                    } else if let Some(vc) = pc_.vcur.as_mut() {
                        // "else if( pC->eCurType==CURTYPE_VTAB ){ rc = pModule->xRowid(pC->uc.pVCur, &v); }"
                        let v = host.vtab_rowid(&vc.vt, vc.cur.as_mut())?;
                        let out = &mut self.a_mem[p2];
                        out.set_flags(MEM_INT);
                        out.i = v;
                    } else {
                        let v: i64;
                        if pc_.deferred_moveto {
                            v = pc_.moveto_target;
                        } else {
                            cursor_restore(&mut *host, &mut self.ephem, &mut *pc_)?;
                            if pc_.null_row {
                                self.a_mem[p2].set_null();
                                pc += 1;
                                continue;
                            }
                            v = btree_of!(pc_).bc_integer_key(&mut pc_.cur)?;
                        }
                        let out = &mut self.a_mem[p2];
                        out.set_flags(MEM_INT);
                        out.i = v;
                    }
                }

                OP_Stale => {
                    // The pseudo-cursor P1 has new content: "pC->cacheStatus = CACHE_STALE;"
                    csr!(op.p1 as usize).cache_status = CACHE_STALE;
                }

                OP_NullRow => {
                    let ci = op.p1 as usize;
                    if self.ap_csr[ci].is_none() {
                        // If the cursor is not already open, create a special kind of
                        // pseudo-cursor that always gives null rows.
                        self.allocate_cursor(host, ci, 1, CURTYPE_PSEUDO)?;
                        let c = csr!(ci);
                        c.seek_result = 0;
                        c.is_table = true;
                        c.no_reuse = true;
                        c.cur.e_state = sqliters_btree::btcursor::CURSOR_VALID;
                    }
                    let c = csr!(ci);
                    c.null_row = op.p2 == 0;
                    c.cache_status = CACHE_STALE;
                    if c.e_cur_type == CURTYPE_BTREE {
                        c.cur.clear_cursor();
                    } else if c.e_cur_type == CURTYPE_PSEUDO && c.seek_result > 0 {
                        // trunk 802f993: the register that holds the pseudo-cursor's record
                        // gets the record of one NULL column (static nullRecord[] = {2, 0})
                        c.null_row = true;
                        let reg = c.seek_result as usize;
                        self.a_mem[reg].set_blob(&[0x02, 0x00]);
                    }
                }

                OP_SeekEnd | OP_Last => {
                    let pc_ = csr!(op.p1);
                    if op.opcode == OP_SeekEnd {
                        pc_.seek_result = -1;
                        if pc_.cur.is_valid() {
                            pc += 1;
                            continue;
                        }
                    }
                    let bt = btree_of!(pc_);
                    let r = bt.bc_last(&mut pc_.cur);
                    pc_.deferred_moveto = false;
                    pc_.cache_status = CACHE_STALE;
                    let res = r?;
                    pc_.null_row = res;
                    if op.p2 > 0 && res {
                        jump!(op.p2);
                    }
                }

                OP_IfSizeBetween => {
                    let pc_ = csr!(op.p1);
                    let bt = btree_of!(pc_);
                    let res = bt.bc_first(&mut pc_.cur)?;
                    let sz: i64 = if res {
                        -1 // -Infinity encoding
                    } else {
                        i64::from(sqlite3_log_est(bt.bc_row_count_est(&pc_.cur) as u64))
                    };
                    let p4 = match op.p4 {
                        P4::Int32(n) => n,
                        _ => 0,
                    };
                    if sz >= i64::from(op.p3) && sz <= i64::from(p4) {
                        jump!(op.p2);
                    }
                }

                OP_SorterSort | OP_Sort | OP_Rewind => {
                    if op.opcode != OP_Rewind {
                        crate::functions::note_sort();
                        crate::functions::note_search(-1);
                        self.a_counter[SQLITE_STMTSTATUS_SORT] += 1;
                    }
                    let pc_ = csr!(op.p1);
                    let res: bool;
                    if pc_.e_cur_type == CURTYPE_SORTER {
                        let Some(s) = pc_.sorter.as_mut() else {
                            return Err(internal("not a sorter"));
                        };
                        s.set_mmap_limit(host.sorter_mmap_limit());
                        res = s.rewind_checked_h(Some(&mut *host))?;
                    } else {
                        let bt = btree_of!(pc_);
                        let r = bt.bc_first(&mut pc_.cur);
                        pc_.deferred_moveto = false;
                        pc_.cache_status = CACHE_STALE;
                        res = r?;
                    }
                    pc_.null_row = res;
                    if op.p2 > 0 && res {
                        jump!(op.p2);
                    }
                }

                OP_IfEmpty => {
                    let pc_ = csr!(op.p1);
                    let bt = btree_of!(pc_);
                    if bt.bc_is_empty(&mut pc_.cur)? {
                        jump!(op.p2);
                    }
                }

                OP_SorterNext | OP_Prev | OP_Next => {
                    let pc_ = csr!(op.p1);
                    let ok: bool;
                    if op.opcode == OP_SorterNext {
                        let Some(s) = pc_.sorter.as_mut() else {
                            return Err(internal("not a sorter"));
                        };
                        s.set_mmap_limit(host.sorter_mmap_limit());
                        ok = s.next_checked_h(Some(&mut *host))?;
                    } else {
                        if pc_.cur.e_state >= CURSOR_REQUIRESEEK {
                            if let Err(e) = restore_cursor_position(&mut *host, &mut self.ephem, &mut *pc_) {
                                pc_.cache_status = CACHE_STALE;
                                return Err(e);
                            }
                        }
                        let bt = btree_of!(pc_);
                        let r = if op.opcode == OP_Prev { bt.bc_previous(&mut pc_.cur) } else { bt.bc_next(&mut pc_.cur) };
                        ok = r?;
                    }
                    // next_tail:
                    pc_.cache_status = CACHE_STALE;
                    if ok {
                        pc_.null_row = false;
                        self.a_counter[(op.p5 as usize).min(8)] += 1;
                        crate::functions::note_search(1);
                        jump_check!(op.p2);
                    }
                    pc_.null_row = true;
                    check_int!();
                }

                OP_IdxInsert => {
                    let ci = op.p1 as usize;
                    if op.p5 & OPFLAG_NCHANGE != 0 {
                        self.n_change += 1;
                    }
                    self.a_mem[op.p2 as usize].expand_blob();
                    save_cursors!(ci);
                    let c = csr!(ci);
                    if op.p5 & OPFLAG_PREFORMAT != 0 {
                        // "assert( (flags & BTREE_PREFORMAT)==0 || seekResult || pCur->pKeyInfo==0 )":
                        // the cell sqlite3BtreeTransferRow prepared (OP_RowCell) goes in at the
                        // position OP_SeekEnd found; no key comparison is needed.
                        let seek_result = if op.p5 & OPFLAG_USESEEKRESULT != 0 { c.seek_result } else { 0 };
                        let bt = btree_of!(c);
                        bt.bc_set_preformat(true);
                        let rc = bt.bc_insert(
                            &mut c.cur,
                            0,
                            &self.preformat_cell,
                            (op.p5 & (OPFLAG_APPEND | OPFLAG_SAVEPOSITION)) as u8,
                            seek_result,
                            None,
                        );
                        bt.bc_set_preformat(false);
                        c.cache_status = CACHE_STALE;
                        rc?;
                    } else {
                        let Some(ki) = c.key_info.clone() else {
                            return Err(internal("index cursor without KeyInfo"));
                        };
                        let seek_result = if op.p5 & OPFLAG_USESEEKRESULT != 0 { c.seek_result } else { 0 };
                        let flags = (op.p5 & (OPFLAG_APPEND | OPFLAG_SAVEPOSITION)) as u8;
                        let n_mem = match op.p4 {
                            P4::Int32(n) => n.max(0) as usize,
                            _ => 0,
                        };
                        let p3 = op.p3 as usize;
                        let sort_error = None;
                        let rc = if n_mem > 0 {
                            // "r.aMem = pX->aMem; r.nField = pX->nMem; r.default_rc = 0"
                            let mut r = UnpackedRecord::new(&ki, &self.a_mem[p3..p3 + n_mem], n_mem as u16, 0);
                            r.sort_error = sort_error;
                            r.find_compare();
                            // (sqlite3BtreeInsert's btreeMoveto when the cursor is not
                            // positioned, made here when the key needs the connection)
                            if seek_result == 0 && flags & (OPFLAG_SAVEPOSITION as u8) == 0 && r.has_custom_collation() {
                                let moved = index_moveto!(c, r);
                                btree_of!(c).bc_insert_positioned(&mut c.cur, 0, &self.a_mem[op.p2 as usize].z, flags, moved)
                            } else {
                                btree_of!(c).bc_insert(&mut c.cur, 0, &self.a_mem[op.p2 as usize].z, flags, seek_result, Some(&mut r))
                            }
                        } else {
                            // btreeMoveto: sqlite3VdbeRecordUnpack of the key (reusing scratch buffer)
                            let mut mems = std::mem::take(&mut self.unpack_scratch);
                            sqlite3_vdbe_record_unpack_into(&ki, &self.a_mem[op.p2 as usize].z, usize::from(ki.n_key_field) + 1, &mut mems);
                            if seek_result == 0 && (mems.is_empty() || mems.len() > usize::from(ki.n_all_field)) {
                                self.unpack_scratch = mems;
                                return Err(corrupt());
                            }
                            let mut r = UnpackedRecord::new(&ki, &mems, mems.len() as u16, 0);
                            r.sort_error = sort_error;
                            r.find_compare();
                            let res = if seek_result == 0 && flags & (OPFLAG_SAVEPOSITION as u8) == 0 && r.has_custom_collation() {
                                let moved = index_moveto!(c, r);
                                btree_of!(c).bc_insert_positioned(&mut c.cur, 0, &self.a_mem[op.p2 as usize].z, flags, moved)
                            } else {
                                btree_of!(c).bc_insert(&mut c.cur, 0, &self.a_mem[op.p2 as usize].z, flags, seek_result, Some(&mut r))
                            };
                            self.unpack_scratch = mems;
                            res
                        };
                        c.cache_status = CACHE_STALE;
                        if let Some(error) = self.sort_callback_error() {
                            return Err(error);
                        }
                        rc?;
                    }
                }

                OP_IFindKey => {
                    // (always follows an OP_Found with the same P1, P2 and P3; integrity_check)
                    let P4::Index(x) = &op.p4 else {
                        return Err(internal("OP_IFindKey without P4_INDEX"));
                    };
                    if self.is_expired(host) {
                        // abort_due_to_expired
                        self.schema_mismatch = true;
                        return Err(SqliteError::new(ErrorCode::Schema, "database schema has changed"));
                    }
                    let ci = op.p1 as usize;
                    let c = csr!(ci);
                    let Some(ki) = c.key_info.clone() else {
                        return Err(internal("index cursor without KeyInfo"));
                    };
                    let mask = host.index_expr_mask(c.i_db as usize, &x.name);
                    let p3 = op.p3 as usize;
                    let n_field = usize::from(x.n_column);
                    // "rc = sqlite3VdbeFindIndexKey(pC->uc.pCursor, pOp->p4.pIdx, &r, &res, 1);
                    // if( rc || res!=0 ){ rc = SQLITE_OK; goto jump_to_p2; }"
                    let res = find_index_key(&mut *host, &mut self.ephem, &mut *c, mask, &ki, &self.a_mem[p3..p3 + n_field], true);
                    if !matches!(res, Ok(0)) {
                        jump_check!(op.p2);
                    }
                    csr!(ci).null_row = false;
                }

                OP_IdxDelete => {
                    let ci = op.p1 as usize;
                    save_cursors!(ci);
                    let c = csr!(ci);
                    let Some(ki) = c.key_info.clone() else {
                        return Err(internal("index cursor without KeyInfo"));
                    };
                    let p2 = op.p2 as usize;
                    let n_field = op.p5 as usize;
                    let res = {
                        let mut r = UnpackedRecord::new(&ki, &self.a_mem[p2..p2 + n_field], n_field as u16, 0);
                        r.find_compare();
                        index_moveto!(c, r)
                    };
                    let res = if res != 0 {
                        // rc = sqlite3VdbeFindIndexKey(pCrsr, pOp->p4.pIdx, &r, &res, 0)
                        let mask = match &op.p4 {
                            P4::Index(x) => host.index_expr_mask(c.i_db as usize, &x.name),
                            _ => 0,
                        };
                        find_index_key(&mut *host, &mut self.ephem, &mut *c, mask, &ki, &self.a_mem[p2..p2 + n_field], false)?
                    } else {
                        0
                    };
                    let c = csr!(ci);
                    let bt = btree_of!(c);
                    if res != 0 {
                        if !host.writable_schema() {
                            // sqlite3ReportError(SQLITE_CORRUPT_INDEX, __LINE__, "index corruption")
                            return Err(SqliteError::with_extended(779, "database disk image is malformed"));
                        }
                        c.cache_status = CACHE_STALE;
                        c.seek_result = 0;
                        pc += 1;
                        continue;
                    }
                    if op.p3 != 0 {
                        // vdbeIndexKeyCompare: the entry equals the new key byte for byte
                        let m = &self.a_mem[op.p3 as usize];
                        if m.flags & MEM_BLOB != 0 {
                            let n_key = bt.bc_payload_size(&mut c.cur)?;
                            if n_key as usize == m.z.len() {
                                let mut k = vec![0u8; n_key as usize];
                                bt.bc_payload(&mut c.cur, 0, &mut k)?;
                                if k == m.z {
                                    self.a_mem[op.p3 as usize].set_null();
                                    pc += 1;
                                    continue;
                                }
                            }
                        }
                    }
                    bt.bc_delete(&mut c.cur, BTREE_AUXDELETE)?;
                    c.cache_status = CACHE_STALE;
                    c.seek_result = 0;
                }

                OP_Clear => {
                    // sqlite3BtreeClearTable(db->aDb[pOp->p2].pBt, (u32)pOp->p1, &nChange)
                    host.index_search_conflict(op.p2 as usize, op.p1 as u32)?;
                    self.save_db_cursors(host, op.p2 as i8, op.p1 as Pgno, usize::MAX)?;
                    let Some(bt) = host.btree(op.p2 as usize) else {
                        return Err(internal("database has no b-tree"));
                    };
                    let n = bt.bc_clear_table(op.p1 as Pgno, op.p3 != 0)? as i64;
                    // sqlite3BtreeClearTable: "if( p->hasIncrblobCur ){
                    // invalidateIncrblobCursors(p, (Pgno)iTable, 0, 1); }"
                    if host.has_incrblob() {
                        host.invalidate_incrblob(op.p2 as usize, op.p1 as u32, 0, true);
                    }
                    if op.p3 != 0 {
                        self.n_change += n;
                        if op.p3 > 0 {
                            self.a_mem[op.p3 as usize].i += n;
                        }
                    }
                }

                OP_ResetCount => {
                    // sqlite3VdbeSetChanges(db, p->nChange); p->nChange = 0;
                    host.set_changes(self.n_change);
                    self.n_change = 0;
                }

                OP_SorterInsert => {
                    self.a_mem[op.p2 as usize].expand_blob();
                    let c = csr!(op.p1);
                    let Some(s) = c.sorter.as_mut() else {
                        return Err(internal("not a sorter"));
                    };
                    s.set_mmap_limit(host.sorter_mmap_limit());
                    #[cfg(feature = "test-diagnostics")]
                    {
                        let fail_first_reserve = s.first_record_pending()
                            && self.frames.is_empty()
                            && prog.window_input_sorters.contains(&op.p1)
                            && host.take_window_sort_reserve_fault();
                        s.write_checked_with_reserve_fault(&self.a_mem[op.p2 as usize].z, || fail_first_reserve, Some(&mut *host))?;
                    }
                    #[cfg(not(feature = "test-diagnostics"))]
                    s.write_checked_h(&self.a_mem[op.p2 as usize].z, Some(&mut *host))?;
                }

                OP_DeferredSeek | OP_IdxRowid => {
                    let ci = op.p1 as usize;
                    let rowid: Option<i64> = {
                        let pc_ = csr!(ci);
                        // The IdxRowid and Seek opcodes are combined because of the
                        // commonality of sqlite3VdbeCursorRestore() and
                        // sqlite3VdbeIdxRowid().
                        cursor_restore(&mut *host, &mut self.ephem, &mut *pc_)?;
                        let bt = btree_of!(pc_);
                        if !pc_.null_row { Some(sqlite3_vdbe_idx_rowid(bt, &mut pc_.cur, &mut self.scratch)?) } else { None }
                    };
                    match rowid {
                        Some(rowid) => {
                            if op.opcode == OP_DeferredSeek {
                                let t = csr!(op.p3);
                                t.null_row = false;
                                t.moveto_target = rowid;
                                t.deferred_moveto = true;
                                t.cache_status = CACHE_STALE;
                                t.alt_map_op = if matches!(op.p4, P4::IntArray(_)) { Some(pc) } else { None };
                                t.p_alt_cursor = Some(ci);
                            } else {
                                let out = &mut self.a_mem[op.p2 as usize];
                                out.set_flags(MEM_INT);
                                out.i = rowid;
                            }
                        }
                        None => self.a_mem[op.p2 as usize].set_null(),
                    }
                }

                OP_FinishSeek => {
                    let pc_ = csr!(op.p1);
                    if pc_.deferred_moveto {
                        let bt = btree_of!(pc_);
                        finish_moveto(bt, pc_)?;
                    }
                }

                OP_IdxLE | OP_IdxGT | OP_IdxLT | OP_IdxGE => {
                    let pc_ = csr!(op.p1);
                    let Some(ki) = pc_.key_info.as_deref() else {
                        return Err(internal("index cursor without KeyInfo"));
                    };
                    let n_field = match op.p4 {
                        P4::Int32(n) => n as usize,
                        _ => 0,
                    };
                    let default_rc: i8 = if op.opcode < OP_IdxLT { -1 } else { 0 };
                    let p3 = op.p3 as usize;
                    let mut r = UnpackedRecord::new(ki, &self.a_mem[p3..p3 + n_field], n_field as u16, default_rc);
                    // Inlined version of sqlite3VdbeIdxKeyCompare()
                    let comparison = if r.has_custom_collation() {
                        sqlite3_vdbe_idx_key_read(btree_of!(pc_), &mut pc_.cur, &mut self.scratch).map(|()| {
                            let n = self.scratch.len();
                            host.index_search_enter(pc_.i_db as usize, pc_.pgno_root);
                            let rc = r.compare_with_host(&self.scratch, n, Some(&mut *host));
                            host.index_search_leave();
                            rc
                        })
                    } else {
                        sqlite3_vdbe_idx_key_compare(btree_of!(pc_), &mut pc_.cur, &mut r, &mut self.scratch)
                    };
                    if let Some(error) = self.sort_callback_error() {
                        return Err(error);
                    }
                    // End of inlined sqlite3VdbeIdxKeyCompare()
                    let mut res = comparison?;
                    if (op.opcode & 1) == (OP_IdxLT & 1) {
                        res = -res;
                    } else {
                        res += 1;
                    }
                    if res > 0 {
                        jump!(op.p2);
                    }
                }

                OP_ResetSorter => {
                    let ci = op.p1 as usize;
                    let c = csr!(ci);
                    if c.e_cur_type == CURTYPE_SORTER {
                        if let Some(s) = c.sorter.as_mut() {
                            s.reset();
                        }
                    } else {
                        let (Some(x), root) = (c.btx, c.pgno_root) else {
                            return Err(internal("OP_ResetSorter on a table that is not ephemeral"));
                        };
                        // sqlite3BtreeClearTableOfCursor
                        self.save_all_cursors(x, root, usize::MAX)?;
                        let Some(e) = self.ephem.get_mut(x).and_then(|e| e.as_mut()) else {
                            return Err(internal("ephemeral b-tree is closed"));
                        };
                        e.bt.clear_tree(root)?;
                        e.bt.statement_end();
                    }
                }

                OP_RowSetAdd => {
                    let p1 = op.p1 as usize;
                    let v = self.a_mem[op.p2 as usize].i;
                    self.rowset_of(p1).insert(v);
                }

                OP_RowSetRead => {
                    let p1 = op.p1 as usize;
                    let val = if self.a_mem[p1].flags & MEM_BLOB == 0 { None } else { self.rowset_of(p1).next() };
                    match val {
                        None => {
                            // The boolean index is empty
                            self.a_mem[p1].set_null();
                            jump_check!(op.p2);
                        }
                        Some(v) => {
                            // A value was pulled from the index
                            self.a_mem[op.p3 as usize].set_int64(v);
                        }
                    }
                    check_int!();
                }

                OP_RowSetTest => {
                    let p1 = op.p1 as usize;
                    let i_set = match op.p4 {
                        P4::Int32(n) => n,
                        _ => 0,
                    };
                    let v = self.a_mem[op.p3 as usize].i;
                    let rs = self.rowset_of(p1);
                    if i_set != 0 && rs.test(i_set, v) {
                        jump!(op.p2);
                    }
                    if i_set >= 0 {
                        rs.insert(v);
                    }
                }

                OP_MemMax => {
                    // pIn1: the register of the root frame
                    self.root_mem(op.p1 as usize).integerify();
                    self.a_mem[op.p2 as usize].integerify();
                    let v2 = self.a_mem[op.p2 as usize].i;
                    let m1 = self.root_mem(op.p1 as usize);
                    if m1.i < v2 {
                        m1.i = v2;
                    }
                }

                OP_IfPos => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    if m.i > 0 {
                        m.i -= i64::from(op.p3);
                        jump!(op.p2);
                    }
                }

                OP_OffsetLimit => {
                    let x = self.a_mem[op.p1 as usize].i;
                    let y = self.a_mem[op.p3 as usize].i;
                    let out = &mut self.a_mem[op.p2 as usize];
                    out.set_flags(MEM_INT);
                    out.i = if x <= 0 {
                        // If the LIMIT is less than or equal to zero, loop forever. This is
                        // documented. But also, if the LIMIT+OFFSET exceeds 2^63 then also
                        // loop forever. This is undocumented.
                        -1
                    } else {
                        x.checked_add(if y > 0 { y } else { 0 }).unwrap_or(-1)
                    };
                }

                OP_IfNotZero => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    if m.i != 0 {
                        if m.i > 0 {
                            m.i -= 1;
                        }
                        jump!(op.p2);
                    }
                }

                OP_DecrJumpZero => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    if m.i > SMALLEST_INT64 {
                        m.i -= 1;
                    }
                    if m.i == 0 {
                        jump!(op.p2);
                    }
                }

                OP_AggInverse | OP_AggStep | OP_AggStep1 => {
                    let (func, argc): (&Arc<FuncDef>, usize) = match &op.p4 {
                        P4::FuncDef(f) => (f, op.p5 as usize),
                        P4::FuncCtx(c) => (&c.p_func, usize::from(c.argc)),
                        _ => return Err(internal("OP_AggStep without a function")),
                    };
                    let reg = op.p3 as usize;
                    if self.a_agg.len() <= reg {
                        self.a_agg.resize_with(reg + 1, || None);
                    }
                    if self.a_mem[reg].flags & MEM_AGG == 0 || self.a_agg[reg].is_none() {
                        let ctx = self.agg_new(host, func, argc, pc)?;
                        self.a_agg[reg] = Some(ctx);
                        self.a_mem[reg].z.clear();
                        self.a_mem[reg].set_flags(MEM_AGG);
                        // sqlite3_aggregate_context(): "sqlite3VdbeMemClearAndResize(pMem, nByte)"
                        // (at least 32 bytes: sqlite3VdbeMemGrow); the sizes of the built-in
                        // contexts: CountCtx 8, SumCtx 48, a Mem for min()/max().
                        let n_byte = match &self.a_agg[reg] {
                            Some(AggCtx::MinMax { .. }) => 56,
                            Some(AggCtx::Sum { .. }) => 48,
                            Some(AggCtx::Host(_)) if matches!(func.name.to_ascii_lowercase().as_str(), "sum" | "total" | "avg") => 48,
                            _ => 32,
                        };
                        let m = &mut self.a_mem[reg];
                        let _ = m.z.try_reserve_exact(n_byte);
                        if !m.account() {
                            return Err(SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str()));
                        }
                    }
                    let p2 = op.p2 as usize;
                    let mut skip = false;
                    match self.a_agg[reg].as_mut() {
                        Some(AggCtx::Count { cnt, star }) => {
                            if *star || (self.a_mem[p2].flags & MEM_NULL) == 0 {
                                if op.p1 != 0 {
                                    *cnt -= 1;
                                } else {
                                    *cnt += 1;
                                }
                            }
                        }
                        Some(AggCtx::Sum { ctx, cnt, .. }) => {
                            if op.p1 != 0 {
                                if ctx.inverse_mem(&self.a_mem[p2], stmt_enc) {
                                    *cnt -= 1;
                                }
                            } else if ctx.step_mem(&self.a_mem[p2], stmt_enc) {
                                *cnt += 1;
                            }
                        }
                        Some(AggCtx::MinMax { best, is_max, coll }) => {
                            // minmaxStep
                            let arg = &self.a_mem[p2];
                            if arg.flags & MEM_NULL != 0 {
                                if best.is_some() {
                                    skip = true;
                                }
                            } else if let Some(b) = best {
                                let cmp = sqlite3_mem_compare_h(Some(&mut *host), b, arg, coll.as_deref());
                                if (*is_max && cmp < 0) || (!*is_max && cmp > 0) {
                                    *b = arg.clone();
                                } else {
                                    skip = true;
                                }
                            } else {
                                *best = Some(arg.clone());
                            }
                        }
                        Some(AggCtx::Host(Some(a))) => {
                            let id = *a;
                            let args: Vec<RuntimeValue> = self.a_mem[p2..p2 + argc].iter().map(Mem::to_runtime_value).collect();
                            let result = if op.p1 != 0 { host.agg_inverse(id, &args) } else { host.agg_step(id, &args) };
                            result.map_err(|e| vdbe_error_s(e, limit_length))?;
                        }
                        Some(AggCtx::Win(w)) => {
                            // (pCtx->isError: "sqlite3VdbeError(p, "%s", sqlite3_value_text(pCtx->pOut))")
                            if let Err(msg) = w.step(op.p1 != 0, &mut self.a_mem[p2..p2 + argc]) {
                                return Err(vdbe_error_s(SqliteError::new(ErrorCode::Error, msg), limit_length));
                            }
                        }
                        _ => return Err(internal("aggregate context lost")),
                    }
                    if skip && pc > 0 {
                        // sqlite3SkipAccumulatorLoad
                        let i = a_op[pc - 1].p1;
                        if i != 0 {
                            self.a_mem[i as usize].set_int64(1);
                        }
                    }
                }

                OP_AggValue | OP_AggFinal => {
                    let func: &Arc<FuncDef> = match &op.p4 {
                        P4::FuncDef(f) => f,
                        P4::FuncCtx(c) => &c.p_func,
                        _ => return Err(internal("OP_AggFinal without a function")),
                    };
                    let reg = op.p1 as usize;
                    if self.a_agg.len() <= reg {
                        self.a_agg.resize_with(reg + 1, || None);
                    }
                    let has = self.a_mem[reg].flags & MEM_AGG != 0 && self.a_agg[reg].is_some();
                    if !has {
                        // xFinalize on an accumulator that was never stepped
                        let ctx = self.agg_new(host, func, usize::from(func.n_arg.max(0) as u16), pc)?;
                        self.a_agg[reg] = Some(ctx);
                    }
                    let is_value = op.p3 != 0;
                    let mut rv: Mem = match self.a_agg[reg].as_mut() {
                        Some(AggCtx::Count { cnt, .. }) => {
                            let mut m = Mem::null();
                            m.set_int64(*cnt);
                            m
                        }
                        Some(AggCtx::Sum { ctx, cnt, kind }) => {
                            let v = match kind {
                                SumAggKind::Sum => ctx.finalize_sum(*cnt),
                                SumAggKind::Total => ctx.finalize_total(),
                                SumAggKind::Avg => ctx.finalize_avg(*cnt),
                            };
                            let mut m = Mem::null();
                            m.set_from_value(&v);
                            m
                        }
                        Some(AggCtx::MinMax { best, .. }) => best.clone().unwrap_or_else(Mem::null),
                        Some(AggCtx::Win(w)) => w.value(!is_value).unwrap_or_else(Mem::null),
                        Some(AggCtx::Host(a)) => {
                            let v = if is_value {
                                match *a {
                                    Some(id) => host.agg_value(id).map_err(|e| vdbe_error_s(e, limit_length))?,
                                    None => RuntimeValue::plain(Value::Null),
                                }
                            } else {
                                match a.take() {
                                    Some(id) => host.agg_finalize(id).map_err(|e| vdbe_error_s(e, limit_length))?,
                                    None => RuntimeValue::plain(Value::Null),
                                }
                            };
                            mem_from_runtime(v)
                        }
                        None => Mem::null(),
                    };
                    // OP_AggFinal and OP_AggValue expose text in the database encoding.
                    rv.change_encoding(stmt_enc as u8);
                    if rv.too_big(limit_length) {
                        return Err(too_big());
                    }
                    if is_value {
                        self.a_mem[op.p3 as usize] = rv;
                    } else {
                        self.a_agg[reg] = None;
                        self.a_mem[reg] = rv;
                        crate::functions::note_max_blobsize(&self.a_mem[reg]);
                    }
                }

                OP_PureFunc | OP_Function => {
                    let P4::FuncCtx(ctx) = &op.p4 else {
                        return Err(internal("OP_Function without a context"));
                    };
                    let argc = usize::from(ctx.argc);
                    let p2 = op.p2 as usize;
                    let func = &ctx.p_func;
                    let mut out: Mem;
                    if func.user_data == crate::analyze_c::ANALYZE_STAT_FUNC {
                        // statInitFuncdef / statPushFuncdef / statGetFuncdef (analyze.c)
                        let stat4_on = host.stat4_opt_enabled();
                        out = mem_from_runtime(crate::analyze_c::call(&func.name, &self.a_mem[p2..p2 + argc], stat4_on).map_err(|e| vdbe_error_s(e, limit_length))?);
                    } else if func.user_data == crate::attach_c::ATTACH_FUNC {
                        // attachFunc: "zFile = sqlite3_value_text(argv[0]); zName =
                        // sqlite3_value_text(argv[1]); if( zFile==0 ) zFile = ""; ..."
                        let z_file = crate::attach_c::value_text(&self.a_mem[p2]).unwrap_or_default();
                        let z_name = crate::attach_c::value_text(&self.a_mem[p2 + 1]).unwrap_or_default();
                        host.attach(&z_file, &z_name).map_err(|e| vdbe_error_s(e, limit_length))?;
                        out = Mem::null();
                    } else if func.user_data == crate::attach_c::DETACH_FUNC {
                        // detachFunc: "const char *zName = (const char *)sqlite3_value_text(argv[0]);
                        // if( zName==0 ) zName = "";"
                        let z_name = crate::attach_c::value_text(&self.a_mem[p2]).unwrap_or_default();
                        host.detach(&z_name).map_err(|e| vdbe_error_s(e, limit_length))?;
                        out = Mem::null();
                    } else if crate::alter_c::is_alter_function(func) {
                        // renameColumnFunc, renameTableFunc, renameTableTest, dropColumnFunc,
                        // renameQuotefixFunc (alter.c)
                        out = host.alter_function(&func.name, &self.a_mem[p2..p2 + argc]).map_err(|e| vdbe_error_s(e, limit_length))?;
                    } else if let Some(callback) = &func.vtab_scalar {
                        let args: Vec<RuntimeValue> = self.a_mem[p2..p2 + argc]
                            .iter().map(Mem::to_runtime_value).collect();
                        out = mem_from_runtime(host.vtab_scalar_call(callback, &args).map_err(|e| vdbe_error_s(e, limit_length))?);
                    } else if func.func_flags & SQLITE_FUNC_NEEDCOLL != 0 {
                        let coll = self.func_coll_seq(pc);
                        let argv = &self.a_mem[p2..p2 + argc];
                        if func.name.eq_ignore_ascii_case("nullif") {
                            // nullifFunc
                            out = if argc == 2 && sqlite3_mem_compare_h(Some(&mut *host), &argv[0], &argv[1], coll.as_deref()) != 0 {
                                argv[0].clone()
                            } else {
                                Mem::null()
                            };
                        } else {
                            // minmaxFunc
                            let mask: i32 = if func.user_data == 0 { 0 } else { -1 };
                            let mut i_best = 0usize;
                            let mut null = argc == 0 || argv[0].flags & MEM_NULL != 0;
                            if !null {
                                for i in 1..argc {
                                    if argv[i].flags & MEM_NULL != 0 {
                                        null = true;
                                        break;
                                    }
                                    if (sqlite3_mem_compare_h(Some(&mut *host), &argv[i_best], &argv[i], coll.as_deref()) ^ mask) >= 0 {
                                        i_best = i;
                                    }
                                }
                            }
                            out = if null { Mem::null() } else { argv[i_best].clone() };
                        }
                    } else if func.func_flags & SQLITE_FUNC_BUILTIN != 0 && argc == 1 && func.name.eq_ignore_ascii_case("zeroblob") {
                        // zeroblobFunc: sqlite3_result_zeroblob64(context, n) — a MEM_Zero blob
                        let n = self.a_mem[p2].int_value().max(0);
                        if n > i64::from(limit_length) {
                            return Err(too_big());
                        }
                        let mut m = Mem::null();
                        m.set_zero_blob(n as i32);
                        out = m;
                    } else if func.func_flags & SQLITE_FUNC_BUILTIN != 0
                        && func.name.eq_ignore_ascii_case("like")
                        && let Some(res) = crate::func_c::eval_like_registers(
                            &self.a_mem[p2..p2 + argc],
                            host.like_pattern_limit(),
                            stmt_enc,
                            #[cfg(feature = "x-unicode")]
                            ((host.x_flags() & sqliters_types::xflags::XFLAG_UNICODE_LIKE) != 0),
                        )
                    {
                        let p3 = op.p3 as usize;
                        match res.map_err(|e| vdbe_error_s(e, limit_length))? {
                            Some(v) => self.a_mem[p3].set_int64(v),
                            None => self.a_mem[p3].set_null(),
                        }
                        pc += 1;
                        continue;
                    } else if func.func_flags & SQLITE_FUNC_BUILTIN != 0
                        && argc == 1
                        && func.name.eq_ignore_ascii_case("jsonb")
                        && {
                            #[cfg(feature = "x-json-strict-keys")]
                            {
                                (host.x_flags() & sqliters_types::xflags::XFLAG_JSON_STRICT_KEYS) == 0
                            }
                            #[cfg(not(feature = "x-json-strict-keys"))]
                            {
                                true
                            }
                        }
                        && (self.a_mem[p2].flags & MEM_STR) != 0
                        && (self.a_mem[p2].flags & MEM_ZERO) == 0
                        && self.a_mem[p2].enc == 1
                    {
                        let p3 = op.p3 as usize;
                        let blob = sqliters_types::json::eval_jsonb_text_direct(
                            &self.a_mem[p2].z,
                            limit_length.max(0) as usize,
                        )
                        .map_err(|e| vdbe_error_s(e, limit_length))?;
                        let dest = &mut self.a_mem[p3];
                        dest.z = blob;
                        dest.set_flags(MEM_BLOB);
                        dest.enc = stmt_enc as u8;
                        if dest.too_big(limit_length) {
                            return Err(too_big());
                        }
                        dest.account();
                        crate::functions::note_max_blobsize(dest);
                        pc += 1;
                        continue;
                    } else if func.func_flags & SQLITE_FUNC_BUILTIN != 0
                        && argc == 2
                        && {
                            #[cfg(feature = "x-json-strict-keys")]
                            {
                                (host.x_flags() & sqliters_types::xflags::XFLAG_JSON_STRICT_KEYS) == 0
                            }
                            #[cfg(not(feature = "x-json-strict-keys"))]
                            {
                                true
                            }
                        }
                        && (func.name == "->>"
                            || func.name == "->"
                            || func.name.eq_ignore_ascii_case("json_extract")
                            || func.name.eq_ignore_ascii_case("jsonb_extract"))
                        && (self.a_mem[p2].flags & MEM_BLOB) != 0
                        && (self.a_mem[p2].flags & MEM_ZERO) == 0
                        && (self.a_mem[p2 + 1].flags & MEM_STR) != 0
                        && (self.a_mem[p2 + 1].flags & MEM_ZERO) == 0
                        && self.a_mem[p2 + 1].enc == 1
                        && let Some(res) = sqliters_types::json::eval_jsonb_extract_direct(
                            &self.a_mem[p2].z,
                            &self.a_mem[p2 + 1].z,
                            &func.name,
                            limit_length.max(0) as usize,
                        )
                    {
                        let p3 = op.p3 as usize;
                        let val = res.map_err(|e| vdbe_error_s(e, limit_length))?;
                        let encoding = stmt_enc as u8;
                        match val {
                            sqliters_types::json::DirectJsonResult::Null => {
                                self.a_mem[p3].set_null();
                            }
                            sqliters_types::json::DirectJsonResult::Int(v) => {
                                self.a_mem[p3].set_int64(v);
                            }
                            sqliters_types::json::DirectJsonResult::Real(r) => {
                                self.a_mem[p3].set_double(r);
                            }
                            sqliters_types::json::DirectJsonResult::TextRange(start, end, sub) => {
                                if p3 != p2 {
                                    let mut tmp = std::mem::take(&mut self.a_mem[p3].z);
                                    tmp.clear();
                                    tmp.extend_from_slice(&self.a_mem[p2].z[start..end]);
                                    let dest = &mut self.a_mem[p3];
                                    dest.z = tmp;
                                    dest.set_flags(MEM_STR | MEM_TERM);
                                    dest.enc = 1;
                                } else {
                                    let dest = &mut self.a_mem[p3];
                                    dest.z.copy_within(start..end, 0);
                                    dest.z.truncate(end - start);
                                    dest.set_flags(MEM_STR | MEM_TERM);
                                    dest.enc = 1;
                                }
                                let dest = &mut self.a_mem[p3];
                                if sub != 0 {
                                    dest.e_subtype = sub;
                                    dest.flags |= MEM_SUBTYPE;
                                }
                                if dest.enc != encoding {
                                    dest.change_encoding(encoding);
                                }
                                if dest.too_big(limit_length) {
                                    return Err(too_big());
                                }
                                dest.account();
                                crate::functions::note_max_blobsize(dest);
                            }
                            sqliters_types::json::DirectJsonResult::TextOwned(bytes, sub) => {
                                let dest = &mut self.a_mem[p3];
                                dest.z = bytes;
                                dest.set_flags(MEM_STR | MEM_TERM);
                                dest.enc = 1;
                                if sub != 0 {
                                    dest.e_subtype = sub;
                                    dest.flags |= MEM_SUBTYPE;
                                }
                                if dest.enc != encoding {
                                    dest.change_encoding(encoding);
                                }
                                if dest.too_big(limit_length) {
                                    return Err(too_big());
                                }
                                dest.account();
                                crate::functions::note_max_blobsize(dest);
                            }
                            sqliters_types::json::DirectJsonResult::BlobRange(start, end) => {
                                if p3 != p2 {
                                    let mut tmp = std::mem::take(&mut self.a_mem[p3].z);
                                    tmp.clear();
                                    tmp.extend_from_slice(&self.a_mem[p2].z[start..end]);
                                    let dest = &mut self.a_mem[p3];
                                    dest.z = tmp;
                                    dest.set_flags(MEM_BLOB);
                                    dest.enc = encoding;
                                } else {
                                    let dest = &mut self.a_mem[p3];
                                    dest.z.copy_within(start..end, 0);
                                    dest.z.truncate(end - start);
                                    dest.set_flags(MEM_BLOB);
                                    dest.enc = encoding;
                                }
                                let dest = &mut self.a_mem[p3];
                                if dest.too_big(limit_length) {
                                    return Err(too_big());
                                }
                                dest.account();
                                crate::functions::note_max_blobsize(dest);
                            }
                        }
                        pc += 1;
                        continue;
                    } else if func.func_flags & SQLITE_FUNC_BUILTIN != 0
                        && let Some(value) = crate::func_c::eval_text_register(
                            &func.name, &self.a_mem[p2..p2 + argc], stmt_enc, limit_length,
                        )
                    {
                        out = value.map_err(|e| vdbe_error_s(e, limit_length))?;
                    } else {
                        let args: Vec<RuntimeValue> = self.a_mem[p2..p2 + argc].iter().map(Mem::to_runtime_value).collect();
                        // C keeps every cursor in BtShared.pCursor, so a statement the function
                        // runs (tryeval(), a nested write) saves this statement's cursors
                        // (saveAllCursors) and OP_Column then sees sqlite3BtreeCursorHasMoved().
                        self.park_cursors(host);
                        let rv = host.call_function_with_auxiliary_data(
                            func,
                            &args,
                            (op.opcode == OP_PureFunc).then_some(op.p5),
                            &mut self.function_aux_data.for_call(pc, op.p1 as u32),
                        );
                        self.unpark_cursors(host);
                        out = mem_from_runtime(rv.map_err(|e| vdbe_error_s(e, limit_length))?);
                    }
                    // vdbeapi.c:sqlite3_result_text/value stores text in pCtx->enc; OP_Function:
                    // "if( pOut->flags & (MEM_Str|MEM_Blob) ) sqlite3VdbeChangeEncoding(pOut,
                    // encoding)" (a blob only takes the encoding)
                    let encoding = stmt_enc;
                    if out.flags & (MEM_STR | MEM_BLOB) == MEM_BLOB {
                        out.enc = encoding as u8;
                    }
                    if out.flags & MEM_STR != 0 && out.enc != encoding as u8 {
                        // vdbe.c OP_Function: `sqlite3VdbeChangeEncoding(pOut, encoding)`
                        // preserves lone UTF-16 surrogates via `utf.c` (`tkt-3fe897352e`).
                        out.change_encoding(encoding as u8);
                    }
                    if out.too_big(limit_length) {
                        return Err(too_big());
                    }
                    self.a_mem[op.p3 as usize] = out;
                    // the result buffer (`sqlite3VdbeMemGrow()` / `contextMalloc()`)
                    self.a_mem[op.p3 as usize].account();
                    crate::functions::note_max_blobsize(&self.a_mem[op.p3 as usize]);
                }

                OP_ClrSubtype => {
                    let mem = &mut self.a_mem[op.p1 as usize];
                    mem.clear_pointer();
                    mem.flags &= !MEM_SUBTYPE;
                }

                OP_GetSubtype => {
                    let m = &self.a_mem[op.p1 as usize];
                    if m.flags & MEM_SUBTYPE != 0 {
                        let v = i64::from(m.e_subtype);
                        self.a_mem[op.p2 as usize].set_int64(v);
                    } else {
                        self.a_mem[op.p2 as usize].set_null();
                    }
                }

                OP_SetSubtype => {
                    let (null, v) = {
                        let m = &self.a_mem[op.p1 as usize];
                        (m.flags & MEM_NULL != 0, (m.i & 0xff) as u8)
                    };
                    let out = &mut self.a_mem[op.p2 as usize];
                    if null {
                        out.clear_pointer();
                        out.flags &= !MEM_SUBTYPE;
                    } else {
                        if v != b'p' {
                            out.clear_pointer();
                        }
                        out.flags |= MEM_SUBTYPE;
                        out.e_subtype = v;
                    }
                }

                OP_FilterAdd => {
                    let mut h = filter_hash(&self.a_mem, op);
                    let m = &mut self.a_mem[op.p1 as usize];
                    let n = m.z.len() as u64;
                    debug_assert!(n <= 10_000_000); // vdbe.c:9287/9325 (trunk f287777): Bloom filters never exceed 10MB
                    if n > 0 {
                        h %= n * 8;
                        m.z[(h / 8) as usize] |= 1 << (h & 7);
                    }
                }

                OP_Filter => {
                    let mut h = filter_hash(&self.a_mem, op);
                    let m = &self.a_mem[op.p1 as usize];
                    let n = m.z.len() as u64;
                    debug_assert!(n <= 10_000_000); // vdbe.c:9287/9325 (trunk f287777): Bloom filters never exceed 10MB
                    if n > 0 {
                        h %= n * 8;
                        if m.z[(h / 8) as usize] & (1 << (h & 7)) == 0 {
                            self.a_counter[SQLITE_STMTSTATUS_FILTER_HIT] += 1;
                            jump!(op.p2);
                        }
                        self.a_counter[SQLITE_STMTSTATUS_FILTER_MISS] += 1;
                    }
                }

                OP_Trace | OP_Init => {
                    // (the main program's OP_Init trace is made when the statement starts)
                    if op.opcode == OP_Trace || !self.frames.is_empty() {
                        let text = match &op.p4 {
                            P4::Dynamic(z) => {
                                let prefix = z.split_once(|&b| b == 0).map_or(z.as_slice(), |(h, _)| h);
                                Some(String::from_utf8_lossy(prefix).into_owned())
                            }
                            P4::Static(z) => Some((*z).to_owned()),
                            _ => None,
                        };
                        host.trace_subprogram(text.as_deref())?;
                    }
                    if op.opcode == OP_Init {
                        if self.frames.is_empty() {
                            // vdbe.c:9436-9451 (trunk 0fe0bc3): check SQLITE_LIMIT_RECURSION once
                            // when the statement starts.
                            host.check_recursion_init()?;
                            self.init_p1 += 1;
                        } else {
                            // (the OP_Init of a sub-program counts in its own aOp[0].p1, which
                            // only the OP_Once of the main program read)
                            #[cfg(sqliters_dtrace)]
                            {
                                if sqliters_types::dtrace_enabled() {
                                    eprintln!("TR|vm|sql|{}", self.tr_sql);
                                }
                            }
                        }
                        self.a_counter[SQLITE_STMTSTATUS_RUN] += 1;
                        jump!(op.p2);
                    }
                }

                OP_Program => {
                    let P4::SubProgram(sp0) = &op.p4 else {
                        return Err(internal("OP_Program without a sub-program"));
                    };
                    let sp = if sp0.is_stub() {
                        match prog.p_program.get(sp0.n_csr as usize) {
                            Some(s) => Arc::clone(s),
                            None => return Err(internal("sub-program stub without a sub-program")),
                        }
                    } else {
                        Arc::clone(sp0)
                    };
                    // P5: recursive invocation of the trigger is disabled
                    if op.p5 != 0 && self.frames.iter().any(|f| f.token == sp.token) {
                        pc += 1;
                        continue;
                    }
                    if self.frames.len() >= host.trigger_depth_limit() {
                        return Err(SqliteError::new(ErrorCode::Error, "triggers nested too deep"));
                    }
                    #[cfg(sqliters_dtrace)]
                    {
                        // (C prints OP_Program against the sub-program's aOp: out of range, unless
                        // the sub-program calls itself)
                        if !hold_sub.as_ref().is_some_and(|h| Arc::ptr_eq(h, &sp)) {
                            tr_prev = None;
                        }
                    }
                    self.push_frame(host, sp, pc, op)?;
                    // "pOp = &aOp[-1]; goto check_for_interrupt;"
                    pc = 0;
                    check_int!();
                    continue 'frames;
                }

                OP_Param => {
                    let Some(f) = self.frames.last() else {
                        return Err(internal("OP_Param outside a frame"));
                    };
                    // pFrame->aMem[pOp->p1 + pFrame->aOp[pFrame->pc].p1]
                    let v = f.a_mem[(op.p1 + f.prog_p1) as usize].clone();
                    self.a_mem[op.p2 as usize] = v;
                }

                OP_CursorLock => {
                    // sqlite3BtreeCursorPin(pC->uc.pCursor)
                    csr!(op.p1).cur.cur_flags |= sqliters_btree::btcursor::BTCF_PINNED;
                }

                OP_CursorUnlock => {
                    csr!(op.p1).cur.cur_flags &= !sqliters_btree::btcursor::BTCF_PINNED;
                }

                OP_FkCounter => {
                    #[cfg(feature = "x-detailed-fk-errors")]
                    let (origin, detail) = match &op.p4 {
                        P4::FkCounterTable { db, root, detail } => (Some((*db, *root)), detail.as_deref()),
                        _ => (None, None),
                    };
                    #[cfg(not(feature = "x-detailed-fk-errors"))]
                    let origin = match &op.p4 {
                        P4::FkCounterTable { db, root } => Some((*db, *root)),
                        _ => None,
                    };
                    if op.p1 != 0 {
                        host.add_deferred_cons_for_table(false, i64::from(op.p2), origin);
                        #[cfg(feature = "x-detailed-fk-errors")]
                        if op.p2 > 0 && detail.is_some() {
                            host.note_deferred_fk_detail(detail);
                        }
                    } else if host.defer_fks() {
                        host.add_deferred_cons_for_table(true, i64::from(op.p2), origin);
                        #[cfg(feature = "x-detailed-fk-errors")]
                        if op.p2 > 0 && detail.is_some() {
                            host.note_deferred_fk_detail(detail);
                        }
                    } else {
                        self.n_fk_constraint += i64::from(op.p2);
                        #[cfg(feature = "x-detailed-fk-errors")]
                        if op.p2 > 0 && detail.is_some() {
                            self.last_fk_detail = detail.map(str::to_owned);
                        }
                    }
                }

                OP_FkIfZero => {
                    let (n_def, n_def_imm) = host.deferred_cons();
                    if op.p1 != 0 {
                        if n_def == 0 && n_def_imm == 0 {
                            jump!(op.p2);
                        }
                    } else if self.n_fk_constraint == 0 && n_def_imm == 0 {
                        jump!(op.p2);
                    }
                }

                OP_FkCheck => {
                    // sqlite3VdbeCheckFkImmediate
                    if self.n_fk_constraint != 0 {
                        return Err(fk_error());
                    }
                }

                OP_TableLock => {
                    // vdbe.c:8592-8609
                    let is_write_lock = op.p3 != 0;
                    if is_write_lock || !host.read_uncommitted() {
                        if let Err(mut e) = host.table_lock(op.p1 as usize, op.p2, is_write_lock) {
                            if e.code == ErrorCode::Locked {
                                let z = p4_text(&op.p4).map(|z| String::from_utf8_lossy(z).into_owned()).unwrap_or_default();
                                e.message = format!("database table is locked: {z}");
                            }
                            return Err(e);
                        }
                    }
                }

                OP_CursorHint => {
                    #[cfg(feature = "cursor-hints")]
                    {
                        // vdbe.c:9543-9561: OP_CursorHint P1 * P3 P4 *
                        let ci = op.p1 as usize;
                        let tbl_ci = op.p3 as usize;
                        let has_tbl = matches!(op.p4, P4::NotUsed)
                            && self.ap_csr.get(tbl_ci).and_then(|c| c.as_ref()).is_some();
                        if let Some(pc_) = self.ap_csr.get_mut(ci).and_then(|c| c.as_mut()) {
                            match &op.p4 {
                                P4::Expr(expr) => {
                                    // btree.c:1006-1020 + vdbeaux.c:5835
                                    #[cfg(debug_assertions)]
                                    check_cursor_hint_expr(expr, self.a_mem.len());
                                    let _ = expr;
                                }
                                P4::NotUsed if has_tbl => {
                                    debug_assert!(
                                        pc_.cursor_hint_tbl_csr.is_none()
                                            || pc_.cursor_hint_tbl_csr == Some(tbl_ci)
                                    );
                                    pc_.cursor_hint_tbl_csr = Some(tbl_ci);
                                }
                                _ => {}
                            }
                        }
                    }
                }

                OP_Explain | OP_Noop | OP_ReleaseReg | OP_Abortable => {}

                _ => {
                    return Err(internal(&format!("opcode {} is not ported", sqlite3_opcode_name(op.opcode))));
                }
            }
            pc += 1;
        }
        }
    }

    /// The `RowSet` of register `reg` (`sqlite3VdbeMemSetRowSet` when the register does not
    /// hold one).
    fn rowset_of(&mut self, reg: usize) -> &mut RowSet {
        if self.a_rowset.len() <= reg {
            self.a_rowset.resize_with(reg + 1, || None);
        }
        if self.a_mem[reg].flags & MEM_BLOB == 0 || self.a_rowset[reg].is_none() {
            self.a_rowset[reg] = Some(Box::new(RowSet::new()));
            self.a_mem[reg].z.clear();
            self.a_mem[reg].set_flags(MEM_BLOB);
        }
        self.a_rowset[reg].get_or_insert_with(|| Box::new(RowSet::new()))
    }

    /// `sqlite3VdbeMemMove` for what a register holds outside its `Mem` (an aggregate
    /// context, a `RowSet`).
    fn move_side(&mut self, from: usize, to: usize) {
        let n = from.max(to) + 1;
        if self.a_agg.len() < n {
            self.a_agg.resize_with(n, || None);
        }
        if self.a_rowset.len() < n {
            self.a_rowset.resize_with(n, || None);
        }
        self.a_agg[to] = self.a_agg[from].take();
        self.a_rowset[to] = self.a_rowset[from].take();
    }

    /// A fresh accumulator for the aggregate function of the instruction at `i_op`.
    fn agg_new<H: VdbeHost>(&mut self, host: &mut H, func: &Arc<FuncDef>, argc: usize, i_op: usize) -> Result<AggCtx> {
        if let Some(f) = WinFn::of(func) {
            return Ok(AggCtx::Win(Box::new(WinCtx::new(f))));
        }
        if func.func_flags & SQLITE_FUNC_BUILTIN != 0 {
            if argc <= 1 && func.name.eq_ignore_ascii_case("count") {
                return Ok(AggCtx::Count { cnt: 0, star: argc == 0 });
            }
            if argc == 1 {
                if func.name.eq_ignore_ascii_case("sum") {
                    return Ok(AggCtx::Sum { ctx: crate::functions::SumCtx::default(), cnt: 0, kind: SumAggKind::Sum });
                }
                if func.name.eq_ignore_ascii_case("total") {
                    return Ok(AggCtx::Sum { ctx: crate::functions::SumCtx::default(), cnt: 0, kind: SumAggKind::Total });
                }
                if func.name.eq_ignore_ascii_case("avg") {
                    return Ok(AggCtx::Sum { ctx: crate::functions::SumCtx::default(), cnt: 0, kind: SumAggKind::Avg });
                }
            }
        }
        if func.func_flags & SQLITE_FUNC_NEEDCOLL != 0 {
            // min() / max(): sqlite3GetFuncCollSeq
            let coll = self.func_coll_seq(i_op);
            return Ok(AggCtx::MinMax { best: None, is_max: func.user_data != 0, coll });
        }
        Ok(AggCtx::Host(Some(host.agg_open(func, argc)?)))
    }

    /// Opcode trace (`--cfg sqliters_dtrace`, `DTRACE` set): the instruction at `pc` has run;
    /// prints its address, name and a digest of the registers its operands name — the same
    /// line the instrumented C build prints (`patch_m1.py`: `trVmOp`).
    #[cfg(sqliters_dtrace)]
    fn trace_op(&self, pc: usize) {
        let Some(op) = self.cur_ops().get(pc) else {
            return;
        };
        // C rewrites these opcodes when they first run
        let opcode = match op.opcode {
            OP_String8 => OP_String,
            OP_AggStep | OP_AggInverse => OP_AggStep1,
            o => o,
        };
        let prop = OPCODE_PROPERTY[opcode as usize];
        let mut w = String::new();
        // p->nMem - p->nCursor (a frame: nChildMem - nChildCsr)
        let n_reg = match &self.cur_sub {
            Some(s) => s.n_mem + i32::from(s.n_csr == 0),
            None => self.prog.n_mem - self.prog.n_cursor,
        };
        let reg = |i: i32| -> String {
            if i > 0 && i <= n_reg && self.tr_undef {
                "U".to_owned()
            } else if i > 0 && i <= n_reg {
                let m = &self.a_mem[i as usize];
                if m.flags & MEM_BLOB != 0 && self.a_rowset.get(i as usize).is_some_and(Option::is_some) {
                    return "U".to_owned();
                }
                mem_digest(m)
            } else {
                "-".to_owned()
            }
        };
        if prop & OPFLG_IN1 != 0 {
            w.push_str(&format!(" 1={}", reg(op.p1)));
        }
        if prop & (OPFLG_IN2 | OPFLG_OUT2) != 0 {
            w.push_str(&format!(" 2={}", reg(op.p2)));
        }
        if prop & (OPFLG_IN3 | OPFLG_OUT3) != 0 {
            w.push_str(&format!(" 3={}", reg(op.p3)));
        }
        if op.opcode == OP_ResultRow {
            for i in 0..op.p2 {
                w.push_str(&format!(" r={}", reg(op.p1 + i)));
            }
        }
        match op.opcode {
            OP_Column => {
                if op.p5 & OPFLAG_BYTELENARG == 0 {
                    w.push_str(&format!(" x={}", reg(op.p3)));
                }
            }
            OP_Function | OP_PureFunc | OP_MakeRecord | OP_AggValue => w.push_str(&format!(" x={}", reg(op.p3))),
            OP_AggFinal => w.push_str(&format!(" x={}", reg(op.p1))),
            _ => {}
        }
        eprintln!("TR|vm|op|pc={} op={}{}", pc, sqlite3_opcode_name(opcode), w);
    }

    /// Opcode trace: the statement text (C prints `p->zSql` at `OP_Init`).
    pub fn trace_sql(&mut self, sql: &str) {
        #[cfg(sqliters_dtrace)]
        {
            if sqliters_types::dtrace_enabled() {
                let z: String = sql.chars().take(300).map(|c| if c == '\n' { ' ' } else { c }).collect();
                eprintln!("TR|vm|sql|{z}");
                self.tr_sql = z;
            }
        }
        let _ = sql;
    }
}

/// The text of a `P4_STATIC` / `P4_DYNAMIC` operand.
#[inline]
fn p4_text(p4: &P4) -> Option<&[u8]> {
    match p4 {
        P4::Static(s) => Some(s.as_bytes()),
        P4::Dynamic(v) => Some(v),
        _ => None,
    }
}

/// Transfers a callback result's external owner to the destination register.
fn mem_from_runtime(mut rv: RuntimeValue) -> Mem {
    let mut mem = Mem::null();
    if let Some(owner) = rv.take_owned_text() {
        mem.set_str(owner.bytes());
        mem.enc = owner.encoding() as u8;
        mem.flags |= MEM_TERM;
        if rv.has_subtype() {
            mem.e_subtype = rv.subtype;
            mem.flags |= MEM_SUBTYPE;
        }
        if rv.is_from_bind() {
            mem.flags |= MEM_FROM_BIND;
        }
        mem.owned_text = Some(owner);
    } else {
        mem.set_from_runtime_value(&rv);
    }
    mem
}

/// The key order of an ephemeral index as the b-tree layer's index insert takes it: C compares
/// `nKeyField + 1` fields (`sqlite3VdbeAllocUnpackedRecord`), the fields past `nKeyField` in
/// binary ascending order. A NULL sorts last when exactly one of DESC / BIGNULL is set.
fn fallible_sort_collation(
    collation: Arc<CollRt>,
    failure: &SortCallbackError,
) -> Result<CollRt> {
    collation.with_fallible_cmp(failure)
        .ok_or_else(|| internal("sort without its registered collation"))
}

fn key_sort_orders(k: &KeyInfoRt) -> Vec<KeySortOrder> {
    let n = (usize::from(k.n_key_field) + 1).min(usize::from(k.n_all_field).max(1));
    (0..n)
        .map(|i| {
            let sf = k.a_sort_flags.get(i).copied().unwrap_or(0);
            let desc = sf & KEYINFO_ORDER_DESC != 0;
            let nulls_last = desc != (sf & KEYINFO_ORDER_BIGNULL != 0);
            match k.a_coll.get(i).and_then(|c| c.as_ref()) {
                Some(c) => c.key_sort_order(desc, nulls_last),
                None => KeySortOrder { desc, nulls_last, ..KeySortOrder::default() },
            }
        })
        .collect()
}

/// `sqlite3VdbeError(p, "%s", sqlite3_value_text(pOut))` of a function that set an error
/// (vdbe.c:8254 OP_AggStep1, 8318 OP_AggFinal/OP_AggValue, 9209 OP_Function): the message passes through
/// `sqlite3VMPrintf` under `aLimit[SQLITE_LIMIT_LENGTH]`; TOOBIG leaves it NULL, so the error text is
/// `sqlite3ErrStr(rc)`. Below `SQLITE_PRINT_BUF_SIZE` (zBase) the accumulator never enlarges.
fn vdbe_error_s(mut e: SqliteError, limit_length: i32) -> SqliteError {
    if e.message.len() >= crate::printf::SQLITE_PRINT_BUF_SIZE {
        e.message = crate::printf::db_message(b"%s", &[Value::RawText(e.message.as_bytes().to_vec())], limit_length, e.code);
    }
    e
}

/// The primary result code as the core's `ErrorCode`.
fn error_code_of(code: u8) -> ErrorCode {
    match code {
        1 => ErrorCode::Error,
        2 => ErrorCode::Internal,
        3 => ErrorCode::Perm,
        4 => ErrorCode::Abort,
        5 => ErrorCode::Busy,
        6 => ErrorCode::Locked,
        7 => ErrorCode::NoMem,
        8 => ErrorCode::ReadOnly,
        9 => ErrorCode::Interrupt,
        10 => ErrorCode::IoErr,
        11 => ErrorCode::Corrupt,
        12 => ErrorCode::NotFound,
        13 => ErrorCode::Full,
        14 => ErrorCode::CantOpen,
        15 => ErrorCode::Protocol,
        17 => ErrorCode::Schema,
        18 => ErrorCode::TooBig,
        19 => ErrorCode::Constraint,
        20 => ErrorCode::Mismatch,
        21 => ErrorCode::Misuse,
        _ => ErrorCode::Error,
    }
}

/// `sqlite3CursorRangeHintExprCheck` (`sqlite/src/vdbeaux.c:5835-5841`): verify every
/// `TK_REGISTER` node in an `OP_CursorHint` `P4_EXPR` tree refers to an in-bounds register.
#[cfg(all(feature = "cursor-hints", debug_assertions))]
fn check_cursor_hint_expr(expr: &crate::vdbeaux::CursorHintExpr, n_mem: usize) {
    use crate::vdbeaux::CursorHintExpr;
    match expr {
        CursorHintExpr::Register(r) => {
            debug_assert!(*r > 0 && (*r as usize) < n_mem, "CursorHint register r[{r}] out of bounds");
        }
        CursorHintExpr::Unary { left, .. } => check_cursor_hint_expr(left, n_mem),
        CursorHintExpr::Binary { left, right, .. } => {
            check_cursor_hint_expr(left, n_mem);
            check_cursor_hint_expr(right, n_mem);
        }
        _ => {}
    }
}
