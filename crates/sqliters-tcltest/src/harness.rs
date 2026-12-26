//! SQLite `testfixture` + `tester.tcl` host environment bound to `sqliters_core::Connection`
//! and real owned `sqliters_core::Statement` handles.
#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU64, Ordering};

use sqliters_core::{
    AuthorizerResult, AutoVacuumPagesCallback, Backup, BackupStepResult, Blob, CloseError, Connection,
    ConnectionOpenOptions, FunctionFlags, PrepareMode, Row, RowMutationOp, RuntimeValue, SchemaInstanceId, ScopedScalarSql, Statement,
    StepResult, WalCheckpointMode, WindowAggregateInstance,
};
use sqliters_pager::{PAGER_STAT_HIT, PAGER_STAT_MISS, PAGER_STAT_SPILL, PAGER_STAT_WRITE};
use sqliters_types::{DatabaseId, ErrorCode, LockGeometry, SqliteError, TextEncoding, Value, extended, format_sqlite_real};
use sqliters_vdbe::vdbe::{SQLITE_STMTSTATUS_SORT, SQLITE_STMTSTATUS_VM_STEP};
use sqliters_vdbe::vdbemem::{MEM_BLOB, MEM_STR, Mem};
use sqliters_vfs::{
    LockLevel, MemoryVfs, OpenFlags, OsVfs, SHM_CHUNK_SIZE, ShmLockKind, ShmOpenOptions,
    SyncFlags, UNIX_EPOCH_JD_MS, Vfs, VfsFile, WalShm,
};
use sqliters_vfs::shm::WalShmEvent;

use crate::expr::{eval_expr, parse_tcl_bool, parse_tcl_float, parse_tcl_int, parse_tcl_int128};
use crate::interp::{Rep, ScopedTclCommand, TclControl, TclInterp, TclResult, TclScalar};
use crate::list::{format_list, fpnum_compare, md5_hex, parse_list};
use crate::regex::{Regex, glob_match};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);
const DEFAULT_EVAL_CACHE_LIMIT: usize = 10;
const MAX_EVAL_CACHE_LIMIT: usize = 100;

/// Default `testfixture` page size (`SQLITE_DEFAULT_PAGE_SIZE=1024` in `sqlite/main.mk`).
pub const TESTFIXTURE_DEFAULT_PAGE_SIZE: u32 = 1024;

#[derive(Debug, Clone)]
pub struct SubtestFailure {
    pub name: String,
    pub expected: String,
    pub actual: String,
}

#[derive(Debug, Clone, Default)]
pub struct TestFileReport {
    pub file_name: String,
    pub passed: usize,
    pub failed: Vec<SubtestFailure>,
    pub script_error: Option<String>,
    pub finished: bool,
    pub skipped_zero_subtests: bool,
    pub unknown_capabilities: Vec<String>,
}

impl TestFileReport {
    pub fn is_ok(&self) -> bool {
        self.failed.is_empty() && self.script_error.is_none() && self.passed > 0
    }

    pub fn total_cases(&self) -> usize {
        self.passed + self.failed.len()
    }
}

pub struct TempTestDir {
    pub path: PathBuf,
}

impl TempTestDir {
    pub fn new(prefix: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        // Avoid '_' or '%' in the working directory path so LIKE/GLOB path tests (e.g.
        // vtabH.test:237 `![string match {*[_%]*} $pwd]`) do not skip subtests.
        let safe_prefix = prefix.replace(['_', '%'], "-");
        let dir = std::env::temp_dir().join(format!("sqliters-tcl-{safe_prefix}-{pid}-{id}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        Self { path: dir }
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Stable identity for an open database registration in [`SqliteTestHost`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DbId(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostCmdTarget {
    Builtin(&'static str),
    Db(DbId),
    Backup(u64),
    /// The unlock command test_superlock.c's sqlite3demo_superlock creates.
    Superlock(u64),
    /// An object command of test_intck.c's sqlite3_intck.
    Intck(u64),
    /// An object command (`sqlite3expertN`) of ext/expert/test_expert.c's sqlite3_expert_new.
    Expert(u64),
    /// An object command (`sqlite_recoverN`) of test_recover.c's sqlite3_recover_init[_sql].
    Recover(u64),
    /// A session object command (`sqlite3session CMD DB DBNAME`, test_session.c).
    Session(u64),
    /// A changeset iterator command (`csiterN`, test_session.c).
    SessionIter(u64),
    /// A rebaser object command (`sqlite3rebaser_create NAME`, test_session.c).
    Rebaser(u64),
    /// A changegroup object command (`sqlite3changegroup CMD`, test_session.c).
    Changegroup(u64),
    /// An RBU handle object command (`sqlite3rbu CMD ...`, ext/rbu/test_rbu.c).
    #[cfg(feature = "rbu")]
    Rbu(u64),
}

#[derive(Default, Clone)]
struct DbCallbackMeta {
    busy: String,
    auth: String,
    disable_auth: usize,
    progress: String,
    update_hook: String,
    preupdate_hook: String,
    commit_hook: String,
    rollback_hook: String,
    trace: String,
    trace_v2: String,
    profile: String,
    wal_hook: String,
    matchinfo_allocation: Option<Arc<crate::fts5_fixture::MatchinfoAllocationFault>>,
}

struct TclIncrblobChannel {
    blob: Blob,
    owner_db_id: DbId,
    pos: usize,
    eof: bool,
    /// Bytes the channel layer has fetched from the blob beyond `pos` (Tcl reads whole
    /// buffers through `incrblobInput()`); dropped by a seek or a write.
    rbuf: Vec<u8>,
    /// Bytes `puts` has put in the channel's output buffer: Tcl hands them to
    /// `incrblobOutput()` (tclsqlite.c) only at flush/seek/read/close; they start at
    /// `wstart`.
    wbuf: Vec<u8>,
    wstart: usize,
    /// `fconfigure -buffering`: 0 full (the default), 1 line, 2 none.
    buffering: u8,
    /// Created with TCL_WRITABLE (DB_INCRBLOB without -readonly)
    writable: bool,
}

struct TclBackupHandle {
    backup: Option<Backup>,
    dest_conn: Arc<Connection>,
    src_conn: Arc<Connection>,
    dest_db_id: DbId,
}

thread_local! {
    static INTERP_STACK: RefCell<Vec<TclInterp<'static>>> = const { RefCell::new(Vec::new()) };
    static FUNCTION_DESTRUCTOR_RESULTS: RefCell<Vec<Option<TclScalar>>> = const { RefCell::new(Vec::new()) };
}

pub(crate) struct EnterInterpScopeGuard<'a, 'scope> {
    slot: &'a mut TclInterp<'scope>,
}

pub(crate) fn enter_interp_scope<'a, 'scope>(interp: &'a mut TclInterp<'scope>) -> EnterInterpScopeGuard<'a, 'scope> {
    let mut real = TclInterp::new_dummy();
    interp.swap_state(&mut real);
    INTERP_STACK.with(|stack| stack.borrow_mut().push(real));
    EnterInterpScopeGuard { slot: interp }
}

impl Drop for EnterInterpScopeGuard<'_, '_> {
    fn drop(&mut self) {
        if let Some(mut real) = INTERP_STACK.with(|stack| stack.borrow_mut().pop()) {
            self.slot.swap_state(&mut real);
        }
    }
}

struct CheckoutInterpGuard {
    interp: Option<TclInterp<'static>>,
}

impl Drop for CheckoutInterpGuard {
    fn drop(&mut self) {
        if let Some(interp) = self.interp.take() {
            INTERP_STACK.with(|stack| stack.borrow_mut().push(interp));
        }
    }
}

pub(crate) fn with_active_interp<R, F: FnOnce(&mut TclInterp<'static>) -> R>(f: F) -> Option<R> {
    let popped = INTERP_STACK.with(|stack| stack.borrow_mut().pop())?;
    let mut guard = CheckoutInterpGuard {
        interp: Some(popped),
    };
    let res = f(guard.interp.as_mut().unwrap());
    Some(res)
}

pub(crate) fn eval_global_in_active_interp(script: &str) -> Option<(TclResult<String>, bool)> {
    with_active_interp(|interp| {
        let saved_frame = interp.frame_idx_internal();
        interp.set_frame_idx_internal(0);
        interp.last_result_is_bytearray = false;
        let res = interp.eval(script);
        let is_bytearray = interp.last_result_is_bytearray;
        interp.set_frame_idx_internal(saved_frame);
        (res, is_bytearray)
    })
}

struct FunctionDestructorResultScope(usize);

impl Drop for FunctionDestructorResultScope {
    fn drop(&mut self) {
        FUNCTION_DESTRUCTOR_RESULTS.with(|stack| stack.borrow_mut().truncate(self.0));
    }
}

fn with_function_destructor_result(command: impl FnOnce() -> TclResult<String>) -> TclResult<String> {
    let scope = FUNCTION_DESTRUCTOR_RESULTS.with(|stack| {
        let mut stack = stack.borrow_mut();
        let depth = stack.len();
        stack.push(None);
        FunctionDestructorResultScope(depth)
    });
    let result = command()?;
    let destructor_result = FUNCTION_DESTRUCTOR_RESULTS.with(|stack| stack.borrow_mut()[scope.0].take());
    match destructor_result {
        Some(result) => {
            let _ = with_active_interp(|interp| interp.last_result_is_bytearray = result.bytearray);
            Ok(result.text)
        }
        None => Ok(result),
    }
}

struct DbHandle {
    conn: Arc<Connection>,
    eval_statements: VecDeque<Statement>,
    eval_cache_limit: usize,
    last_sort: u32,
    last_step: u32,
    last_autoindex: u32,
    last_vmstep: u64,
    nullvalue: String,
    extended_result_codes: bool,
    last_errcode: i32,
    last_extended_errcode: i32,
    // The saved pErr message is independent of the latest return status.
    last_errmsg: Option<String>,
    cmd_registered: bool,
    eval_refs: usize,
    tx_depth: usize,
    cb_meta: Rc<RefCell<DbCallbackMeta>>,
}

enum DbSlot {
    Present(DbHandle),
    Closing {
        nullvalue: String,
        eval_cache_limit: usize,
        last_sort: u32,
        last_step: u32,
        last_autoindex: u32,
        last_vmstep: u64,
        extended_result_codes: bool,
        cmd_registered: bool,
        eval_refs: usize,
        tx_depth: usize,
        cb_meta: Rc<RefCell<DbCallbackMeta>>,
        /// sqlite3_interrupt() on the pointer works while the connection closes (a write
        /// callback of the closing checkpoint, interrupt2-3.1.1).
        interrupt: sqliters_core::InterruptHandle,
    },
}

struct PreparedStmtRecord {
    stmt: Statement,
    owner_db_id: DbId,
    current_row: Option<Row>,
    column_names: Vec<String>,
}

enum StmtSlot {
    Present(Box<PreparedStmtRecord>),
    CheckedOut { column_names: Vec<String> },
}

const DEFAULT_HOST_BUILTINS: &[(&str, &str)] = &[
    ("sqlite3", "sqlite3"),
    // (tclsqlite.c: the undocumented "sqlite" alias of legacy scripts)
    ("sqlite", "sqlite3"),
    // (tester.tcl:114 renames sqlite3 to sqlite_orig; scripts such as fts5fault6 open
    // connections through it)
    ("sqlite_orig", "sqlite3"),
    ("run_thread_tests", "run_thread_tests"),
    ("sqlthread", "sqlthread"),
    ("enter_db_mutex", "enter_db_mutex"),
    ("leave_db_mutex", "leave_db_mutex"),
    ("do_test", "do_test"),
    ("set_test_counter", "set_test_counter"),
    ("source", "source"),
    ("ifcapable", "ifcapable"),
    ("capable", "capable"),
    ("reset_db", "reset_db"),
    ("finish_test", "finish_test"),
    ("sqlite_complete", "sqlite_complete"),
    ("sqlite3_complete", "sqlite3_complete"),
    ("working_64bit_int", "working_64bit_int"),
    ("fpnum_compare", "fpnum_compare"),
    ("randstr", "randstr"),
    ("hexio_read", "hexio_read"),
    ("hexio_write", "hexio_write"),
    ("fake_big_file", "fake_big_file"),
    ("hexio_get_int", "hexio_get_int"),
    ("hexio_render_int32", "hexio_render_int32"),
    ("hexio_render_int16", "hexio_render_int16"),
    ("md5", "md5"),
    ("md5sum", "md5sum"),
    ("strftime", "strftime"),
    ("md5file", "md5file"),
    ("sqlite3_connection_pointer", "sqlite3_connection_pointer"),
    ("sqlite3_open", "sqlite3_open"),
    ("sqlite3_open_v2", "sqlite3_open_v2"),
    ("sqlite3_test_errstr", "sqlite3_test_errstr"),
    ("sqlite3_error_offset", "sqlite3_error_offset"),
    ("sqlite3_libversion_number", "sqlite3_libversion_number"),
    ("tcl_objproc", "tcl_objproc"),
    ("sqlite3_next_stmt", "sqlite3_next_stmt"),
    ("sqlite3_expired", "sqlite3_expired"),
    ("sqlite_bind", "sqlite_bind"),
    ("sqlite3_set_errmsg", "sqlite3_set_errmsg"),
    ("sqlite3_open16", "sqlite3_open16"),
    ("sqlite3_close", "sqlite3_close"),
    ("sqlite3_close_v2", "sqlite3_close_v2"),
    ("sqlite3_system_errno", "sqlite3_system_errno"),
    ("sqlite3_errmsg16", "sqlite3_errmsg16"),
    ("sqlite3_complete16", "sqlite3_complete16"),
    ("sqlite3_prepare16", "sqlite3_prepare16"),
    ("sqlite3_prepare16_v2", "sqlite3_prepare16_v2"),
    ("sqlite3_column_text16", "sqlite3_column_text16"),
    ("sqlite3_column_name16", "sqlite3_column_name16"),
    ("sqlite3_column_decltype16", "sqlite3_column_decltype16"),
    #[cfg(feature = "column-metadata")]
    ("sqlite3_column_database_name16", "sqlite3_column_database_name16"),
    #[cfg(feature = "column-metadata")]
    ("sqlite3_column_table_name16", "sqlite3_column_table_name16"),
    #[cfg(feature = "column-metadata")]
    ("sqlite3_column_origin_name16", "sqlite3_column_origin_name16"),
    ("sqlite3_column_bytes16", "sqlite3_column_bytes16"),
    ("sqlite3_get_autocommit", "sqlite3_get_autocommit"),
    ("sqlite3_txn_state", "sqlite3_txn_state"),
    ("sqlite3_table_column_metadata", "sqlite3_table_column_metadata"),
    ("sqlite3_db_cacheflush", "sqlite3_db_cacheflush"),
    ("sqlite3_mmap_warm", "sqlite3_mmap_warm"),
    ("sqlite3_stmt_status", "sqlite3_stmt_status"),
    #[cfg(feature = "stmt-scanstatus")]
    ("sqlite3_stmt_scanstatus", "sqlite3_stmt_scanstatus"),
    #[cfg(feature = "stmt-scanstatus")]
    ("sqlite3_stmt_scanstatus_reset", "sqlite3_stmt_scanstatus_reset"),
    #[cfg(feature = "snapshot")]
    ("sqlite3_snapshot_get", "sqlite3_snapshot_get"),
    #[cfg(feature = "snapshot")]
    ("sqlite3_snapshot_open", "sqlite3_snapshot_open"),
    #[cfg(feature = "snapshot")]
    ("sqlite3_snapshot_free", "sqlite3_snapshot_free"),
    #[cfg(feature = "snapshot")]
    ("sqlite3_snapshot_cmp", "sqlite3_snapshot_cmp"),
    #[cfg(feature = "snapshot")]
    ("sqlite3_snapshot_recover", "sqlite3_snapshot_recover"),
    #[cfg(feature = "snapshot")]
    ("sqlite3_snapshot_get_blob", "sqlite3_snapshot_get_blob"),
    #[cfg(feature = "snapshot")]
    ("sqlite3_snapshot_open_blob", "sqlite3_snapshot_open_blob"),
    #[cfg(feature = "snapshot")]
    ("sqlite3_snapshot_cmp_blob", "sqlite3_snapshot_cmp_blob"),
    #[cfg(feature = "unlock-notify")]
    ("sqlite3_unlock_notify", "sqlite3_unlock_notify"),
    #[cfg(feature = "unlock-notify")]
    ("sqlite3_blocking_step", "sqlite3_blocking_step"),
    #[cfg(feature = "unlock-notify")]
    ("sqlite3_blocking_prepare_v2", "sqlite3_blocking_prepare_v2"),
    #[cfg(feature = "unlock-notify")]
    ("sqlite3_nonblocking_prepare_v2", "sqlite3_nonblocking_prepare_v2"),
    ("sqlite3_normalize", "sqlite3_normalize"),
    ("btree_varint_test", "btree_varint_test"),
    ("sqlite3_expanded_sql", "sqlite3_expanded_sql"),
    #[cfg(feature = "normalize")]
    ("sqlite3_normalized_sql", "sqlite3_normalized_sql"),
    ("sqlite3_quota_glob", "sqlite3_quota_glob"),
    ("sqlite3_quota_initialize", "sqlite3_quota_initialize"),
    ("sqlite3_quota_shutdown", "sqlite3_quota_shutdown"),
    ("sqlite3_quota_set", "sqlite3_quota_set"),
    ("sqlite3_quota_file", "sqlite3_quota_file"),
    ("sqlite3_quota_dump", "sqlite3_quota_dump"),
    ("sqlite3_quota_fopen", "sqlite3_quota_fopen"),
    ("sqlite3_quota_fread", "sqlite3_quota_fread"),
    ("sqlite3_quota_fwrite", "sqlite3_quota_fwrite"),
    ("sqlite3_quota_fclose", "sqlite3_quota_fclose"),
    ("sqlite3_quota_fflush", "sqlite3_quota_fflush"),
    ("sqlite3_quota_fseek", "sqlite3_quota_fseek"),
    ("sqlite3_quota_rewind", "sqlite3_quota_rewind"),
    ("sqlite3_quota_ftell", "sqlite3_quota_ftell"),
    ("sqlite3_quota_ftruncate", "sqlite3_quota_ftruncate"),
    ("sqlite3_quota_file_size", "sqlite3_quota_file_size"),
    ("sqlite3_quota_file_truesize", "sqlite3_quota_file_truesize"),
    ("sqlite3_quota_file_mtime", "sqlite3_quota_file_mtime"),
    ("sqlite3_quota_remove", "sqlite3_quota_remove"),
    ("sqlite3_quota_file_available", "sqlite3_quota_file_available"),
    ("sqlite3_quota_ferror", "sqlite3_quota_ferror"),
    ("sqlite3_mprintf_int", "sqlite3_mprintf_int"),
    ("sqlite3_mprintf_int64", "sqlite3_mprintf_int64"),
    ("sqlite3_mprintf_long", "sqlite3_mprintf_long"),
    ("sqlite3_mprintf_str", "sqlite3_mprintf_str"),
    ("sqlite3_snprintf_str", "sqlite3_snprintf_str"),
    ("sqlite3_mprintf_double", "sqlite3_mprintf_double"),
    ("sqlite3_mprintf_scaled", "sqlite3_mprintf_scaled"),
    ("sqlite3_mprintf_stronly", "sqlite3_mprintf_stronly"),
    ("sqlite3_mprintf_hexdouble", "sqlite3_mprintf_hexdouble"),
    ("sqlite3_mprintf_z_test", "sqlite3_mprintf_z_test"),
    ("sqlite3_mprintf_n_test", "sqlite3_mprintf_n_test"),
    ("sqlite3_snprintf_int", "sqlite3_snprintf_int"),
    ("sqlite3_errcode", "sqlite3_errcode"),
    ("sqlite3_extended_errcode", "sqlite3_extended_errcode"),
    (
        "sqlite3_extended_result_codes",
        "sqlite3_extended_result_codes",
    ),
    ("sqlite3_errmsg", "sqlite3_errmsg"),
    ("sqlite3_changes", "sqlite3_changes"),
    ("sqlite3_total_changes", "sqlite3_total_changes"),
    ("sqlite3_last_insert_rowid", "sqlite3_last_insert_rowid"),
    ("sqlite3_interrupt", "sqlite3_interrupt"),
    ("sqlite3_is_interrupted", "sqlite3_is_interrupted"),
    ("sqlite3_exec", "sqlite3_exec"),
    ("sqlite3_exec_nr", "sqlite3_exec_nr"),
    ("sqlite3_memdebug_vfs_oom_test", "sqlite3_memdebug_vfs_oom_test"),
    // test_thread.c:643: main testfixture registers "clock_second" (not "clock_seconds");
    // spawned sqlthread workers register "clock_seconds" (test_thread.c:119).
    ("clock_second", "clock_seconds"),
    ("clock_milliseconds", "clock_milliseconds"),
    ("sqlite3_vfs_list", "sqlite3_vfs_list"),
    ("sqlite3_multiplex_initialize", "sqlite3_multiplex_initialize"),
    ("sqlite3_multiplex_shutdown", "sqlite3_multiplex_shutdown"),
    ("sqlite3_multiplex_control", "sqlite3_multiplex_control"),
    ("vfs_open_tempfile", "vfs_open_tempfile"),
    ("file_control_tempfilename", "file_control_tempfilename"),
    ("file_control_vfsname", "file_control_vfsname"),
    ("sqlite3_exec_printf", "sqlite3_exec_printf"),
    ("sqlite3_get_table_printf", "sqlite3_get_table_printf"),
    ("sqlite3_exec_hex", "sqlite3_exec_hex"),
    ("sqlite_abort", "sqlite_abort"),
    ("dbconfig_maindbname_icecube", "dbconfig_maindbname_icecube"),
    ("sqlite3_prepare", "sqlite3_prepare"),
    ("sqlite3_prepare_v2", "sqlite3_prepare_v2"),
    ("sqlite3_prepare_v3", "sqlite3_prepare_v3"),
    ("sqlite3_step", "sqlite3_step"),
    ("sqlite3_data_count", "sqlite3_data_count"),
    ("sqlite3_column_count", "sqlite3_column_count"),
    ("sqlite3_column_name", "sqlite3_column_name"),
    ("sqlite3_column_decltype", "sqlite3_column_decltype"),
    #[cfg(feature = "column-metadata")]
    ("sqlite3_column_database_name", "sqlite3_column_database_name"),
    #[cfg(feature = "column-metadata")]
    ("sqlite3_column_table_name", "sqlite3_column_table_name"),
    #[cfg(feature = "column-metadata")]
    ("sqlite3_column_origin_name", "sqlite3_column_origin_name"),
    ("sqlite3_column_type", "sqlite3_column_type"),
    ("sqlite3_column_text", "sqlite3_column_text"),
    ("sqlite3_column_int", "sqlite3_column_int"),
    ("sqlite3_column_int64", "sqlite3_column_int64"),
    ("sqlite3_column_double", "sqlite3_column_double"),
    ("sqlite3_column_bytes", "sqlite3_column_bytes"),
    ("sqlite3_column_blob", "sqlite3_column_blob"),
    ("sqlite3_sql", "sqlite3_sql"),
    ("sqlite3_stmt_busy", "sqlite3_stmt_busy"),
    ("sqlite3_stmt_readonly", "sqlite3_stmt_readonly"),
    ("sqlite3_exec_hex", "sqlite3_exec_hex"),
    ("db_enter", "db_enter"),
    ("db_leave", "db_leave"),
    ("sqlite3_blob_open", "sqlite3_blob_open"),
    ("sqlite3_blob_close", "sqlite3_blob_close"),
    ("sqlite3_blob_bytes", "sqlite3_blob_bytes"),
    ("sqlite3_blob_read", "sqlite3_blob_read"),
    ("sqlite3_blob_write", "sqlite3_blob_write"),
    ("sqlite3_blob_reopen", "sqlite3_blob_reopen"),
    ("sqlite3_stmt_isexplain", "sqlite3_stmt_isexplain"),
    ("sqlite3_stmt_explain", "sqlite3_stmt_explain"),
    ("uses_stmt_journal", "uses_stmt_journal"),
    ("sqlite3_bind_int", "sqlite3_bind_int"),
    ("sqlite3_bind_int64", "sqlite3_bind_int64"),
    ("sqlite3_bind_double", "sqlite3_bind_double"),
    ("sqlite3_bind_null", "sqlite3_bind_null"),
    ("sqlite3_bind_text", "sqlite3_bind_text"),
    ("sqlite3_bind_blob", "sqlite3_bind_blob"),
    ("sqlite3_bind_zeroblob", "sqlite3_bind_zeroblob"),
    ("sqlite3_bind_zeroblob64", "sqlite3_bind_zeroblob64"),
    ("sqlite3_bind_value_from_select", "sqlite3_bind_value_from_select"),
    ("sqlite3_carray_bind", "sqlite3_carray_bind"),
    ("bind_carray_intptr", "bind_carray_intptr"),
    ("intarray_addr", "intarray_addr"),
    ("int64array_addr", "int64array_addr"),
    ("doublearray_addr", "doublearray_addr"),
    ("textarray_addr", "textarray_addr"),
    ("sqlite3_bind_value_from_preupdate", "sqlite3_bind_value_from_preupdate"),
    ("sqlite3_bind_text16", "sqlite3_bind_text16"),
    (
        "sqlite3_bind_parameter_count",
        "sqlite3_bind_parameter_count",
    ),
    ("sqlite3_bind_parameter_name", "sqlite3_bind_parameter_name"),
    (
        "sqlite3_bind_parameter_index",
        "sqlite3_bind_parameter_index",
    ),
    ("sqlite3_clear_bindings", "sqlite3_clear_bindings"),
    ("sqlite3_transfer_bindings", "sqlite3_transfer_bindings"),
    ("sqlite3_reset", "sqlite3_reset"),
    ("sqlite3_finalize", "sqlite3_finalize"),
    (
        "sqlite3_test_control_pending_byte",
        "sqlite3_test_control_pending_byte",
    ),
    ("test_control_pending_byte", "test_control_pending_byte"),
    ("sqlite3_wal_checkpoint", "sqlite3_wal_checkpoint"),
    ("sqlite3_wal_checkpoint_v2", "sqlite3_wal_checkpoint_v2"),
    ("sqlite3_wal_autocheckpoint", "sqlite3_wal_autocheckpoint"),
    ("file_control_persist_wal", "file_control_persist_wal"),
    ("file_control_powersafe_overwrite", "file_control_powersafe_overwrite"),
    ("file_control_external_reader", "file_control_external_reader"),
    ("file_control_data_version", "file_control_data_version"),
    ("file_control_chunksize_test", "file_control_chunksize_test"),
    ("file_control_sizehint_test", "file_control_sizehint_test"),
    ("file_control_reservebytes", "file_control_reservebytes"),
    ("sqlite3_delete_database", "sqlite3_delete_database"),
    ("unregister_devsim", "unregister_devsim"),
    ("vfs_shmlock", "vfs_shmlock"),
    ("vfs_set_readmark", "vfs_set_readmark"),
    ("sqlite3_pager_refcounts", "sqlite3_pager_refcounts"),
    ("sqlite3_db_filename", "sqlite3_db_filename"),
    ("sqlite3_db_readonly", "sqlite3_db_readonly"),
    ("sqlite3_autovacuum_pages", "sqlite3_autovacuum_pages"),
    ("btree_from_db", "btree_from_db"),
    ("btree_open", "btree_open"),
    ("btree_close", "btree_close"),
    ("btree_begin_transaction", "btree_begin_transaction"),
    ("btree_cursor", "btree_cursor"),
    ("btree_close_cursor", "btree_close_cursor"),
    ("btree_first", "btree_first"),
    ("btree_next", "btree_next"),
    ("btree_payload_size", "btree_payload_size"),
    ("btree_insert", "btree_insert"),
    ("btree_set_cache_size", "btree_set_cache_size"),
    ("btree_pager_stats", "btree_pager_stats"),
    ("btree_ismemdb", "btree_ismemdb"),
    ("pcache_stats", "pcache_stats"),
    ("sqlite3_intarray_create", "sqlite3_intarray_create"),
    ("sqlite3_intarray_bind", "sqlite3_intarray_bind"),
    ("vfs_unregister_all", "vfs_unregister_all"),
    ("sqlite3_register_cksumvfs", "sqlite3_register_cksumvfs"),
    ("sqlite3_unregister_cksumvfs", "sqlite3_unregister_cksumvfs"),
    ("vfs_reregister_all", "vfs_reregister_all"),
    ("sqlite3_prepare_tkt3134", "sqlite3_prepare_tkt3134"),
    ("file_control_test", "file_control_test"),
    ("file_control_lasterrno_test", "file_control_lasterrno_test"),
    ("file_control_lockproxy_test", "file_control_lockproxy_test"),
    ("sqlite3_limit", "sqlite3_limit"),
    ("decode_hexdb", "decode_hexdb"),
    ("sqlite3_db_config", "sqlite3_db_config"),
    ("sqlite3_config_sorterref", "sqlite3_config_sorterref"),
    ("sqlite3_db_config_lookaside", "noop_zero"),
    ("sqlite3_config_lookaside", "noop_zero"),
    ("sqlite3_config_heap", "sqlite3_config_heap"),
    ("sqlite3_test_control", "sqlite3_test_control"),
    ("sqlite3_soft_heap_limit", "sqlite3_soft_heap_limit"),
    ("sqlite3_soft_heap_limit64", "sqlite3_soft_heap_limit64"),
    ("sqlite3_hard_heap_limit64", "sqlite3_hard_heap_limit64"),
    ("sqlite3_release_memory", "sqlite3_release_memory"),
    ("sqlite3_thread_cleanup", "sqlite3_thread_cleanup"),
    ("sqlite3_db_release_memory", "sqlite3_db_release_memory"),
    ("sqlite3_enable_shared_cache", "sqlite3_enable_shared_cache"),
    ("sqlite3_shared_cache_report", "sqlite3_shared_cache_report"),
    ("sqlite3_config_memstatus", "sqlite3_config_memstatus"),
    ("sqlite3_malloc", "sqlite3_malloc"),
    ("c_collation_test", "c_collation_test"),
    ("c_realloc_test", "c_realloc_test"),
    ("sqlite3_realloc", "sqlite3_realloc"),
    ("sqlite3_free", "sqlite3_free"),
    ("sqlite3_memdebug_settitle", "noop_zero"),
    ("sqlite3_memory_used", "sqlite3_memory_used"),
    ("sqlite3_memory_highwater", "sqlite3_memory_highwater"),
    ("sqlite3_status", "sqlite3_status"),
    ("sqlite3_config_pagecache", "sqlite3_config_pagecache"),
    ("sqlite3_config_alt_pcache", "sqlite3_config_alt_pcache"),
    ("sqlite3_memdebug_fail", "sqlite3_memdebug_fail"),
    ("sqlite3_memdebug_pending", "sqlite3_memdebug_pending"),
    ("sqlite3_memdebug_dump", "sqlite3_memdebug_dump"),
    ("sqlite3BitvecBuiltinTest", "sqlite3BitvecBuiltinTest"),
    ("test_syscall", "test_syscall"),
    ("sqlite3_memdebug_malloc_count", "sqlite3_memdebug_malloc_count"),
    ("sqlite3_shutdown", "sqlite3_shutdown"),
    ("sqlite3_initialize", "sqlite3_initialize"),
    ("init_wrapper_install", "init_wrapper_install"),
    ("init_wrapper_uninstall", "init_wrapper_uninstall"),
    ("init_wrapper_clear", "init_wrapper_clear"),
    ("init_wrapper_query", "init_wrapper_query"),
    ("sqlite3_config_uri", "sqlite3_config_uri"),
    ("sqlite3_config_pmasz", "sqlite3_config_pmasz"),
    ("sqlite3_config_cis", "sqlite3_config_cis"),
    #[cfg(feature = "sqllog")]
    ("sqlite3_config_sqllog", "sqlite3_config_sqllog"),
    ("sqlite3_intck", "sqlite3_intck"),
    ("sqlite3_expert_new", "sqlite3_expert_new"),
    ("sqlite3session", "session_cmd"),
    ("sqlite3changeset_start", "session_cmd"),
    ("sqlite3session_foreach", "session_cmd"),
    ("sqlite3changeset_invert", "session_cmd"),
    ("sql_exec_changeset", "session_cmd"),
    ("sqlite3session_config", "session_cmd"),
    ("sqlite3changeset_apply", "session_cmd"),
    ("sqlite3changegroup", "session_cmd"),
    ("sqlite3rebaser_create", "session_cmd"),
    ("test_changeset", "session_cmd"),
    ("sqlite3changeset_concat", "session_cmd"),
    ("sqlite3changeset_apply_v2", "session_cmd"),
    ("sqlite3changeset_apply_v3", "session_cmd"),
    ("sqlite3changeset_apply_replace_all", "session_cmd"),
    ("sqlite3_recover_init", "sqlite3_recover_init"),
    ("sqlite3_recover_init_sql", "sqlite3_recover_init_sql"),
    #[cfg(feature = "rbu")]
    ("sqlite3rbu", "rbu_cmd"),
    #[cfg(feature = "rbu")]
    ("sqlite3rbu_vacuum", "rbu_cmd"),
    #[cfg(feature = "rbu")]
    ("sqlite3rbu_create_vfs", "rbu_cmd"),
    #[cfg(feature = "rbu")]
    ("sqlite3rbu_destroy_vfs", "rbu_cmd"),
    #[cfg(feature = "rbu")]
    ("sqlite3rbu_internal_test", "rbu_cmd"),
    ("sqlite3_dbdata_init", "sqlite3_dbdata_init"),
    ("create_null_module", "create_null_module"),
    ("sqlite3_auto_extension_sqr", "sqlite3_auto_extension_sqr"),
    ("sqlite3_auto_extension_cube", "sqlite3_auto_extension_cube"),
    ("sqlite3_auto_extension_broken", "sqlite3_auto_extension_broken"),
    ("sqlite3_cancel_auto_extension_sqr", "sqlite3_cancel_auto_extension_sqr"),
    ("sqlite3_cancel_auto_extension_cube", "sqlite3_cancel_auto_extension_cube"),
    ("sqlite3_cancel_auto_extension_broken", "sqlite3_cancel_auto_extension_broken"),
    ("sqlite3_reset_auto_extension", "sqlite3_reset_auto_extension"),
    ("test_do_intck", "test_do_intck"),
    ("sqlite3_config", "sqlite3_config"),
    ("sorter_test_fakeheap", "sorter_test_fakeheap"),
    ("sorter_test_sort4_helper", "sorter_test_sort4_helper"),
    ("sqlite3_simulate_device", "sqlite3_simulate_device"),
    ("sqlite3_crash_enable", "sqlite3_crash_enable"),
    ("sqlite3_crashparams", "sqlite3_crashparams"),
    ("sqlite3_crash_now", "sqlite3_crash_now"),
    ("sqlite3_crash_on_write", "sqlite3_crash_on_write"),
    ("test_sqlite3_log", "test_sqlite3_log"),
    ("test_wal_recovery_alloc_fail", "test_wal_recovery_alloc_fail"),
    ("test_wal_checkpoint_alloc_fail", "test_wal_checkpoint_alloc_fail"),
    ("autoinstall_test_functions", "noop_zero"),
    ("install_malloc_faultsim", "noop_zero"),
    ("database_never_corrupt", "noop_zero"),
    ("database_may_be_corrupt", "noop_zero"),
    ("sqlite3_fts3_may_be_corrupt", "fts3_may_be_corrupt"),
    ("fts3_test_varint", "fts3_test_varint"),
    ("filc_build", "noop_zero"),
    ("fts3_test_tokenizer", "fts3_test_tokenizer"),
    ("sqlite3_drop_modules", "sqlite3_drop_modules"),
    ("read_fts3varint", "read_fts3varint"),
    ("utf8_to_utf8", "utf8_to_utf8"),
    ("make_fts3record", "make_fts3record"),
    ("install_fts3_rank_function", "install_fts3_rank_function"),
    ("fts3_near_match", "fts3_near_match"),
    ("fts3_configure_incr_load", "fts3_configure_incr_load"),
    ("extra_schema_checks", "extra_schema_checks"),
    ("sqlite3_sleep", "sqlite3_sleep"),
    ("sqlite3_global_recover", "sqlite3_global_recover"),
    ("sqlite3_test_control_fault_install", "sqlite3_test_control_fault_install"),
    ("reset_prng_state", "reset_prng_state"),
    ("save_prng_state", "save_prng_state"),
    ("restore_prng_state", "restore_prng_state"),
    ("add_alignment_test_functions", "noop_zero"),
    ("register_dbstat_vtab", "register_dbstat_vtab"),
    ("register_wholenumber_module", "register_wholenumber_module"),
    ("register_schema_module", "register_schema_module"),
    ("register_tclvar_module", "register_tclvar_module"),
    ("register_echo_module", "register_echo_module"),
    ("register_fs_module", "register_fs_module"),
    ("register_tcl_module", "register_tcl_module"),
    ("register_cube_geom", "register_cube_geom"),
    ("register_circle_geom", "register_circle_geom"),
    ("register_box_geom", "register_box_geom"),
    ("register_box_query", "register_box_query"),
    ("load_static_extension", "load_static_extension"),
    ("sqlite3_load_extension", "sqlite3_load_extension"),
    ("sqlite3_declare_vtab", "sqlite3_declare_vtab"),
    ("sqlite3_fts5_may_be_corrupt", "sqlite3_fts5_may_be_corrupt"),
    ("sqlite3_fts5_create_function", "sqlite3_fts5_create_function"),
    ("sqlite3_fts5_create_tokenizer", "sqlite3_fts5_create_tokenizer"),
    ("sqlite3_fts5_token", "sqlite3_fts5_token"),
    ("sqlite3_fts5_locale", "sqlite3_fts5_locale"),
    ("sqlite3_fts5_tokenize", "sqlite3_fts5_tokenize"),
    ("sqlite3_fts5_register_fts5tokenize", "sqlite3_fts5_register_fts5tokenize"),
    ("sqlite3_fts5_register_matchinfo", "sqlite3_fts5_register_matchinfo"),
    ("fts5_test_matchinfo_alloc_fail", "fts5_test_matchinfo_alloc_fail"),
    ("sqlite3_fts5_register_origintext", "sqlite3_fts5_register_origintext"),
    ("sqlite3_fts5_register_str", "sqlite3_fts5_register_str"),
    ("sqlite3_fts5_token_hash", "sqlite3_fts5_token_hash"),
    (
        "sqlite3_fts5_drop_corrupt_table",
        "sqlite3_fts5_drop_corrupt_table",
    ),
    ("sqlite3_create_function", "sqlite3_create_function"),
    ("sqlite3_create_function_v2", "sqlite3_create_function_v2"),
    ("abuse_create_function", "abuse_create_function"),
    ("sqlite_register_test_function", "sqlite_register_test_function"),
    ("sqlite3_create_collation_v2", "sqlite3_create_collation_v2"),
    ("add_test_collate", "add_test_collate"),
    ("add_test_utf16bin_collate", "add_test_utf16bin_collate"),
    ("add_test_function", "add_test_function"),
    ("test_translate", "test_translate"),
    ("binarize", "binarize"),
    ("translate_selftest", "translate_selftest"),
    ("add_alignment_test_collations", "add_alignment_test_collations"),
    ("add_test_collate_needed", "add_test_collate_needed"),
    ("__sqliters_test_collate_needed", "__sqliters_test_collate_needed"),
    ("sqlite_delete_function", "sqlite_delete_function"),
    ("sqlite_delete_collation", "sqlite_delete_collation"),
    (
        "sqlite3_create_window_function",
        "sqlite3_create_window_function",
    ),
    ("create_window_function", "sqlite3_create_window_function"),
    (
        "test_create_window_function_misuse",
        "test_create_window_function_misuse",
    ),
    ("test_create_sumint", "test_create_sumint"),
    ("test_override_sum", "test_override_sum"),
    ("sqlite3_create_aggregate", "sqlite3_create_aggregate"),
    ("sqlite3_backup", "sqlite3_backup"),
    ("sqlite3demo_superlock", "sqlite3demo_superlock"),
    ("sqlite3_busy_timeout", "sqlite3_busy_timeout"),
    ("sqlite3_setlk_timeout", "sqlite3_setlk_timeout"),
    ("sqlite3_rekey", "noop_zero"),
    ("sqlite3_key", "noop_zero"),
    ("optimization_control", "optimization_control"),
    ("breakpoint", "noop_zero"),
    ("clang_sanitize_address", "clang_sanitize_address"),
    ("atomic_batch_write", "atomic_batch_write"),
    ("tcl_variable_type", "tcl_variable_type"),
    ("translate_selftest", "noop_zero"),
    ("testvfs", "testvfs"),
    ("sqlite3_db_status", "sqlite3_db_status"),
];

/// Harness capability table (`sqlite_options` / `ifcapable`).
///
/// The key set and the values are exactly those the C testfixture produces in
/// `sqlite/src/test_config.c` (`Sqlitetest_config_Init`): one entry per `SQLITE_ENABLE_*` /
/// `SQLITE_OMIT_*` decision there. The `configslower` and `worker_threads` entries that carry a
/// value rather than 0/1 are set separately. A name that is not in the table is not defined in
/// `::sqlite_options`, so `ifcapable` on it fails the way tester.tcl's `fix_ifcapable_expr` does
/// in C ("no such element in array"). Entries marked "C: 1. Port: 0" are documented decisions
/// (docs/OZELLIKLER.md), not omissions.
pub const PHASE1_CAPABILITY_TABLE: &[(&str, bool)] = &[
    ("8_3_names", cfg!(feature = "8-3-names")),
    ("allow_rowid_in_view", false),
    ("altertable", true),
    ("analyze", true),
    ("api_armor", cfg!(feature = "api-armor")),
    ("atomicwrite", cfg!(feature = "atomic-write")),
    ("attach", true),
    ("auth", true),
    ("autoinc", true),
    ("autoindex", true),
    ("autoreset", true),
    ("autovacuum", true),
    ("batchatomicwrite", cfg!(feature = "batch-atomic-write")),
    ("between_opt", true),
    ("bloblit", true),
    ("builtin_test", true),
    ("carray", true),
    ("casesensitivelike", false),
    ("cast", true),
    ("check", true),
    ("columnmetadata", cfg!(feature = "column-metadata")),
    ("compileoption_diags", true),
    ("complete", true),
    ("compound", true),
    ("conflict", true),
    ("crashtest", true),
    ("cte", true),
    ("curdir", true),
    ("cursorhints", cfg!(feature = "cursor-hints")),
    ("datetime", true),
    ("debug", true),
    ("decltype", true),
    ("default_autovacuum", false),
    ("default_ckptfullfsync", false),
    ("deprecated", true),
    ("deserialize", true),
    ("direct_read", true),
    ("dirsync", cfg!(unix)),
    ("diskio", true),
    ("explain", true),
    ("fast_secure_delete", false),
    ("floatingpoint", true),
    ("foreignkey", true),
    ("fts3", true),
    ("fts3_unicode", true),
    ("fts4_deferred", true),
    ("fts5", true),
    ("geopoly", true),
    ("gettable", true),
    ("has_codec", false),
    ("hiddencolumns", cfg!(feature = "hidden-columns")),
    ("icu", false),
    ("icu_collations", false),
    ("incrblob", true),
    ("integrityck", true),
    ("json1", true),
    ("legacyformat", false),
    ("lfs", true),
    ("like_match_blobs", true),
    ("like_opt", true),
    // In-process auto_extension and built-in extension loading (K-3: external C .so/dlopen
    // remains out of scope under #![forbid(unsafe_code)]).
    ("load_ext", true),
    ("localtime", true),
    ("lock_proxy_pragmas", false),
    // C: 1. Port: 0, lookaside slots are not ported; the decision is recorded in docs/OZELLIKLER.md (LOOKASIDE)
    ("lookaside", false),
    ("malloc_usable_size", false),
    ("mathlib", true),
    ("mem3", false),
    ("mem5", true),
    ("memdebug", false),
    ("memorydb", true),
    ("memorymanage", cfg!(feature = "memory-management")),
    ("mergesort", true),
    ("mmap", true),
    ("multiplex_ext_overwrite", false),
    // C: 1. Port: 0 (c-alt-katman deviation, K-2: raw function-pointer sqlite3_mutex_methods
    // swap table is out of scope under #![forbid(unsafe_code)]).
    ("mutex", false),
    ("mutex_noop", false),
    ("normalize", cfg!(feature = "normalize")),
    ("null_trim", cfg!(feature = "null-trim")),
    ("offset_sql_func", cfg!(feature = "offset-sql-func")),
    ("or_opt", true),
    ("ordered_set_aggregates", cfg!(feature = "ordered-set-aggregates")),
    ("ordered_set_funcs", false),
    ("oversize_cell_check", cfg!(feature = "oversize-cell-check")),
    ("pagecache_overflow_stats", true),
    ("pager_pragmas", true),
    ("pragma", true),
    ("prefer_proxy_locking", false),
    ("preupdate", true),
    ("progress", true),
    ("rbu", cfg!(feature = "rbu")),
    ("reindex", true),
    ("rowid32", false),
    ("rtree", true),
    ("rtree_int_only", false),
    ("sandbox", cfg!(feature = "sandbox-function")),
    ("scanstatus", cfg!(feature = "stmt-scanstatus")),
    ("schema_pragmas", true),
    ("schema_version", true),
    ("secure_delete", false),
    ("session", true),
    ("setlk_timeout", cfg!(feature = "setlk-timeout")),
    ("shared_cache", true),
    ("snapshot", cfg!(feature = "snapshot")),
    ("sqllog", cfg!(feature = "sqllog")),
    ("stat4", cfg!(feature = "stat4")),
    // C: 1. ext/misc/stmt.c, not yet ported
    ("stmtvtab", true),
    ("subquery", true),
    ("tclvar", true),
    ("tempdb", true),
    ("thread_misuse_warnings", false),
    ("threadsafe", true),
    ("threadsafe1", true),
    ("threadsafe2", false),
    ("trace", true),
    ("trigger", true),
    ("truncate_opt", true),
    ("unknown_sql_function", cfg!(feature = "unknown-sql-function")),
    ("unlock_notify", cfg!(feature = "unlock-notify")),
    ("update_delete_limit", cfg!(feature = "update-delete-limit")),
    ("uri_00_error", cfg!(feature = "uri-00-error")),
    ("utf16", true),
    ("vacuum", true),
    ("view", true),
    ("vtab", true),
    ("wal", true),
    ("win32malloc", false),
    ("windowfunc", true),
    ("wsd", true),
    ("yytrackmaxstackdepth", false),
];

/// Looks up a capability name in the explicit capability table.
pub fn phase1_capability(name: &str) -> Option<bool> {
    PHASE1_CAPABILITY_TABLE
        .iter()
        .find(|&&(k, _)| k == name)
        .map(|&(_, v)| v)
}

/// Synchronizes a `sqlite_options(<cap>)` entry (`test_config.c`) with the active `ctime.c`
/// compile-option table (`sqliters_types::sqlite_compileoption_used`), so both compile-time
/// `cfg!(feature = ...)` flags (including `SQLITE_OMIT_*`) and runtime testfixture switches
/// agree identically with `PRAGMA compile_options`.
fn sync_capability_from_ctime(cap: &str, fallback: bool) -> bool {
    use sqliters_types::sqlite_compileoption_used as used;
    match cap {
        // Runtime/feature ENABLE_* flags mirrored from ctime.c
        "8_3_names" => used(b"ENABLE_8_3_NAMES"),
        "api_armor" => used(b"ENABLE_API_ARMOR"),
        "atomicwrite" => used(b"ENABLE_ATOMIC_WRITE"),
        "batchatomicwrite" => used(b"ENABLE_BATCH_ATOMIC_WRITE"),
        "carray" => used(b"ENABLE_CARRAY"),
        "columnmetadata" => used(b"ENABLE_COLUMN_METADATA"),
        "cursorhints" => used(b"ENABLE_CURSOR_HINTS"),
        "debug" => used(b"DEBUG"),
        "fts3" => used(b"ENABLE_FTS3") || used(b"ENABLE_FTS4"),
        "fts5" => used(b"ENABLE_FTS5"),
        "geopoly" => used(b"ENABLE_GEOPOLY") && used(b"ENABLE_RTREE"),
        "hiddencolumns" => used(b"ENABLE_HIDDEN_COLUMNS"),
        "mathlib" => used(b"ENABLE_MATH_FUNCTIONS"),
        "memorymanage" => used(b"ENABLE_MEMORY_MANAGEMENT"),
        "normalize" => used(b"ENABLE_NORMALIZE"),
        "null_trim" => used(b"ENABLE_NULL_TRIM"),
        "offset_sql_func" => used(b"ENABLE_OFFSET_SQL_FUNC"),
        "ordered_set_aggregates" => used(b"ENABLE_ORDERED_SET_AGGREGATES"),
        "oversize_cell_check" => used(b"ENABLE_OVERSIZE_CELL_CHECK"),
        "preupdate" => used(b"ENABLE_PREUPDATE_HOOK"),
        "rbu" => used(b"ENABLE_RBU"),
        "rtree" => used(b"ENABLE_RTREE"),
        "sandbox" => used(b"ENABLE_SANDBOX_FUNCTION"),
        "scanstatus" => used(b"ENABLE_STMT_SCANSTATUS"),
        "session" => used(b"ENABLE_SESSION"),
        "snapshot" => used(b"ENABLE_SNAPSHOT"),
        "sqllog" => used(b"ENABLE_SQLLOG"),
        "setlk_timeout" => used(b"ENABLE_SETLK_TIMEOUT"),
        "stat4" => used(b"ENABLE_STAT4"),
        "stmtvtab" => used(b"ENABLE_STMTVTAB"),
        "unknown_sql_function" => used(b"ENABLE_UNKNOWN_SQL_FUNCTION"),
        "unlock_notify" => used(b"ENABLE_UNLOCK_NOTIFY"),
        "update_delete_limit" => used(b"ENABLE_UPDATE_DELETE_LIMIT"),
        "uri_00_error" => used(b"ENABLE_URI_00_ERROR"),
        // OMIT_* capabilities (`test_config.c`: 1 unless SQLITE_OMIT_* is defined)
        "altertable" => !used(b"OMIT_ALTERTABLE"),
        "analyze" => !used(b"OMIT_ANALYZE"),
        "attach" => !used(b"OMIT_ATTACH"),
        "auth" => !used(b"OMIT_AUTHORIZATION"),
        "autoinc" => !used(b"OMIT_AUTOINCREMENT"),
        "autoindex" => !used(b"OMIT_AUTOMATIC_INDEX"),
        "autoreset" => !used(b"OMIT_AUTORESET"),
        "autovacuum" => !used(b"OMIT_AUTOVACUUM"),
        "between_opt" => !used(b"OMIT_BETWEEN_OPTIMIZATION"),
        "bloblit" => !used(b"OMIT_BLOB_LITERAL"),
        "cast" => !used(b"OMIT_CAST"),
        "check" => !used(b"OMIT_CHECK"),
        "compileoption_diags" => !used(b"OMIT_COMPILEOPTION_DIAGS"),
        "complete" => !used(b"OMIT_COMPLETE"),
        "compound" => !used(b"OMIT_COMPOUND_SELECT"),
        "cte" => !used(b"OMIT_CTE"),
        "datetime" => !used(b"OMIT_DATETIME_FUNCS") && !used(b"OMIT_FLOATING_POINT"),
        "decltype" => !used(b"OMIT_DECLTYPE"),
        "deprecated" => !used(b"OMIT_DEPRECATED"),
        "deserialize" => !used(b"OMIT_DESERIALIZE"),
        "diskio" => !used(b"OMIT_DISKIO"),
        "explain" => !used(b"OMIT_EXPLAIN"),
        "floatingpoint" => !used(b"OMIT_FLOATING_POINT"),
        "foreignkey" => !used(b"OMIT_FOREIGN_KEY"),
        "gettable" => !used(b"OMIT_GET_TABLE"),
        "incrblob" => !used(b"OMIT_INCRBLOB"),
        "integrityck" => !used(b"OMIT_INTEGRITY_CHECK"),
        "json1" => !used(b"OMIT_JSON"),
        "like_opt" => !used(b"OMIT_LIKE_OPTIMIZATION"),
        "localtime" => !used(b"OMIT_LOCALTIME"),
        "memorydb" => !used(b"OMIT_MEMORYDB"),
        "or_opt" => !used(b"OMIT_OR_OPTIMIZATION"),
        "pager_pragmas" => !used(b"OMIT_PAGER_PRAGMAS"),
        "pragma" => !used(b"OMIT_PRAGMA"),
        "progress" => !used(b"OMIT_PROGRESS_CALLBACK"),
        "reindex" => !used(b"OMIT_REINDEX"),
        "schema_pragmas" => !used(b"OMIT_SCHEMA_PRAGMAS"),
        "schema_version" => !used(b"OMIT_SCHEMA_VERSION_PRAGMAS"),
        "shared_cache" => !used(b"OMIT_SHARED_CACHE"),
        "subquery" => !used(b"OMIT_SUBQUERY"),
        "tclvar" => !used(b"OMIT_TCL_VARIABLE"),
        "tempdb" => !used(b"OMIT_TEMPDB"),
        "trace" => sqliters_types::omit::has_trace(),
        "trigger" => !used(b"OMIT_TRIGGER"),
        "truncate_opt" => !used(b"OMIT_TRUNCATE_OPTIMIZATION"),
        "utf16" => !used(b"OMIT_UTF16"),
        "vacuum" => !used(b"OMIT_VACUUM"),
        "view" => !used(b"OMIT_VIEW"),
        "vtab" => !used(b"OMIT_VIRTUALTABLE"),
        "wal" => !used(b"OMIT_WAL"),
        "windowfunc" => !used(b"OMIT_WINDOWFUNC"),
        _ => fallback,
    }
}

#[derive(Default)]
struct HarnessVfsCounters {
    sync_count: AtomicI64,
    fullsync_count: AtomicI64,
    open_file_count: AtomicI64,
    opentemp_count: AtomicI64,
    io_fault: Mutex<HarnessIoFault>,
}

#[derive(Default)]
struct HarnessIoFault {
    pending: i64,
    persist: i64,
    hit: i64,
    hardhit: i64,
    diskfull_pending: i64,
    diskfull: i64,
}

impl HarnessIoFault {
    fn counter(&mut self, name: &str) -> Option<&mut i64> {
        match name {
            "sqlite_io_error_pending" => Some(&mut self.pending),
            "sqlite_io_error_persist" => Some(&mut self.persist),
            "sqlite_io_error_hit" => Some(&mut self.hit),
            "sqlite_io_error_hardhit" => Some(&mut self.hardhit),
            "sqlite_diskfull_pending" => Some(&mut self.diskfull_pending),
            "sqlite_diskfull" => Some(&mut self.diskfull),
            _ => None,
        }
    }
}

impl HarnessVfsCounters {
    /// os_common.h SimulateDiskfullError (unixWrite, unixSync): with diskfull_pending at 1 the
    /// call fails with SQLITE_FULL (and keeps failing); above 1 it counts down.
    fn check_diskfull(&self) -> sqliters_types::Result<()> {
        let mut fault = self.io_fault.lock().unwrap_or_else(|error| error.into_inner());
        if fault.diskfull_pending != 0 {
            if fault.diskfull_pending == 1 {
                // local_ioerr(); sqlite3_diskfull = 1; sqlite3_io_error_hit = 1;
                fault.hardhit = fault.hardhit.saturating_add(1);
                fault.diskfull = 1;
                fault.hit = 1;
                return Err(SqliteError::new(ErrorCode::Full, "database or disk is full"));
            }
            fault.diskfull_pending -= 1;
        }
        Ok(())
    }

    fn check_io_fault(&self, code: i32, hard: bool) -> sqliters_types::Result<()> {
        let mut fault = self.io_fault.lock().unwrap_or_else(|error| error.into_inner());
        let failed = if fault.persist != 0 && fault.hit != 0 {
            true
        } else if fault.pending > 0 && !sqliters_types::test_diagnostics::simulated_io_errors_disabled() {
            // (disable_simulated_io_errors, pager.c:3952, sets the counter to -1: nothing counts)
            fault.pending -= 1;
            fault.pending == 0
        } else {
            false
        };
        if failed {
            fault.hit = fault.hit.saturating_add(1);
            if hard {
                fault.hardhit = fault.hardhit.saturating_add(1);
            }
            return Err(SqliteError::with_extended(code, ErrorCode::IoErr.as_str()));
        }
        Ok(())
    }
}

struct HarnessVfs {
    inner: OsVfs,
    counters: Arc<HarnessVfsCounters>,
    clock_seconds: Arc<AtomicI32>,
    test_name: Option<String>,
    io_version: i32,
    script: Option<Arc<Mutex<TestVfsScript>>>,
    wal_index_vfs: Option<Arc<MemoryVfs>>,
    device: Option<Arc<TestDevice>>,
    /// `sqlite3_vfs.mxPathname` (testvfs -mxpathname)
    max_pathname: usize,
}

struct HarnessVfsFile {
    inner: Arc<dyn VfsFile>,
    counters: Arc<HarnessVfsCounters>,
    pending_dir_sync: AtomicBool,
    /// os_unix.c `unixFile.inNormalWrite` (SQLITE_DEBUG): set by the SHARED -> RESERVED lock
    in_normal_write: AtomicBool,
    closed: AtomicBool,
    pragma_path: Option<PathBuf>,
    io_version: i32,
    script: Option<Arc<Mutex<TestVfsScript>>>,
    wal_index_vfs: Option<Arc<MemoryVfs>>,
    file_id: String,
    device: Option<Arc<TestDevice>>,
}

struct TestDevice {
    sector_size: AtomicI32,
    characteristics: AtomicI32,
}

impl TestDevice {
    fn new(sector_size: i32, characteristics: i32) -> Self {
        Self {
            sector_size: AtomicI32::new(sector_size),
            characteristics: AtomicI32::new(characteristics),
        }
    }
}

struct TestVfsScript {
    prefix: String,
    events: u32,
    full_fault: TestVfsFullFault,
    /// `ioerr` / `cantopenerr` counters (`Testvfs.ioerr_err`, `.cantopen_err`).
    ioerr_fault: TestVfsFullFault,
    cantopen_fault: TestVfsFullFault,
}

#[derive(Default)]
struct TestVfsFullFault {
    countdown: Option<(i32, bool)>,
    hits: u64,
}

impl TestVfsFullFault {
    /// tvfsInjectFault (test_vfs.c:253).
    fn inject(&mut self) -> bool {
        if let Some((remaining, persistent)) = &mut self.countdown {
            *remaining = remaining.saturating_sub(1);
            if *remaining == 0 || (*remaining < 0 && *persistent) {
                self.hits += 1;
                return true;
            }
        }
        false
    }
}

/// The C test VFS checks its FULL counter after a successful script callback
/// for xOpen, xWrite and xSync, even if those events are filtered out.
fn check_test_vfs_full_fault(script: &Mutex<TestVfsScript>) -> sqliters_types::Result<()> {
    let mut config = script.lock().unwrap_or_else(|error| error.into_inner());
    if config.full_fault.inject() {
        return Err(SqliteError::new(ErrorCode::Full, ErrorCode::Full.as_str()));
    }
    Ok(())
}

fn test_vfs_ioerr_fault(
    script: &Mutex<TestVfsScript>,
    event: TestVfsEvent,
    code: i32,
) -> sqliters_types::Result<()> {
    if inject_test_vfs_ioerr(script, event) {
        return Err(SqliteError::with_extended(code, ErrorCode::from_raw_primary(code).as_str()));
    }
    Ok(())
}

/// tvfsInjectIoerr (test_vfs.c): the I/O error counter, consulted only for events in the filter mask.
fn inject_test_vfs_ioerr(script: &Mutex<TestVfsScript>, event: TestVfsEvent) -> bool {
    let mut config = script.lock().unwrap_or_else(|error| error.into_inner());
    if config.events & event.mask() == 0 {
        return false;
    }
    config.ioerr_fault.inject()
}

#[derive(Clone, Copy)]
enum TestVfsEvent {
    Open,
    Sync,
    Write,
    Read,
    Sleep,
    ShmOpen,
    ShmLock,
    ShmMap,
    ShmBarrier,
    ShmUnmap,
    Truncate,
    Delete,
    Close,
    Access,
    FullPathname,
    Unlock,
    Lock,
    CheckReservedLock,
    FileControl,
}

impl TestVfsEvent {
    const EVENTS: [Self; 19] = [
        Self::Open, Self::Sync, Self::Write, Self::Read, Self::Sleep, Self::ShmOpen,
        Self::ShmLock, Self::ShmMap, Self::ShmBarrier, Self::ShmUnmap, Self::Truncate, Self::Delete,
        Self::Close, Self::Access, Self::FullPathname, Self::Unlock, Self::Lock,
        Self::CheckReservedLock, Self::FileControl,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Open => "xOpen",
            Self::Sync => "xSync",
            Self::Write => "xWrite",
            Self::Read => "xRead",
            Self::Sleep => "xSleep",
            Self::ShmOpen => "xShmOpen",
            Self::ShmLock => "xShmLock",
            Self::ShmMap => "xShmMap",
            Self::ShmBarrier => "xShmBarrier",
            Self::ShmUnmap => "xShmUnmap",
            Self::Truncate => "xTruncate",
            Self::Delete => "xDelete",
            Self::Close => "xClose",
            Self::Access => "xAccess",
            Self::FullPathname => "xFullPathname",
            Self::Unlock => "xUnlock",
            Self::Lock => "xLock",
            Self::CheckReservedLock => "xCheckReservedLock",
            Self::FileControl => "xFileControl",
        }
    }

    fn mask(self) -> u32 {
        1 << self as u8
    }

    fn call(
        self,
        script: &Mutex<TestVfsScript>,
        args: &[&str],
    ) -> sqliters_types::Result<Option<String>> {
        self.call_lent(script, args, None)
    }

    /// [`Self::call`] with the connection the pager lends to the callback (Y-13 S4): the
    /// script's `db ...` commands run on it, as C's script runs on `db` under the recursive
    /// `db->mutex` of the call that made the VFS request.
    fn call_lent(
        self,
        script: &Mutex<TestVfsScript>,
        args: &[&str],
        lent: Option<&mut dyn sqliters_types::LentSql>,
    ) -> sqliters_types::Result<Option<String>> {
        let prefix = {
            let config = script.lock().unwrap_or_else(|error| error.into_inner());
            if config.events & self.mask() == 0 || config.prefix.is_empty() {
                return Ok(None);
            }
            config.prefix.clone()
        };
        let mut words = parse_list(&prefix).unwrap_or_else(|_| vec![prefix]);
        words.push(self.name().to_owned());
        words.extend(args.iter().map(|value| (*value).to_owned()));
        let evaluated = match lent {
            Some(lent) => eval_global_lent_connection(&format_list(&words), lent),
            None => eval_global_in_active_interp(&format_list(&words)),
        };
        let Some((result, _)) = evaluated else {
            return Ok(None);
        };
        let text = match result {
            Ok(text) => text,
            Err(error) => {
                let _ = eval_global_in_active_interp(&format_list(&["bgerror", &error.err_msg()]));
                return Ok(None);
            }
        };
        const CODES: [i32; 7] = [
            ErrorCode::Error as i32,
            ErrorCode::IoErr as i32,
            ErrorCode::Locked as i32,
            ErrorCode::Busy as i32,
            ErrorCode::ReadOnly as i32,
            extended::SQLITE_READONLY_CANTINIT,
            ErrorCode::NotFound as i32,
        ];
        if text == "SQLITE_OK" {
            Ok(None)
        } else if let Some(code) = CODES.into_iter().find(|&code| sqlite_err_name(code) == text) {
            Err(SqliteError::with_extended(
                code,
                ErrorCode::from_raw_primary(code).as_str(),
            ))
        } else {
            Ok(Some(text))
        }
    }
}

impl HarnessVfsFile {
    fn file_size_with_fault(&self, hard: bool) -> sqliters_types::Result<u64> {
        let result = self.inner.file_size();
        self.counters.check_io_fault(extended::SQLITE_IOERR_FSTAT, hard)?;
        result
    }

    fn observe_wal_index(&self, shm: WalShm, simulated: bool) -> WalShm {
        let Some(script) = self.script.clone() else {
            return shm;
        };
        let name = if simulated {
            self.pragma_path.as_deref().map(Path::to_string_lossy)
                .unwrap_or_default().into_owned()
        } else {
            String::new()
        };
        let id = self.file_id.clone();
        shm.with_events(move |event| {
            let args = &[name.as_str(), id.as_str()];
            let result = match event {
                WalShmEvent::Barrier => TestVfsEvent::ShmBarrier.call(&script, args),
                WalShmEvent::Unmap if simulated => TestVfsEvent::ShmUnmap.call(&script, args),
                WalShmEvent::Lock { slot, count, kind, acquire } if simulated => {
                    let action = if acquire { "lock" } else { "unlock" };
                    let mode = match kind {
                        ShmLockKind::Shared => "shared",
                        ShmLockKind::Exclusive => "exclusive",
                    };
                    let range = format!("{slot} {count} {action} {mode}");
                    TestVfsEvent::ShmLock.call(&script, &[&name, &id, &range]).and_then(|r| {
                        test_vfs_ioerr_fault(&script, TestVfsEvent::ShmLock, ErrorCode::IoErr as i32)?;
                        Ok(r)
                    })
                }
                WalShmEvent::Map { region, write_lock } if simulated => {
                    let pos = format!("{region} {SHM_CHUNK_SIZE} {write_lock}");
                    TestVfsEvent::ShmMap.call(&script, &[&name, &id, &pos]).and_then(|r| {
                        test_vfs_ioerr_fault(&script, TestVfsEvent::ShmMap, ErrorCode::IoErr as i32)?;
                        Ok(r)
                    })
                }
                _ => return Ok(()),
            };
            result.map(|_| ())
        })
    }

    /// tvfsClose (test_vfs.c): the xClose script gets the file name and the shm id, once.
    fn fire_close_event(&self) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        if let Some(script) = &self.script {
            let name = self.pragma_path.as_deref().map(Path::to_string_lossy).unwrap_or_default();
            let _ = TestVfsEvent::Close.call(script, &[&name, &self.file_id]);
        }
    }

    fn mark_closed(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.counters
                .open_file_count
                .fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Drop for HarnessVfsFile {
    fn drop(&mut self) {
        self.fire_close_event();
        self.mark_closed();
    }
}

impl HarnessVfsFile {
    fn write_at_impl(&self, buf: &[u8], offset: u64, lent: Option<&mut dyn sqliters_types::LentSql>) -> sqliters_types::Result<()> {
        if let Some(script) = &self.script {
            let name = self.pragma_path.as_deref().map(Path::to_string_lossy).unwrap_or_default();
            let argv = [&*name, &self.file_id, &offset.to_string(), &buf.len().to_string()];
            if TestVfsEvent::Write.call_lent(script, &argv, lent)?.as_deref() == Some("SQLITE_OMIT") {
                return Ok(());
            }
            check_test_vfs_full_fault(script)?;
            test_vfs_ioerr_fault(script, TestVfsEvent::Write, ErrorCode::IoErr as i32)?;
        }
        // os_unix.c unixWrite (SQLITE_DEBUG, the reference testfixture): a normal write that covers
        // the change counter (bytes 24..27) first reads it, "SimulateIOErrorBenign(1);
        // rc = seekAndRead(pFile, 24, oldCntr, 4); SimulateIOErrorBenign(0);" - a counted
        // operation whose failure is ignored and not a hard hit
        if self.in_normal_write.load(Ordering::Acquire) && offset <= 24 && offset + buf.len() as u64 >= 27 {
            // seekAndRead(pFile, 24, oldCntr, 4): the read happens (osPread64), then the
            // simulated error replaces its result
            let mut old_counter = [0u8; 4];
            let _ = self.inner.read_at(&mut old_counter, 24);
            let _ = self.counters.check_io_fault(extended::SQLITE_IOERR_READ, false);
        }
        // unixWrite (os_unix.c:3703-3711): the write is done first; then
        // "SimulateIOError(( wrote=(-1), amt=1 )); SimulateDiskfullError(( wrote=0, amt=1 ))"
        // turn its result into an error, so the data is in the file anyway
        let written = self.inner.write_at(buf, offset);
        self.counters.check_io_fault(extended::SQLITE_IOERR_WRITE, true)?;
        self.counters.check_diskfull()?;
        written
    }

    fn truncate_impl(&self, size: u64, lent: Option<&mut dyn sqliters_types::LentSql>) -> sqliters_types::Result<()> {
        if let Some(script) = &self.script {
            let name = self.pragma_path.as_deref().map(Path::to_string_lossy).unwrap_or_default();
            TestVfsEvent::Truncate.call_lent(script, &[&name, &self.file_id], lent)?;
        }
        // os_unix.c unixTruncate: SimulateIOError( return SQLITE_IOERR_TRUNCATE; )
        self.counters.check_io_fault(extended::SQLITE_IOERR_TRUNCATE, true)?;
        self.inner.truncate(size)
    }

    fn sync_impl(&self, flags: SyncFlags, lent: Option<&mut dyn sqliters_types::LentSql>) -> sqliters_types::Result<()> {
        if let Some(script) = &self.script {
            let flags = match flags {
                SyncFlags::Normal => "normal",
                SyncFlags::Full => "full",
                SyncFlags::DataOnly => "normal|dataonly",
                SyncFlags::FullDataOnly => "full|dataonly",
            };
            let name = self.pragma_path.as_deref().map(Path::to_string_lossy).unwrap_or_default();
            TestVfsEvent::Sync.call_lent(script, &[&name, &self.file_id, flags], lent)?;
            check_test_vfs_full_fault(script)?;
        }
        // unixSync (os_unix.c:3929-3934): "SimulateDiskfullError( return SQLITE_FULL )" comes
        // before the fsync, "SimulateIOError( rc=1 )" after it
        self.counters.check_diskfull()?;
        self.inner.sync_file_only(flags)?;
        // full_fsync (os_unix.c:3804-3805) counts, then unixSync's SimulateIOError
        self.counters.sync_count.fetch_add(1, Ordering::Relaxed);
        if matches!(flags, SyncFlags::Full | SyncFlags::FullDataOnly) {
            self.counters.fullsync_count.fetch_add(1, Ordering::Relaxed);
        }
        self.counters.check_io_fault(extended::SQLITE_IOERR_FSYNC, true)?;
        // (os_unix.c:3961-3978: the directory is opened and synced only after that check)
        self.inner.sync_dir_if_pending()?;
        if self.pending_dir_sync.swap(false, Ordering::AcqRel) {
            self.counters.sync_count.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }
}

impl VfsFile for HarnessVfsFile {
    /// SQLITE_FCNTL_VFSNAME goes on to the real file.
    fn vfs_name_stack(&self) -> Option<String> {
        self.inner.vfs_name_stack()
    }

    /// SQLITE_FCNTL_TEMPFILENAME goes on to the real file as well (tvfsFileControl falls through
    /// to sqlite3OsFileControl(pReal)).
    fn temp_filename(&self) -> Option<String> {
        self.inner.temp_filename()
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> sqliters_types::Result<usize> {
        if let Some(script) = &self.script {
            let name = self.pragma_path.as_deref().map(Path::to_string_lossy).unwrap_or_default();
            TestVfsEvent::Read.call(script, &[&name, &self.file_id])?;
            test_vfs_ioerr_fault(script, TestVfsEvent::Read, ErrorCode::IoErr as i32)?;
        }
        // os_unix.c:3553-3570 (`unixRead`): if the entire read is served from `pMapRegion`,
        // `unixRead` returns SQLITE_OK before calling `seekAndRead` (`SimulateIOError`).
        let fully_mapped = self.inner.read_is_fully_mapped(offset, buf.len());
        let read = self.inner.read_at(buf, offset);
        if !fully_mapped {
            self.counters.check_io_fault(extended::SQLITE_IOERR_READ, true)?;
        }
        read
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> sqliters_types::Result<()> {
        self.write_at_impl(buf, offset, None)
    }

    fn write_at_lent(&self, buf: &[u8], offset: u64, lent: &mut dyn sqliters_types::LentSql) -> sqliters_types::Result<()> {
        self.write_at_impl(buf, offset, Some(lent))
    }

    fn truncate_lent(&self, size: u64, lent: &mut dyn sqliters_types::LentSql) -> sqliters_types::Result<()> {
        self.truncate_impl(size, Some(lent))
    }

    fn sync_lent(&self, flags: SyncFlags, lent: &mut dyn sqliters_types::LentSql) -> sqliters_types::Result<()> {
        self.sync_impl(flags, Some(lent))
    }

    fn truncate(&self, size: u64) -> sqliters_types::Result<()> {
        self.truncate_impl(size, None)
    }

    fn sync(&self, flags: SyncFlags) -> sqliters_types::Result<()> {
        self.sync_impl(flags, None)
    }

    fn file_size(&self) -> sqliters_types::Result<u64> {
        self.file_size_with_fault(true)
    }

    fn best_effort_file_size(&self) -> sqliters_types::Result<u64> {
        self.file_size_with_fault(false)
    }

    fn lock(&self, level: LockLevel) -> sqliters_types::Result<()> {
        // tvfsLock (test_vfs.c): the xLock script gets the file name and the lock level
        if let Some(script) = &self.script {
            let name = self.pragma_path.as_deref().map(Path::to_string_lossy).unwrap_or_default();
            let _ = TestVfsEvent::Lock.call(script, &[&name, &(level as i32).to_string()]);
            test_vfs_ioerr_fault(script, TestVfsEvent::Lock, extended::SQLITE_IOERR_LOCK)?;
        }
        let before = self.inner.lock_level();
        self.inner.lock(level)?;
        // os_unix.c unixLock (SQLITE_DEBUG): "if( rc==SQLITE_OK && pFile->eFileLock<=SHARED_LOCK
        // && eFileLock==RESERVED_LOCK ){ ... pFile->inNormalWrite = 1; }"
        if before <= LockLevel::Shared && level == LockLevel::Reserved {
            self.in_normal_write.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn unlock(&self, level: LockLevel) -> sqliters_types::Result<()> {
        // tvfsUnlock (test_vfs.c)
        if let Some(script) = &self.script {
            let name = self.pragma_path.as_deref().map(Path::to_string_lossy).unwrap_or_default();
            let _ = TestVfsEvent::Unlock.call(script, &[&name, &(level as i32).to_string()]);
            test_vfs_ioerr_fault(script, TestVfsEvent::Unlock, extended::SQLITE_IOERR_UNLOCK)?;
        }
        // posixUnlock: "if( pFile->eFileLock>SHARED_LOCK ){ ... pFile->inNormalWrite = 0; }"
        if self.inner.lock_level() > LockLevel::Shared {
            self.in_normal_write.store(false, Ordering::Release);
        }
        self.inner.unlock(level)
    }

    fn check_reserved_lock(&self) -> sqliters_types::Result<bool> {
        // tvfsCheckReservedLock (test_vfs.c): the script's result is ignored
        if let Some(script) = &self.script {
            let name = self.pragma_path.as_deref().map(Path::to_string_lossy).unwrap_or_default();
            let _ = TestVfsEvent::CheckReservedLock.call(script, &[&name]);
        }
        // os_unix.c unixCheckReservedLock (and the other lock styles):
        // SimulateIOError( return SQLITE_IOERR_CHECKRESERVEDLOCK; )
        self.counters.check_io_fault(extended::SQLITE_IOERR_CHECKRESERVEDLOCK, true)?;
        self.inner.check_reserved_lock()
    }

    fn lock_level(&self) -> LockLevel {
        self.inner.lock_level()
    }

    fn lock_state_for_diagnostics(&self) -> sqliters_types::Result<Option<LockLevel>> {
        self.inner.lock_state_for_diagnostics()
    }

    fn close(&mut self) -> sqliters_types::Result<()> {
        self.fire_close_event();
        let res = match Arc::get_mut(&mut self.inner) {
            Some(inner) => inner.close(),
            None => Ok(()),
        };
        self.mark_closed();
        res
    }

    fn open_wal_shm(&self) -> sqliters_types::Result<WalShm> {
        self.open_wal_shm_with_options(ShmOpenOptions::default())
    }

    fn open_wal_shm_with_options(&self, options: ShmOpenOptions) -> sqliters_types::Result<WalShm> {
        if self.io_version < 2 {
            return Err(SqliteError::with_extended(
                extended::SQLITE_IOERR_SHMOPEN,
                "disk I/O error",
            ));
        }
        if let Some(vfs) = &self.wal_index_vfs
            && let Some(path) = &self.pragma_path
        {
            if let Some(script) = &self.script {
                TestVfsEvent::ShmOpen.call(script, &[&path.to_string_lossy()])?;
                test_vfs_ioerr_fault(script, TestVfsEvent::ShmOpen, ErrorCode::IoErr as i32)?;
            }
            let index_file = vfs.open(
                Some(path),
                OpenFlags::MAIN_DB | OpenFlags::READWRITE | OpenFlags::CREATE,
            )?;
            let shm = index_file.open_wal_shm_with_options(options)?;
            return Ok(self.observe_wal_index(shm, true));
        }
        let shm = self.inner.open_wal_shm_with_options(options)?;
        Ok(self.observe_wal_index(shm, false))
    }

    fn supports_wal_shm(&self) -> bool {
        self.io_version >= 2 && self.inner.supports_wal_shm()
    }

    fn io_methods_version(&self) -> i32 {
        self.io_version
    }

    fn persist_wal_mode(&self, mode: &mut i32) -> Option<sqliters_types::Result<()>> {
        self.inner.persist_wal_mode(mode)
    }

    fn powersafe_overwrite_mode(&self, mode: &mut i32) -> Option<sqliters_types::Result<()>> {
        self.inner.powersafe_overwrite_mode(mode)
    }

    // (test_vfs.c passes file controls and xFetch/xUnfetch through to the real file)
    fn notify_sync(&self, super_journal: Option<&Path>) -> sqliters_types::Result<()> {
        self.inner.notify_sync(super_journal)
    }

    #[cfg(feature = "rbu")]
    fn file_control_rbu(
        &self,
        bridge: &Arc<sqliters_vfs::rbu_vfs::RbuVfsBridge>,
    ) -> sqliters_types::Result<()> {
        self.inner.file_control_rbu(bridge)
    }

    #[cfg(feature = "rbu")]
    fn file_control_rbucnt(
        &self,
        bridge: &Arc<sqliters_vfs::rbu_vfs::RbuVfsBridge>,
    ) -> sqliters_types::Result<()> {
        self.inner.file_control_rbucnt(bridge)
    }

    #[cfg(feature = "rbu")]
    fn file_control_zipvfs(&self) -> sqliters_types::Result<()> {
        if let Some(script) = &self.script {
            let name = self
                .pragma_path
                .as_deref()
                .map(Path::to_string_lossy)
                .unwrap_or_default();
            if TestVfsEvent::FileControl
                .call(script, &[&name, "ZIPVFS"])?
                .as_deref()
                == Some("SQLITE_OMIT")
            {
                return Ok(());
            }
        }
        self.inner.file_control_zipvfs()
    }

    fn notify_commit_phase_two(&self) -> sqliters_types::Result<()> {
        // test_vfs.c:558 (e43167d): SQLITE_FCNTL_COMMIT_PHASETWO -> "COMMIT_PHASETWO"
        if let Some(script) = &self.script {
            let name = self
                .pragma_path
                .as_deref()
                .map(Path::to_string_lossy)
                .unwrap_or_default();
            if TestVfsEvent::FileControl
                .call(script, &[&name, "COMMIT_PHASETWO"])?
                .as_deref()
                == Some("SQLITE_OMIT")
            {
                return Ok(());
            }
        }
        self.inner.notify_commit_phase_two()
    }

    fn begin_atomic_write(&self) -> sqliters_types::Result<()> {
        if let Some(script) = &self.script {
            let name = self
                .pragma_path
                .as_deref()
                .map(Path::to_string_lossy)
                .unwrap_or_default();
            if TestVfsEvent::FileControl
                .call(script, &[&name, "BEGIN_ATOMIC_WRITE"])?
                .as_deref()
                == Some("SQLITE_OMIT")
            {
                return Ok(());
            }
        }
        self.inner.begin_atomic_write()
    }

    fn commit_atomic_write(&self) -> sqliters_types::Result<()> {
        if let Some(script) = &self.script {
            let name = self
                .pragma_path
                .as_deref()
                .map(Path::to_string_lossy)
                .unwrap_or_default();
            if TestVfsEvent::FileControl
                .call(script, &[&name, "COMMIT_ATOMIC_WRITE"])?
                .as_deref()
                == Some("SQLITE_OMIT")
            {
                return Ok(());
            }
        }
        self.inner.commit_atomic_write()
    }

    fn rollback_atomic_write(&self) -> sqliters_types::Result<()> {
        if let Some(script) = &self.script {
            let name = self
                .pragma_path
                .as_deref()
                .map(Path::to_string_lossy)
                .unwrap_or_default();
            if TestVfsEvent::FileControl
                .call(script, &[&name, "ROLLBACK_ATOMIC_WRITE"])?
                .as_deref()
                == Some("SQLITE_OMIT")
            {
                return Ok(());
            }
        }
        self.inner.rollback_atomic_write()
    }

    fn has_moved(&self) -> sqliters_types::Result<bool> {
        self.inner.has_moved()
    }

    fn file_control_int(&self, op: i32, arg: &mut i32) -> Option<sqliters_types::Result<()>> {
        if let Some(script) = &self.script {
            let label = match op {
                sqliters_types::SQLITE_FCNTL_LOCK_TIMEOUT => Some("LOCK_TIMEOUT"),
                _ => None,
            };
            if let Some(label) = label {
                let name = self
                    .pragma_path
                    .as_deref()
                    .map(Path::to_string_lossy)
                    .unwrap_or_default();
                match TestVfsEvent::FileControl.call(script, &[&name, label]) {
                    Ok(Some(text)) if text == "SQLITE_OMIT" => return Some(Ok(())),
                    Ok(_) => {}
                    Err(e) if e.code == ErrorCode::NotFound => return None,
                    Err(e) => return Some(Err(e)),
                }
            }
        }
        self.inner.file_control_int(op, arg)
    }

    fn lock_readonly_wal_exclusive(&self, shm: &sqliters_vfs::shm::WalShm) -> Option<sqliters_types::Result<()>> {
        self.inner.lock_readonly_wal_exclusive(shm)
    }

    fn mmap_size(&self, new_limit: i64) -> sqliters_types::Result<Option<i64>> {
        self.inner.mmap_size(new_limit)
    }

    fn set_chunk_size(&self, size: u32) -> sqliters_types::Result<()> {
        self.inner.set_chunk_size(size)
    }

    fn size_hint(&self, size: u64) -> sqliters_types::Result<()> {
        self.inner.size_hint(size)
    }

    fn supports_fetch(&self) -> bool {
        self.inner.supports_fetch()
    }

    fn fetch(&self, offset: u64, amount: usize) -> sqliters_types::Result<Option<sqliters_vfs::FetchPage>> {
        self.inner.fetch(offset, amount)
    }

    fn supports_fetch_range(&self) -> bool {
        self.inner.supports_fetch_range()
    }

    fn fetch_range(&self, offset: u64, amount: usize) -> sqliters_types::Result<Option<sqliters_vfs::FetchRange>> {
        self.inner.fetch_range(offset, amount)
    }

    // test_vfs.c:1071-1084 (`tvfsFetch`): pass sorter range xFetch and chunk-size hints through
    // to the wrapped OS file so SQLITE_TESTCTRL_SORTER_MMAP uses mmap reads rather than xRead.
    fn supports_sorter_range(&self) -> bool {
        self.inner.supports_sorter_range()
    }

    fn set_sorter_chunk_size(&self, size: u32) -> sqliters_types::Result<()> {
        self.inner.set_sorter_chunk_size(size)
    }

    fn fetch_sorter_range(
        self: Arc<Self>,
        offset: u64,
        amount: usize,
    ) -> sqliters_types::Result<Option<sqliters_vfs::FetchRange>> {
        Arc::clone(&self.inner).fetch_sorter_range(offset, amount)
    }

    fn fetch_worker_sorter_range(
        self: Arc<Self>,
        offset: u64,
        amount: usize,
    ) -> sqliters_types::Result<Option<sqliters_vfs::FetchRange>> {
        Arc::clone(&self.inner).fetch_worker_sorter_range(offset, amount)
    }

    fn read_is_fully_mapped(&self, offset: u64, len: usize) -> bool {
        self.inner.read_is_fully_mapped(offset, len)
    }

    fn unfetch_all(&self) -> sqliters_types::Result<()> {
        self.inner.unfetch_all()
    }

    fn device_characteristics(&self) -> u32 {
        self.device.as_ref()
            .and_then(|device| u32::try_from(device.characteristics.load(Ordering::Relaxed)).ok())
            .unwrap_or_else(|| self.inner.device_characteristics())
    }

    fn sector_size(&self) -> u32 {
        self.device.as_ref()
            .and_then(|device| u32::try_from(device.sector_size.load(Ordering::Relaxed)).ok())
            .unwrap_or_else(|| self.inner.sector_size())
    }

    fn pragma_file_control(&self, name: &str, value: Option<&str>) -> sqliters_types::Result<Option<String>> {
        let Some(path) = &self.pragma_path else { return self.inner.pragma_file_control(name, value) };
        if name.eq_ignore_ascii_case("filename") {
            return Ok(Some(path.to_string_lossy().into_owned()));
        }
        if !name.eq_ignore_ascii_case("error") {
            return self.inner.pragma_file_control(name, value);
        }
        let text = value.unwrap_or_default();
        let trimmed = text.trim_start_matches(|c: char| c.is_ascii_whitespace());
        let digits = trimmed.trim_start_matches(['+', '-']);
        let digit_count = digits.bytes().take_while(u8::is_ascii_digit).count();
        let number_end = trimmed.len() - digits.len() + digit_count;
        let raw_code = trimmed[..number_end].parse::<i32>().unwrap_or(0);
        let (code, message) = if raw_code == 0 {
            (ErrorCode::Error as i32, text)
        } else {
            (raw_code, text.trim_start_matches(|c: char| c.is_ascii_digit())
                .trim_start_matches(|c: char| c.is_ascii_whitespace()))
        };
        let message = if message.is_empty() { ErrorCode::from_raw_primary(code).as_str() } else { message };
        Err(SqliteError::with_extended(code, message))
    }

    fn is_readonly(&self) -> bool {
        self.inner.is_readonly()
    }
}

impl HarnessVfs {
    fn run_delete_callback(&self, path: &Path, sync_dir: bool) -> sqliters_types::Result<()> {
        if let Some(script) = &self.script {
            let path = path.to_string_lossy();
            let sync = if sync_dir { "1" } else { "0" };
            if TestVfsEvent::Delete.call(script, &[&path, sync])?.as_deref() == Some("SQLITE_OMIT") {
                return Err(SqliteError::with_extended(-1, "unknown error"));
            }
        }
        Ok(())
    }
}

impl Vfs for HarnessVfs {
    fn name(&self) -> &str {
        self.test_name.as_deref().unwrap_or_else(|| self.inner.name())
    }

    fn lock_geometry(&self) -> LockGeometry {
        self.inner.lock_geometry()
    }

    fn max_pathname(&self) -> usize {
        self.max_pathname
    }

    fn temporary_directory_writable(&self, path: &Path) -> bool {
        // unixAccess(): SimulateIOError( return SQLITE_IOERR_ACCESS; ) - the PRAGMA reports a
        // failing xAccess as "not a writable directory"
        if self.counters.check_io_fault(extended::SQLITE_IOERR_ACCESS, true).is_err() {
            return false;
        }
        self.inner.temporary_directory_writable(path)
    }

    fn open(
        &self,
        path: Option<&Path>,
        flags: OpenFlags,
    ) -> sqliters_types::Result<Box<dyn VfsFile>> {
        let file_id = if let Some(script) = &self.script {
            let name = path.map(Path::to_string_lossy).unwrap_or_default();
            // (tvfsOpen: for the main database, the URI parameters as a list)
            let arglist = if flags.contains(OpenFlags::MAIN_DB) {
                let items: Vec<String> = sqliters_vfs::open_uri_params()
                    .into_iter()
                    .flat_map(|(k, v)| [k, v])
                    .collect();
                crate::list::format_list(&items)
            } else {
                String::new()
            };
            let id = TestVfsEvent::Open
                .call(script, &[&name, &arglist])?
                .unwrap_or_else(|| "anon".to_owned());
            // (tvfsOpen: ioerr, then cantopenerr, then fullerr)
            test_vfs_ioerr_fault(script, TestVfsEvent::Open, ErrorCode::IoErr as i32)?;
            if script.lock().unwrap_or_else(|error| error.into_inner()).cantopen_fault.inject() {
                return Err(SqliteError::new(ErrorCode::CantOpen, ErrorCode::CantOpen.as_str()));
            }
            check_test_vfs_full_fault(script)?;
            id
        } else {
            String::new()
        };
        // (os_unix.c unixOpen simulates an I/O error only in unixGetTempname, which a temporary
        // file reaches when O_TMPFILE is unavailable; the VFS opens its temporary files with
        // O_TMPFILE, so an open is not a counted operation)
        let file = self.inner.open(path, flags)?;
        self.counters
            .open_file_count
            .fetch_add(1, Ordering::Relaxed);
        if path.is_none()
            || flags.contains(OpenFlags::TEMP_DB)
            || flags.contains(OpenFlags::SUBJOURNAL)
            || flags.contains(OpenFlags::TRANSIENT_DB)
        {
            self.counters.opentemp_count.fetch_add(1, Ordering::Relaxed);
        }
        let needs_dir_sync = cfg!(unix)
            && flags.contains(OpenFlags::CREATE)
            && !flags.contains(OpenFlags::DELETEONCLOSE)
            && (flags.contains(OpenFlags::MAIN_JOURNAL)
                || flags.contains(OpenFlags::SUPER_JOURNAL)
                || flags.contains(OpenFlags::WAL));
        Ok(Box::new(HarnessVfsFile {
            inner: Arc::from(file),
            counters: Arc::clone(&self.counters),
            pending_dir_sync: AtomicBool::new(needs_dir_sync),
            in_normal_write: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            pragma_path: self.script.as_ref().and(path).map(Path::to_path_buf),
            io_version: self.io_version,
            script: self.script.clone(),
            wal_index_vfs: self.wal_index_vfs.clone(),
            file_id,
            device: self.device.clone(),
        }))
    }

    fn delete(&self, path: &Path, sync_dir: bool) -> sqliters_types::Result<()> {
        self.run_delete_callback(path, sync_dir)?;
        self.counters.check_io_fault(extended::SQLITE_IOERR_DELETE, true)?;
        let existed = path.exists();
        self.inner.delete(path, sync_dir)?;
        if cfg!(unix) && sync_dir && existed {
            self.counters.sync_count.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    fn delete_existing(&self, path: &Path, sync_dir: bool) -> sqliters_types::Result<()> {
        self.run_delete_callback(path, sync_dir)?;
        self.counters.check_io_fault(extended::SQLITE_IOERR_DELETE, true)?;
        self.inner.delete_existing(path, sync_dir)?;
        if cfg!(unix) && sync_dir {
            self.counters.sync_count.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    fn exists(&self, path: &Path) -> sqliters_types::Result<bool> {
        // tvfsAccess (test_vfs.c): the script may return an error code or a boolean
        if let Some(script) = &self.script {
            let name = path.to_string_lossy();
            if let Some(text) = TestVfsEvent::Access.call(script, &[&name, "SQLITE_ACCESS_EXISTS"])?
                && text != "SQLITE_OMIT"
                && let Ok(value) = parse_tcl_bool(&text)
            {
                return Ok(value);
            }
        }
        self.counters.check_io_fault(extended::SQLITE_IOERR_ACCESS, true)?;
        self.inner.exists(path)
    }

    fn full_pathname(&self, path: &Path) -> sqliters_types::Result<PathBuf> {
        // tvfsFullPathname (test_vfs.c)
        if let Some(script) = &self.script {
            TestVfsEvent::FullPathname.call(script, &[&path.to_string_lossy()])?;
        }
        self.inner.full_pathname(path)
    }

    fn randomness(&self, buf: &mut [u8]) {
        self.inner.randomness(buf);
    }

    fn sleep(&self, microseconds: u64) {
        if let Some(script) = &self.script {
            let _ = TestVfsEvent::Sleep.call(script, &[&microseconds.to_string()]);
        }
        self.inner.sleep(microseconds);
    }

    fn current_time_int64(&self) -> i64 {
        let seconds = self.clock_seconds.load(Ordering::Relaxed);
        if seconds == 0 {
            self.inner.current_time_int64()
        } else {
            UNIX_EPOCH_JD_MS + i64::from(seconds) * 1_000
        }
    }
}

#[derive(Default)]
struct InitWrapped {
    installed: bool,
    mem_init: bool,
    mem_fail: bool,
    mutex_init: bool,
    mutex_fail: bool,
    pcache_init: bool,
    pcache_fail: bool,
}

/// Reentrant per-database mutex for `enter_db_mutex` / `leave_db_mutex` (`test_mutex.c:425-465`).
pub(crate) struct ReentrantDbMutex {
    state: std::sync::Mutex<(Option<std::thread::ThreadId>, usize)>,
    cv: std::sync::Condvar,
}

impl ReentrantDbMutex {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new((None, 0)),
            cv: std::sync::Condvar::new(),
        }
    }

    pub(crate) fn enter(&self) {
        let me = std::thread::current().id();
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while g.0.is_some() && g.0 != Some(me) {
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        g.0 = Some(me);
        g.1 += 1;
    }

    pub(crate) fn leave(&self) {
        let me = std::thread::current().id();
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if g.0 == Some(me) && g.1 > 0 {
            g.1 -= 1;
            if g.1 == 0 {
                g.0 = None;
                self.cv.notify_one();
            }
        }
    }
}

/// Per-connection diagnostic status shared across `sqlthread spawn` workers (matching C's
/// `db->errCode` / `db->pErr` on `sqlite3*`).
#[derive(Default, Clone)]
pub(crate) struct SharedDbDiag {
    pub(crate) last_errcode: i32,
    pub(crate) last_extended_errcode: i32,
    pub(crate) last_errmsg: Option<String>,
    pub(crate) extended_result_codes: bool,
}

/// Process-shared `ptr:0x...` database and prepared-statement handle registry across
/// `sqlthread spawn` workers.
pub(crate) struct SharedDbPtrs {
    next_id: u64,
    ptrs: HashMap<String, (DbId, Arc<Connection>)>,
    mutexes: HashMap<String, Arc<ReentrantDbMutex>>,
    diags: HashMap<DbId, SharedDbDiag>,
    stmts: Arc<std::sync::Mutex<HashMap<String, StmtSlot>>>,
    next_stmt_id: Arc<std::sync::atomic::AtomicU64>,
}

impl Default for SharedDbPtrs {
    fn default() -> Self {
        Self {
            next_id: 0,
            ptrs: HashMap::new(),
            mutexes: HashMap::new(),
            diags: HashMap::new(),
            stmts: Arc::new(std::sync::Mutex::new(HashMap::new())),
            next_stmt_id: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        }
    }
}

pub struct SqliteTestHost {
    /// The script `sqlite3_test_control_fault_install` installed (`faultSimScript`).
    fault_sim_script: Option<String>,
    pub(crate) cmd_table: HashMap<String, HostCmdTarget>,
    dbs: HashMap<DbId, DbSlot>,
    ptr_to_db: HashMap<String, DbId>,
    shared_ptrs: Arc<std::sync::Mutex<SharedDbPtrs>>,
    next_db_id: u64,
    shared_stmts: Arc<std::sync::Mutex<HashMap<String, StmtSlot>>>,
    next_stmt_id: Arc<std::sync::atomic::AtomicU64>,
    is_worker: bool,
    incrblobs: HashMap<String, TclIncrblobChannel>,
    next_incrblob_id: u64,
    backups: HashMap<u64, TclBackupHandle>,
    /// sqlite3demo_superlock: the connection holding each superlock, and whether it is WAL.
    superlocks: HashMap<u64, (Connection, bool)>,
    intcks: HashMap<u64, (sqliters_core::misc_ext::intck::Intck, Arc<Connection>)>,
    experts: HashMap<u64, sqliters_core::misc_ext::expert::SqliteExpert>,
    /// `TestRecover`: `None` while the handle runs (its SQL callback is being called).
    recovers: HashMap<u64, Option<TestRecover>>,
    /// test3.c `btree_open` handles and `btree_cursor` cursors (`_btreeN`, `_btcursorN`).
    test_btrees: HashMap<u64, sqliters_btree::Btree>,
    test_btree_cursors: HashMap<u64, TestBtCursor>,
    next_test_btree_id: u64,
    /// test4.c worker threads (`A`..`Z`).
    pub(crate) test4: crate::test4::Test4Threads,
    next_backup_id: u64,
    #[cfg(feature = "snapshot")]
    snapshots: HashMap<String, sqliters_core::WalSnapshot>,
    #[cfg(feature = "snapshot")]
    next_snapshot_id: u64,
    active_evals: usize,
    default_page_size: u32,
    lock_geometry: LockGeometry,
    vfs_counters: Arc<HarnessVfsCounters>,
    clock_seconds: Arc<AtomicI32>,
    disk_vfs: Arc<dyn Vfs>,
    /// The typed handles of the `testvfs`/`devsym` VFSes (their script and device controls); which
    /// VFSes exist, and in which order, is the process-wide list of `sqliters_vfs::vfs_register`.
    named_vfs: HashMap<String, Arc<HarnessVfs>>,
    /// "apndvfs" (ext/misc/appendvfs.c), registered by `load_static_extension db appendvfs`
    apnd_vfs: Option<Arc<dyn Vfs>>,
    /// test1.c:6886 `apVfs[]`: the VFSes `vfs_unregister_all` removed, in registration-list order.
    saved_vfs: Vec<Arc<dyn Vfs>>,
    /// `sqlite3_memdebug_vfs_oom_test` (os.c:65), initially 1.
    memdebug_vfs_oom_test: i32,
    /// Buffers of the `sqlite3_malloc` / `sqlite3_realloc` Tcl commands, by pointer text.
    tcl_mallocs: HashMap<String, (Vec<u8>, sqliters_types::membudget::MemGuard)>,
    tcl_malloc_next: u64,
    sqlite_initialized: bool,
    /// test_init.c `struct Wrapped`: the mutex, memory and page cache subsystems as
    /// `sqlite3_initialize()` starts them, and which of them is made to fail.
    init_wrap: InitWrapped,
    default_uri: bool,
    pub report: TestFileReport,
    pub sqlite_test_dir: PathBuf,
    pub source_roots: Vec<PathBuf>,
    prng_state: u64,
    result_text_count: Arc<AtomicI64>,
}

pub type SharedHost = Rc<RefCell<SqliteTestHost>>;

struct Md5SumAcc(Vec<u8>);

/// `test_agg_errmsg16` (test_func.c:161-172).
struct TestAggErrmsg16;

impl WindowAggregateInstance for TestAggErrmsg16 {
    fn step(&mut self, _args: &[RuntimeValue]) -> Result<(), SqliteError> {
        Ok(())
    }

    fn finalize(&mut self) -> Result<RuntimeValue, SqliteError> {
        use sqliters_types::membudget::{Kind, charge};
        let nomem = || SqliteError::new(ErrorCode::NoMem, "out of memory");
        // sqlite3_aggregate_context(ctx, 2048)
        let _context = charge(2048, Kind::Heap).map_err(|_| nomem())?;
        // sqlite3_errmsg16(db) is "not an error" here; sqlite3_result_text16(.., SQLITE_TRANSIENT)
        // copies it (UTF-16 with its terminator)
        let text = "not an error";
        let _copy = charge((text.len() + 1) * 2, Kind::Heap).map_err(|_| nomem())?;
        Ok(RuntimeValue::plain(Value::Text(text.to_owned())))
    }
}

impl WindowAggregateInstance for Md5SumAcc {
    fn step(&mut self, args: &[RuntimeValue]) -> Result<(), SqliteError> {
        for rv in args {
            let bytes: Option<std::borrow::Cow<'_, [u8]>> = match &rv.value {
                Value::Null => None,
                Value::Integer(i) => Some(std::borrow::Cow::Owned(i.to_string().into_bytes())),
                Value::Real(r) => {
                    Some(std::borrow::Cow::Owned(format_sqlite_real(*r).into_bytes()))
                }
                Value::Text(s) => Some(std::borrow::Cow::Borrowed(s.as_bytes())),
                Value::Blob(b) | Value::RawText(b) => Some(std::borrow::Cow::Borrowed(b.as_slice())),
            };
            if let Some(b) = bytes {
                let slice = match b.iter().position(|&c| c == 0) {
                    Some(nul) => &b[..nul],
                    None => &b[..],
                };
                self.0.extend_from_slice(slice);
            }
        }
        Ok(())
    }

    fn finalize(&mut self) -> Result<RuntimeValue, SqliteError> {
        Ok(RuntimeValue::plain(Value::Text(md5_hex(&self.0))))
    }
}

const NATIVE_UTF16: TextEncoding = if cfg!(target_endian = "little") {
    TextEncoding::Utf16Le
} else {
    TextEncoding::Utf16Be
};

fn register_builtin_test_extensions(conn: &Connection, result_text_count: &Arc<AtomicI64>) {
    let _ = conn.create_aggregate_function(
        "md5sum",
        -1,
        FunctionFlags::DETERMINISTIC | FunctionFlags::INNOCUOUS,
        || Box::new(Md5SumAcc(Vec::new())),
    );
    // test_func.c:150-170 test_agg_errmsg16(): "sqlite3_aggregate_context(ctx, 2048)" (one malloc
    // that can fail) and then the text of sqlite3_errmsg16() as the result (a transient copy)
    let _ = conn.create_aggregate_function("test_agg_errmsg16", 0, FunctionFlags::NONE, || {
        Box::new(TestAggErrmsg16)
    });
    let _ = conn.register_test_fts5_sql_functions();
    let _ = conn.register_test_fts3_sql_functions(crate::list::format_list_elem);
    let _ = conn.register_test_fts5_structure();
    // test_func.c test_eval(): run an SQL statement on the connection the calling statement runs
    // on (prepare_v2, ONE step, the first column of the row, finalize). `sqlite3_get_clientdata`
    // guards against nesting; an error is reported as "sqlite3_prepare_v2() error: <errmsg>".
    {
        let nested = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _ = conn.register_scoped_scalar_function("test_eval", 1, FunctionFlags::NONE, move |args, scope| {
            if nested.load(Ordering::Relaxed) {
                return Err(SqliteError::new(ErrorCode::Error, "nested test_eval()"));
            }
            let Some(scope) = scope else {
                return Err(SqliteError::misuse("test_eval() has no SQL access here"));
            };
            let sql = args[0].value.to_text_lossy();
            nested.store(true, Ordering::Relaxed);
            let result = scope.step_first(&sql);
            nested.store(false, Ordering::Relaxed);
            let failure = match result {
                Err(e) => Some(e),
                Ok(q) => match q.step_error {
                    Some(e) => Some(e),
                    None => {
                        return Ok(RuntimeValue::plain(
                            q.rows.first().and_then(|r| r.values().first().cloned()).unwrap_or(Value::Null),
                        ));
                    }
                },
            };
            let e = failure.expect("failure set");
            // (sqlite3_result_text(...) then sqlite3_result_error_code(rc): the message stays)
            Err(SqliteError::with_extended(e.extended_code, format!("sqlite3_prepare_v2() error: {}", e.message)))
        });
    }
    // test_func.c randStr(): randstr(MIN, MAX) returns a random string of MIN..=MAX characters
    // (registered with SQLITE_UTF8 only, like every function of registerTestFunctions()).
    let _ = conn.create_scalar_function("randstr", 2, FunctionFlags::NONE, |args| {
        const Z_SRC: &[u8] =
            b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789.-!,:*^+=_|?/<> ";
        const BUF_LEN: i32 = 1000; // unsigned char zBuf[1000]
        // sqlite3_value_int(): the low 32 bits of the integer value
        let mut i_min = args[0].value.to_integer_lossy() as i32;
        i_min = i_min.clamp(0, BUF_LEN - 1);
        let mut i_max = args[1].value.to_integer_lossy() as i32;
        if i_max < i_min {
            i_max = i_min;
        }
        if i_max >= BUF_LEN {
            i_max = BUF_LEN - 1;
        }
        let mut n = i_min;
        if i_max > i_min {
            // sqlite3_randomness(sizeof(r), &r); r &= 0x7fffffff;
            let r = (sqliters_types::prng::random_u32() as i32) & 0x7fff_ffff;
            n += r % (i_max + 1 - i_min);
        }
        let mut buf = vec![0u8; n as usize];
        sqliters_types::prng::randomness(&mut buf);
        let text: String =
            buf.iter().map(|&b| char::from(Z_SRC[usize::from(b) % Z_SRC.len()])).collect();
        Ok(Value::Text(text).into())
    });
    // test_func.c test_error(): sqlite3_result_error(argv[0]); with a second argument
    // sqlite3_result_error_code(argv[1]), which replaces a NULL message with sqlite3ErrStr(rc).
    // A code <= 0 leaves isError non-positive: the statement does not fail and the result is
    // the message.
    for n_arg in [1, 2] {
        let _ = conn.create_scalar_function("test_error", n_arg, FunctionFlags::NONE, |args| {
            use sqliters_types::{ErrorCode, SqliteError, extended};
            let raw_code = args.get(1).map(|arg| arg.value.to_integer_lossy() as i32);
            let message = match (&args[0].value, raw_code) {
                (Value::Null, Some(code)) => match code {
                    extended::SQLITE_ABORT_ROLLBACK => "abort due to ROLLBACK",
                    100 => ErrorCode::Row.as_str(),
                    101 => ErrorCode::Done.as_str(),
                    _ => match code & 0xff {
                        2 | 16 | 22 | 24 | 29..=255 => "unknown error",
                        primary => ErrorCode::from_raw_primary(primary).as_str(),
                    },
                }
                .to_owned(),
                (Value::Null, None) => String::new(),
                (value, _) => {
                    let mut text = value.to_text_lossy();
                    if let Some(end) = text.find('\0') {
                        text.truncate(end);
                    }
                    text
                }
            };
            match raw_code {
                Some(code) if code <= 0 => Ok(Value::Text(message).into()),
                Some(code) => Err(SqliteError::with_extended(code, message)),
                None => Err(SqliteError::new(ErrorCode::Error, message)),
            }
        });
    }
    // test_func.c:695-697 test_decode(record), test_extract(record, field), test_zeroblob(N)
    let _ = conn.register_scoped_scalar_function("test_decode", 1, FunctionFlags::NONE, |args, scope| {
        let enc = scope.map_or(TextEncoding::Utf8, |s| s.text_encoding());
        let rec: Vec<u8> = match &args[0].value {
            Value::Blob(b) | Value::RawText(b) => b.clone(),
            Value::Text(s) => s.as_bytes().to_vec(),
            Value::Null => return Ok(Value::Text(String::new()).into()),
            other => other.to_text_lossy().into_bytes(),
        };
        if rec.is_empty() {
            return Ok(Value::Text(String::new()).into());
        }
        let vals = sqliters_types::record::decode_record_with_encoding(&rec, enc).unwrap_or_default();
        let elems: Vec<String> = vals
            .into_iter()
            .map(|v| match v {
                Value::Null => "NULL".to_owned(),
                Value::Integer(i) => i.to_string(),
                Value::Real(r) => value_to_tcl_str(&Value::Real(r), "NULL"),
                Value::Text(s) => s,
                Value::RawText(b) => String::from_utf8_lossy(&b).into_owned(),
                Value::Blob(b) => {
                    let mut out = String::with_capacity(b.len() * 2 + 3);
                    out.push_str("x'");
                    for byte in b {
                        const HEX: &[u8; 16] = b"0123456789abcdef";
                        out.push(HEX[(byte >> 4) as usize] as char);
                        out.push(HEX[(byte & 0x0f) as usize] as char);
                    }
                    out.push('\'');
                    out
                }
            })
            .collect();
        Ok(Value::Text(format_list(&elems)).into())
    });
    let _ = conn.register_scoped_scalar_function("test_extract", 2, FunctionFlags::NONE, |args, scope| {
        let enc = scope.map_or(TextEncoding::Utf8, |s| s.text_encoding());
        let rec: Vec<u8> = match &args[0].value {
            Value::Blob(b) | Value::RawText(b) => b.clone(),
            Value::Text(s) => s.as_bytes().to_vec(),
            Value::Null => return Ok(Value::Null.into()),
            other => other.to_text_lossy().into_bytes(),
        };
        let idx = args[1].value.to_integer_lossy();
        if idx < 0 || rec.is_empty() {
            return Ok(Value::Null.into());
        }
        let vals = sqliters_types::record::decode_record_with_encoding(&rec, enc).unwrap_or_default();
        Ok(vals.into_iter().nth(idx as usize).unwrap_or(Value::Null).into())
    });
    // test_func.c test_zeroblob(N): sqlite3_result_zeroblob(context, sqlite3_value_int(N)),
    // registered with SQLITE_UTF8|SQLITE_DETERMINISTIC (test_func.c:697)
    let _ = conn.create_scalar_function("test_zeroblob", 1, FunctionFlags::DETERMINISTIC, |args| {
        let n = args[0].value.to_integer_lossy() as i32;
        Ok(Value::Blob(vec![0u8; n.max(0) as usize]).into())
    });
    // test_func.c:350-420 hex_to_utf16be/hex_to_utf16le/hex_to_utf8(HEX): HEX is decoded pairwise
    // (testHexToBin; a non-hex digit counts as 0, an odd trailing digit is ignored) into N/2
    // bytes that become the text result in UTF-16BE, UTF-16LE or UTF-8 (sqlite3_result_text16be,
    // sqlite3_result_text16le, sqlite3_result_text with sqlite3_free as destructor)
    for (name, encoding) in [
        ("hex_to_utf16be", TextEncoding::Utf16Be),
        ("hex_to_utf16le", TextEncoding::Utf16Le),
        ("hex_to_utf8", TextEncoding::Utf8),
    ] {
        let _ = conn.create_scalar_function(name, 1, FunctionFlags::NONE, move |args| {
            // (sqlite3_value_text of a NULL argument is a NULL pointer: n=0, nothing decoded)
            let hex = if args[0].value.is_null() { String::new() } else { args[0].value.to_text_lossy() };
            let digit = |c: u8| match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                b'A'..=b'F' => c - b'A' + 10,
                _ => 0,
            };
            let h = hex.as_bytes();
            let bytes: Vec<u8> = (0..h.len() / 2).map(|i| (digit(h[2 * i]) << 4) | digit(h[2 * i + 1])).collect();
            Ok(RuntimeValue::with_owned_text(bytes, encoding, drop))
        });
    }
    // test_func.c test_getsubtype(V): sqlite3_result_int(context, sqlite3_value_subtype(V))
    let _ = conn.create_scalar_function("test_getsubtype", 1, FunctionFlags::NONE, |args| {
        Ok(Value::Integer(i64::from(args[0].subtype)).into())
    });
    let _ = conn.create_scalar_function("test_setsubtype", 2, FunctionFlags::RESULT_SUBTYPE, |args| {
        Ok(args[0].value.clone().with_subtype(args[1].value.to_integer_lossy() as u32))
    });
    let _ = conn.register_test_result_value_function("test_isolation", 2, test_value_isolation);
    let _ = conn.register_test_auxiliary_function("test_auxdata", -1, test_auxiliary_data);
    let _ = conn.create_scalar_function("test_frombind", -1, FunctionFlags::NONE, |args| {
        let mut mask = 0;
        for (index, value) in args.iter().take(63).enumerate() {
            if value.is_from_bind() {
                mask |= 1_i64 << index;
            }
        }
        Ok(Value::Integer(mask).into())
    });
    for (name, encoding) in [("test_destructor", TextEncoding::Utf8), ("test_destructor16", NATIVE_UTF16)] {
        let count = Arc::clone(result_text_count);
        let _ = conn.create_scalar_function(name, 1, FunctionFlags::NONE, move |args| {
            // test_func.c increments on entry, even when the input is NULL.
            count.fetch_add(1, Ordering::Relaxed);
            if args[0].value.is_null() {
                return Ok(RuntimeValue::null());
            }
            let text = args[0].value.to_text_lossy();
            let end = text.find('\0').unwrap_or(text.len());
            let mut bytes = Vec::new();
            encoding.encode_into(&text[..end], &mut bytes);
            let count = Arc::clone(&count);
            Ok(RuntimeValue::with_owned_text(bytes, encoding, move |bytes| {
                drop(bytes);
                count.fetch_sub(1, Ordering::Relaxed);
            }))
        });
    }
    let count = Arc::clone(result_text_count);
    let _ = conn.create_scalar_function("test_destructor_count", 0, FunctionFlags::NONE, move |_| {
        Ok(Value::Integer(count.load(Ordering::Relaxed)).into())
    });
}

fn test_auxiliary_data(
    args: &[RuntimeValue],
    auxiliary_data: &mut sqliters_vdbe::function_aux::FunctionAuxData<'_>,
) -> sqliters_types::Result<RuntimeValue> {
    if args.is_empty() {
        return Ok(RuntimeValue::null());
    }
    let mut report = String::with_capacity(args.len() * 2 - 1);
    for (index, arg) in args.iter().enumerate() {
        if index > 0 {
            report.push(if args[index - 1].value.is_null() { '\0' } else { ' ' });
        }
        if arg.value.is_null() {
            report.push('\0');
            continue;
        }
        let mut text = arg.value.to_text_lossy();
        if let Some(end) = text.find('\0') {
            text.truncate(end);
        }
        match auxiliary_data.get::<String>(index) {
            Some(previous) => {
                debug_assert_eq!(previous, &text);
                report.push('1');
            }
            None => report.push('0'),
        }
        auxiliary_data.set(index, text);
    }
    Ok(Value::Text(report).into())
}

fn test_value_isolation(args: &[RuntimeValue]) -> sqliters_types::Result<RuntimeValue> {
    let first = &args[0].value;
    if !first.is_null() {
        let mut input = Mem::from_value(first);
        if input.flags & MEM_BLOB != 0 {
            input.expand_blob();
            input.flags |= MEM_STR;
        } else if input.flags & MEM_STR == 0 {
            input.stringify(false);
        }
        for encoding in [NATIVE_UTF16, TextEncoding::Utf8, NATIVE_UTF16, TextEncoding::Utf8] {
            input.change_encoding(encoding as u8);
        }
    }
    Ok(args[1].clone())
}

impl SqliteTestHost {
    pub fn new_shared(file_name: &str, sqlite_test_dir: PathBuf) -> SharedHost {
        let roots = vec![sqlite_test_dir.clone()];
        Self::new_shared_with_roots(file_name, sqlite_test_dir, roots)
    }

    pub fn new_shared_with_roots(
        file_name: &str,
        sqlite_test_dir: PathBuf,
        source_roots: Vec<PathBuf>,
    ) -> SharedHost {
        let shared_ptrs = Arc::new(std::sync::Mutex::new(SharedDbPtrs::default()));
        Self::new_shared_inner(file_name, sqlite_test_dir, source_roots, true, shared_ptrs)
    }

    /// The host of an `sqlthread spawn` worker. C's VFS list (os.c `vfsList`) is one list for
    /// the whole process, seeded once by `sqlite3_os_init`: a worker joins the interpreter's
    /// process and must not reseed it (reseeding empties the list while the other threads open
    /// databases: `sqlite3_vfs_find(0)==0` is SQLITE_MISUSE, thread3.test).
    pub(crate) fn new_worker_shared(
        file_name: &str,
        sqlite_test_dir: PathBuf,
        source_roots: Vec<PathBuf>,
        shared_ptrs: Arc<std::sync::Mutex<SharedDbPtrs>>,
    ) -> SharedHost {
        Self::new_shared_inner(file_name, sqlite_test_dir, source_roots, false, shared_ptrs)
    }

    fn new_shared_inner(
        file_name: &str,
        sqlite_test_dir: PathBuf,
        source_roots: Vec<PathBuf>,
        seed_vfs: bool,
        shared_ptrs: Arc<std::sync::Mutex<SharedDbPtrs>>,
    ) -> SharedHost {
        // A SQLITE_TEST build's default VFS returns zeros from xRandomness (os_unix.c
        // unixRandomness), so testfixture's sqlite3_randomness() sequence starts the same in
        // every run; each test file starts from a fresh generator.
        sqliters_vfs::prng::set_zero_entropy(true);
        // main.mk:1865: the reference testfixture is linked with -DSQLITE_NO_SYNC=1
        #[cfg(unix)]
        sqliters_vfs::set_no_sync(true);
        // testfixture is compiled with SQLITE_ENABLE_DBPAGE_VTAB (the reference CLI is not).
        sqliters_core::set_dbpage_vtab_enabled(true);
        // ... and SQLITE_ENABLE_STMTVTAB (ext/misc/stmt.c).
        sqliters_types::set_stmtvtab_option(true);
        sqliters_types::set_bytecode_vtab_option(true);
        // ... and the remaining C testfixture compile_options (main.mk TESTFIXTURE_FLAGS / ctime.c).
        sqliters_types::set_testfixture_options(true);
        // ... and with SQLITE_ENABLE_FTS3 and SQLITE_ENABLE_FTS4 (no PARENTHESIS, no TOKENIZER).
        sqliters_types::set_fts3_options(true, false, false, true);
        sqliters_types::set_ext_options(true, true, true, true);
        // ... and SQLITE_ENABLE_GEOPOLY.
        sqliters_types::set_geopoly_option(true);
        // ... and SQLITE_ENABLE_CARRAY.
        sqliters_types::set_carray_option(true);
        // main.mk:1848: TESTFIXTURE_FLAGS has -DSQLITE_SERIES_CONSTRAINT_VERIFY=1.
        sqliters_types::set_series_constraint_verify(true);
        // ... and with SQLITE_ENABLE_PREUPDATE_HOOK and SQLITE_ENABLE_SESSION.
        sqliters_types::set_session_options(true, true);
        // SESSIONS_STRM_CHUNK_SIZE under SQLITE_TEST (sqlite3session.c:20-24)
        sqliters_core::session::set_strm_chunk_size(64);
        // (a fresh testfixture process starts with sqlite3Config.bExtraSchemaChecks on)
        sqliters_core::set_extra_schema_checks(true);
        let mut cmd_table = HashMap::with_capacity(
            DEFAULT_HOST_BUILTINS.len() + crate::test4::TEST4_BUILTINS.len() + 4,
        );
        for &(name, target) in DEFAULT_HOST_BUILTINS {
            cmd_table.insert(name.to_string(), HostCmdTarget::Builtin(target));
        }
        for &(name, target) in crate::test4::TEST4_BUILTINS {
            cmd_table.insert(name.to_string(), HostCmdTarget::Builtin(target));
        }
        if !seed_vfs {
            // test_thread.c:119: sqlthread worker interpreters register "clock_seconds".
            cmd_table.insert(
                "clock_seconds".to_string(),
                HostCmdTarget::Builtin("clock_seconds"),
            );
        }

        // (sqlite3GlobalConfig is per process in C: each test file starts with the default)
        if seed_vfs {
            sqliters_pager::set_alt_pcache(false, 0, 0, false);
        }
        sqliters_vdbe::vdbesort::set_global_pmasz(sqliters_vdbe::vdbesort::DEFAULT_PMASZ);
        sqliters_core::set_global_covering_index_scan(true);
        // the pending byte starts at its default (sqlite3PendingByte 0x40000000, sqliteInt.h);
        // only tester.tcl:102 moves it to 0x10000
        let lock_geometry = LockGeometry::PRODUCTION;
        let vfs_counters = Arc::new(HarnessVfsCounters::default());
        let clock_seconds = Arc::new(AtomicI32::new(0));
        let disk_vfs: Arc<dyn Vfs> = Arc::new(HarnessVfs {
            inner: OsVfs::with_lock_geometry(lock_geometry),
            counters: Arc::clone(&vfs_counters),
            clock_seconds: Arc::clone(&clock_seconds),
            test_name: None,
            io_version: 3,
            script: None,
            wal_index_vfs: None,
            device: None,
            max_pathname: 512,
        });

        let (shared_stmts, next_stmt_id) = {
            let sp = shared_ptrs.lock().unwrap_or_else(|e| e.into_inner());
            (Arc::clone(&sp.stmts), Arc::clone(&sp.next_stmt_id))
        };
        let host = Rc::new(RefCell::new(Self {
            fault_sim_script: None,
            cmd_table,
            dbs: HashMap::new(),
            ptr_to_db: HashMap::new(),
            shared_ptrs,
            next_db_id: 1,
            shared_stmts,
            next_stmt_id,
            is_worker: !seed_vfs,
            incrblobs: HashMap::new(),
            next_incrblob_id: 1,
            backups: HashMap::new(),
            superlocks: HashMap::new(),
            intcks: HashMap::new(),
            experts: HashMap::new(),
            recovers: HashMap::new(),
            test_btrees: HashMap::new(),
            test_btree_cursors: HashMap::new(),
            next_test_btree_id: 1,
            test4: crate::test4::Test4Threads::default(),
            next_backup_id: 1,
            #[cfg(feature = "snapshot")]
            snapshots: HashMap::new(),
            #[cfg(feature = "snapshot")]
            next_snapshot_id: 1,
            active_evals: 0,
            default_page_size: TESTFIXTURE_DEFAULT_PAGE_SIZE,
            lock_geometry,
            vfs_counters,
            clock_seconds,
            disk_vfs,
            named_vfs: HashMap::new(),
            apnd_vfs: None,
            saved_vfs: Vec::new(),
            memdebug_vfs_oom_test: 1,
            tcl_mallocs: HashMap::new(),
            tcl_malloc_next: 0x5500_0000,
            sqlite_initialized: true,
            init_wrap: InitWrapped::default(),
            default_uri: false,
            report: TestFileReport {
                file_name: file_name.to_string(),
                passed: 0,
                failed: Vec::new(),
                script_error: None,
                finished: false,
                skipped_zero_subtests: false,
                unknown_capabilities: Vec::new(),
            },
            sqlite_test_dir,
            source_roots,
            prng_state: 0x1234_5678_9abc_def0,
            result_text_count: Arc::new(AtomicI64::new(0)),
        }));
        if seed_vfs {
            host.borrow().seed_vfs_list();
        }
        host
    }

    pub fn has_db(&self, name: &str) -> bool {
        matches!(self.cmd_table.get(name), Some(HostCmdTarget::Db(_)))
    }

    pub fn open_db_count(&self) -> usize {
        self.dbs.len()
    }

    fn lock_stmts(&self) -> std::sync::MutexGuard<'_, HashMap<String, StmtSlot>> {
        self.shared_stmts.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn alloc_stmt_id(&self) -> String {
        let serial = self.next_stmt_id.fetch_add(1, Ordering::SeqCst);
        stmt_ptr_token(serial)
    }

    pub fn open_stmt_count(&self) -> usize {
        self.lock_stmts().len()
    }

    pub fn default_page_size(&self) -> u32 {
        self.default_page_size
    }

    pub fn lock_geometry(&self) -> LockGeometry {
        self.lock_geometry
    }

    pub(crate) fn open_options(&self) -> ConnectionOpenOptions {
        ConnectionOpenOptions {
            default_page_size: self.default_page_size,
            lock_geometry: self.lock_geometry,
            temp_store_memory: false,
            uri: self.default_uri,
            ..ConnectionOpenOptions::default()
        }
    }

    /// os_unix.c:8526-8536 `sqlite3_os_init` and memdb.c `sqlite3MemdbInit`: the VFSes a process
    /// starts with, registered in C's order ("unix" the default; the list is then
    /// unix memdb unix-excl unix-dotfile unix-none). The process-wide list outlives a Host, so
    /// the VFSes an earlier Host registered are dropped first.
    fn seed_vfs_list(&self) {
        for vfs in sqliters_vfs::vfs_list() {
            sqliters_vfs::vfs_unregister(vfs.name());
        }
        sqliters_vfs::vfs_register(Arc::clone(&self.disk_vfs), true);
        for name in ["unix-none", "unix-dotfile", "unix-excl"] {
            if let Some(vfs) = self.unix_family_vfs(name) {
                sqliters_vfs::vfs_register(vfs, false);
            }
        }
        sqliters_vfs::vfs_register(MemoryVfs::for_sqlite_uri("", self.lock_geometry), false);
        #[cfg(feature = "kvvfs")]
        sqliters_vfs::kvvfs::kvvfs_init();
    }

    /// sqlite3_vfs_find(0): the head of the registered list.
    pub(crate) fn disk_vfs(&self) -> Arc<dyn Vfs> {
        sqliters_vfs::vfs_find(None).unwrap_or_else(|| Arc::clone(&self.disk_vfs))
    }

    /// `sqlite3_vfs_find(zName)` for the unix VFS family of os_unix.c:8526-8536: "unix" is the
    /// default disk VFS, "unix-none", "unix-dotfile" and "unix-excl" differ in locking style.
    fn unix_family_vfs(&self, name: &str) -> Option<Arc<dyn Vfs>> {
        let style = match name {
            "unix" => return Some(Arc::clone(&self.disk_vfs)),
            "unix-none" => sqliters_vfs::UnixLockStyle::None,
            "unix-dotfile" => sqliters_vfs::UnixLockStyle::Dotfile,
            "unix-excl" => sqliters_vfs::UnixLockStyle::Excl,
            _ => return None,
        };
        Some(Arc::new(HarnessVfs {
            inner: OsVfs::with_lock_geometry(self.lock_geometry).with_lock_style(style),
            counters: Arc::clone(&self.vfs_counters),
            clock_seconds: Arc::clone(&self.clock_seconds),
            test_name: None,
            io_version: 3,
            script: None,
            wal_index_vfs: None,
            device: None,
            max_pathname: 512,
        }))
    }

    pub(crate) fn clock_seconds(&self) -> i32 {
        self.clock_seconds.load(Ordering::Relaxed)
    }

    pub(crate) fn set_clock_seconds(&self, value: &str) -> Option<()> {
        let value = value.trim_matches(|ch| matches!(ch, ' ' | '\t'..='\r'));
        let negative = value.starts_with('-');
        let digits = value.strip_prefix(['+', '-']).unwrap_or(value);
        let (digits, radix) = match digits.as_bytes() {
            [b'0', b'x' | b'X', ..] => (&digits[2..], 16),
            [b'0', b'o' | b'O', ..] => (&digits[2..], 8),
            [b'0', b'b' | b'B', ..] => (&digits[2..], 2),
            [b'0', _, ..] => (digits, 8),
            _ => (digits, 10),
        };
        if !digits.as_bytes().first()?.is_ascii_hexdigit() {
            return None;
        }
        // TCL_LINK_INT accepts a 32-bit magnitude and stores it as a signed int.
        let magnitude = u32::from_str_radix(digits, radix).ok()?;
        let seconds = if negative {
            magnitude.wrapping_neg()
        } else {
            magnitude
        };
        self.clock_seconds.store(seconds as i32, Ordering::Relaxed);
        Some(())
    }

    fn resolve_db_id(&self, raw_token: &str) -> Option<DbId> {
        let clean = raw_token.strip_prefix("::").unwrap_or(raw_token);
        if let Some(&HostCmdTarget::Db(id)) = self.cmd_table.get(clean) {
            return Some(id);
        }
        self.ptr_to_db.get(clean).copied()
    }

    pub(crate) fn register_arc_db(&mut self, conn_arc: Arc<Connection>) -> String {
        let db_id = {
            let mut sp = self.shared_ptrs.lock().unwrap_or_else(|e| e.into_inner());
            sp.next_id += 1;
            DbId(sp.next_id)
        };
        self.next_db_id = self.next_db_id.max(db_id.0 + 1);
        let ptr_token = db_ptr_token(db_id.0);
        {
            let mut sp = self.shared_ptrs.lock().unwrap_or_else(|e| e.into_inner());
            sp.ptrs.insert(ptr_token.clone(), (db_id, Arc::clone(&conn_arc)));
            sp.mutexes
                .entry(ptr_token.clone())
                .or_insert_with(|| Arc::new(ReentrantDbMutex::new()));
        }
        self.ptr_to_db.insert(ptr_token.clone(), db_id);
        self.dbs.insert(
            db_id,
            DbSlot::Present(DbHandle {
                conn: conn_arc,
                eval_statements: VecDeque::new(),
                eval_cache_limit: DEFAULT_EVAL_CACHE_LIMIT,
                last_sort: 0,
                last_step: 0,
                last_autoindex: 0,
                last_vmstep: 0,
                nullvalue: String::new(),
                extended_result_codes: false,
                last_errcode: 0,
                last_extended_errcode: 0,
                last_errmsg: None,
                cmd_registered: false,
                eval_refs: 0,
                tx_depth: 0,
                cb_meta: Rc::new(RefCell::new(DbCallbackMeta::default())),
            }),
        );
        ptr_token
    }

    #[cfg(feature = "rbu")]
    pub(crate) fn unregister_arc_db(&mut self, ptr_token: &str) {
        if let Some(db_id) = self.ptr_to_db.remove(ptr_token) {
            self.dbs.remove(&db_id);
        }
        let mut sp = self.shared_ptrs.lock().unwrap_or_else(|e| e.into_inner());
        sp.ptrs.remove(ptr_token);
        sp.mutexes.remove(ptr_token);
    }

    pub(crate) fn register_raw_stmt(&mut self, stmt: Statement) -> String {
        let col_names = stmt.column_names().to_vec();
        let id = self.alloc_stmt_id();
        self.lock_stmts().insert(
            id.clone(),
            StmtSlot::Present(Box::new(PreparedStmtRecord {
                stmt,
                owner_db_id: DbId(0),
                current_row: None,
                column_names: col_names,
            })),
        );
        id
    }

    fn import_shared_db_ptrs(&mut self, args: &[String]) {
        for arg in args {
            let clean = arg.strip_prefix("::").unwrap_or(arg);
            if !clean.starts_with("ptr:0x")
                || stmt_serial(clean).is_some()
                || self.ptr_to_db.contains_key(clean)
            {
                continue;
            }
            let found = {
                let sp = self.shared_ptrs.lock().unwrap_or_else(|e| e.into_inner());
                sp.ptrs.get(clean).map(|(id, c)| (*id, Arc::clone(c)))
            };
            if let Some((db_id, conn_arc)) = found {
                self.ptr_to_db.insert(clean.to_owned(), db_id);
                self.dbs.entry(db_id).or_insert_with(|| {
                    DbSlot::Present(DbHandle {
                        conn: conn_arc,
                        eval_statements: VecDeque::new(),
                        eval_cache_limit: DEFAULT_EVAL_CACHE_LIMIT,
                        last_sort: 0,
                        last_step: 0,
                        last_autoindex: 0,
                        last_vmstep: 0,
                        nullvalue: String::new(),
                        extended_result_codes: false,
                        last_errcode: 0,
                        last_extended_errcode: 0,
                        last_errmsg: None,
                        cmd_registered: false,
                        eval_refs: 0,
                        tx_depth: 0,
                        cb_meta: Rc::new(RefCell::new(DbCallbackMeta::default())),
                    })
                });
            }
        }
    }

    fn register_new_db(&mut self, cmd_name: String, conn: Connection) -> (DbId, String) {
        self.sqlite_initialized = true;
        register_builtin_test_extensions(&conn, &self.result_text_count);
        let db_id = {
            let mut sp = self.shared_ptrs.lock().unwrap_or_else(|e| e.into_inner());
            sp.next_id += 1;
            DbId(sp.next_id)
        };
        self.next_db_id = self.next_db_id.max(db_id.0 + 1);
        let ptr_token = db_ptr_token(db_id.0);
        let conn_arc = Arc::new(conn);
        {
            let mut sp = self.shared_ptrs.lock().unwrap_or_else(|e| e.into_inner());
            sp.ptrs.insert(ptr_token.clone(), (db_id, Arc::clone(&conn_arc)));
            sp.mutexes
                .entry(ptr_token.clone())
                .or_insert_with(|| Arc::new(ReentrantDbMutex::new()));
        }
        self.ptr_to_db.insert(ptr_token.clone(), db_id);
        self.dbs.insert(
            db_id,
            DbSlot::Present(DbHandle {
                conn: conn_arc,
                eval_statements: VecDeque::new(),
                eval_cache_limit: DEFAULT_EVAL_CACHE_LIMIT,
                last_sort: 0,
                last_step: 0,
                last_autoindex: 0,
                last_vmstep: 0,
                nullvalue: String::new(),
                extended_result_codes: false,
                last_errcode: 0,
                last_extended_errcode: 0,
                last_errmsg: None,
                cmd_registered: true,
                eval_refs: 0,
                tx_depth: 0,
                cb_meta: Rc::new(RefCell::new(DbCallbackMeta::default())),
            }),
        );
        self.cmd_table.insert(cmd_name, HostCmdTarget::Db(db_id));
        (db_id, ptr_token)
    }

    fn db_result_code(&self, db_id: DbId, code: i32, extended_code: i32) -> i32 {
        match self.dbs.get(&db_id) {
            Some(DbSlot::Present(h)) if h.extended_result_codes => extended_code,
            Some(DbSlot::Present(_)) => extended_code & 0xff,
            _ => {
                let sp = self.shared_ptrs.lock().unwrap_or_else(|e| e.into_inner());
                match sp.diags.get(&db_id) {
                    Some(d) if d.extended_result_codes => extended_code,
                    Some(_) => extended_code & 0xff,
                    None => code,
                }
            }
        }
    }

    fn db_error_message(&self, db_id: DbId) -> String {
        let sp = self.shared_ptrs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(d) = sp.diags.get(&db_id) {
            return d
                .last_errmsg
                .as_deref()
                .filter(|_| d.last_extended_errcode != 0)
                .unwrap_or_else(|| ErrorCode::from_raw_primary(d.last_extended_errcode).as_str())
                .to_owned();
        }
        drop(sp);
        match self.dbs.get(&db_id) {
            Some(DbSlot::Present(db)) => db
                .last_errmsg
                .as_deref()
                .filter(|_| db.last_extended_errcode != 0)
                .unwrap_or_else(|| ErrorCode::from_raw_primary(db.last_extended_errcode).as_str())
                .to_owned(),
            _ => ErrorCode::Ok.as_str().to_owned(),
        }
    }

    fn db_last_codes(&self, db_id: DbId) -> Option<(i32, i32)> {
        let sp = self.shared_ptrs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(d) = sp.diags.get(&db_id) {
            return Some((d.last_errcode, d.last_extended_errcode));
        }
        drop(sp);
        match self.dbs.get(&db_id) {
            Some(DbSlot::Present(db)) => Some((db.last_errcode, db.last_extended_errcode)),
            _ => None,
        }
    }

    fn set_db_error(&mut self, db_id: DbId, code: i32, extended_code: i32, msg: String) -> i32 {
        let effective = self.db_result_code(db_id, code, extended_code);
        if let Some(DbSlot::Present(h)) = self.dbs.get_mut(&db_id) {
            h.last_errcode = extended_code & 0xff;
            h.last_extended_errcode = extended_code;
            h.last_errmsg = Some(msg.clone());
        }
        let mut sp = self.shared_ptrs.lock().unwrap_or_else(|e| e.into_inner());
        let d = sp.diags.entry(db_id).or_default();
        d.last_errcode = extended_code & 0xff;
        d.last_extended_errcode = extended_code;
        d.last_errmsg = Some(msg);
        effective
    }

    fn set_db_step_status(&mut self, db_id: DbId, status_code: i32) {
        if let Some(DbSlot::Present(h)) = self.dbs.get_mut(&db_id) {
            h.last_errcode = status_code;
            h.last_extended_errcode = status_code;
        }
        let mut sp = self.shared_ptrs.lock().unwrap_or_else(|e| e.into_inner());
        let d = sp.diags.entry(db_id).or_default();
        d.last_errcode = status_code;
        d.last_extended_errcode = status_code;
    }

    fn clear_db_error(&mut self, db_id: DbId) {
        if let Some(DbSlot::Present(h)) = self.dbs.get_mut(&db_id) {
            h.last_errcode = 0;
            h.last_extended_errcode = 0;
            h.last_errmsg = None;
        }
        let mut sp = self.shared_ptrs.lock().unwrap_or_else(|e| e.into_inner());
        let d = sp.diags.entry(db_id).or_default();
        d.last_errcode = 0;
        d.last_extended_errcode = 0;
        d.last_errmsg = None;
    }


    fn next_rand(&mut self) -> u64 {
        let mut x = self.prng_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.prng_state = x;
        x
    }
}

pub(crate) fn has_host_cmd(host: &SharedHost, name: &str) -> bool {
    host.borrow().cmd_table.contains_key(name)
}

pub(crate) fn list_host_cmds(host: &SharedHost) -> Vec<String> {
    host.borrow().cmd_table.keys().cloned().collect()
}

pub(crate) fn delete_host_cmd_if_exists(host: &SharedHost, interp: &mut TclInterp, name: &str) {
    let target = host.borrow_mut().cmd_table.remove(name);
    let _interp = enter_interp_scope(interp);
    match target {
        Some(HostCmdTarget::Db(db_id)) => invoke_db_delete_hook(host, db_id),
        Some(HostCmdTarget::Backup(backup_id)) => invoke_backup_delete_hook(host, backup_id),
        Some(HostCmdTarget::Session(id)) => crate::session_cmds::destroy_session(id),
        Some(HostCmdTarget::SessionIter(id)) => crate::session_cmds::destroy_iter(id),
        Some(HostCmdTarget::Changegroup(id)) => crate::session_cmds::destroy_changegroup(id),
        Some(HostCmdTarget::Rebaser(id)) => crate::session_cmds::destroy_rebaser(id),
        Some(HostCmdTarget::Intck(id)) => {
            let ck = host.borrow_mut().intcks.remove(&id);
            if let Some((ck, conn)) = ck {
                ck.close(&conn);
            }
        }
        Some(HostCmdTarget::Expert(id)) => {
            host.borrow_mut().experts.remove(&id);
        }
        _ => {}
    }
}

pub(crate) fn register_session_cmd(host: &SharedHost, name: &str, id: u64) {
    host.borrow_mut().cmd_table.insert(name.to_owned(), HostCmdTarget::Session(id));
}

/// `sqlite3_set_errmsg(db, rc, zMsg)` for the connection behind the Tcl handle `name`
pub(crate) fn set_db_error_by_conn(host: &SharedHost, name: &str, rc: i32, z_msg: Option<String>) {
    let mut h = host.borrow_mut();
    let Some(id) = h.resolve_db_id(name) else { return };
    if rc == 0 {
        h.clear_db_error(id);
    } else {
        let msg = z_msg.unwrap_or_else(|| ErrorCode::from_raw_primary(rc).as_str().to_owned());
        h.set_db_error(id, rc, rc, msg);
    }
}

pub(crate) fn register_rebaser_cmd(host: &SharedHost, name: &str, id: u64) {
    host.borrow_mut().cmd_table.insert(name.to_owned(), HostCmdTarget::Rebaser(id));
}

pub(crate) fn register_changegroup_cmd(host: &SharedHost, name: &str, id: u64) {
    host.borrow_mut().cmd_table.insert(name.to_owned(), HostCmdTarget::Changegroup(id));
}

/// The iterator behind the command `name` (`Tcl_GetCommandInfo`)
pub(crate) fn session_iter_id(host: &SharedHost, name: &str) -> Option<u64> {
    match host.borrow().cmd_table.get(name) {
        Some(HostCmdTarget::SessionIter(id)) => Some(*id),
        _ => None,
    }
}

pub(crate) fn register_session_iter_cmd(host: &SharedHost, name: &str, id: u64) {
    host.borrow_mut().cmd_table.insert(name.to_owned(), HostCmdTarget::SessionIter(id));
}

pub(crate) fn rename_or_delete_host_cmd(
    host: &SharedHost,
    interp: &mut TclInterp,
    old: &str,
    new: &str,
) -> TclResult<()> {
    let Some(target) = host.borrow_mut().cmd_table.remove(old) else {
        return Err(TclControl::Error(format!(
            "can't rename \"{old}\": command doesn't exist"
        )));
    };
    if new.is_empty() {
        let _interp = enter_interp_scope(interp);
        match target {
            HostCmdTarget::Db(db_id) => invoke_db_delete_hook(host, db_id),
            HostCmdTarget::Backup(backup_id) => invoke_backup_delete_hook(host, backup_id),
            HostCmdTarget::Superlock(id) => {
                // (superunlock_del)
                let lock = host.borrow_mut().superlocks.remove(&id);
                if let Some((conn, wal)) = lock {
                    superunlock(conn, wal);
                }
            }
            HostCmdTarget::Intck(id) => {
                // (testIntckFree)
                let ck = host.borrow_mut().intcks.remove(&id);
                if let Some((ck, conn)) = ck {
                    ck.close(&conn);
                }
            }
            HostCmdTarget::Expert(id) => {
                host.borrow_mut().experts.remove(&id);
            }
            // (the command has no delete proc: the handle stays)
            HostCmdTarget::Recover(_) => {}
            HostCmdTarget::Session(id) => crate::session_cmds::destroy_session(id),
            HostCmdTarget::SessionIter(id) => crate::session_cmds::destroy_iter(id),
            HostCmdTarget::Changegroup(id) => crate::session_cmds::destroy_changegroup(id),
            HostCmdTarget::Rebaser(id) => crate::session_cmds::destroy_rebaser(id),
            #[cfg(feature = "rbu")]
            HostCmdTarget::Rbu(id) => crate::rbu_cmds::destroy_rbu(host, id),
            HostCmdTarget::Builtin(_) => {}
        }
    } else {
        host.borrow_mut().cmd_table.insert(new.to_string(), target);
    }
    Ok(())
}

fn invoke_backup_delete_hook(host: &SharedHost, backup_id: u64) {
    let removed = host.borrow_mut().backups.remove(&backup_id);
    if let Some(mut h) = removed
        && let Some(b) = h.backup.take()
    {
        let _ = b.finish();
    }
}

pub fn close_all_host_connections(host: &SharedHost) {
    #[cfg(feature = "rbu")]
    crate::rbu_cmds::close_all_rbu(host);
    let backup_ids: Vec<u64> = host.borrow().backups.keys().copied().collect();
    for bid in backup_ids {
        invoke_backup_delete_hook(host, bid);
    }
    let stmts: Vec<Statement> = {
        let mut h = host.borrow_mut();
        h.incrblobs.clear();
        let mut st = h.lock_stmts();
        let keys: Vec<String> = st
            .iter()
            .filter(|(_, slot)| {
                if !h.is_worker {
                    true
                } else {
                    matches!(slot, StmtSlot::Present(rec) if h.dbs.contains_key(&rec.owner_db_id))
                }
            })
            .map(|(k, _)| k.clone())
            .collect();
        let mut out = Vec::new();
        for k in keys {
            if let Some(StmtSlot::Present(rec)) = st.remove(&k) {
                out.push(rec.stmt);
            }
        }
        out
    };
    for s in stmts {
        let _ = s.finalize();
    }
    let db_entries: Vec<(String, DbId)> = {
        let h = host.borrow();
        h.cmd_table
            .iter()
            .filter_map(|(k, v)| match v {
                HostCmdTarget::Db(id) => Some((k.clone(), *id)),
                _ => None,
            })
            .collect()
    };
    for (name, id) in db_entries {
        let _ = db_close_cmd(host, &name, id);
    }
    host.borrow_mut().dbs.clear();
}

fn close_db_incrblobs(host: &SharedHost, db_id: DbId) {
    let to_close: Vec<TclIncrblobChannel> = {
        let mut h = host.borrow_mut();
        let keys: Vec<String> = h
            .incrblobs
            .iter()
            .filter(|(_, ch)| ch.owner_db_id == db_id)
            .map(|(k, _)| k.clone())
            .collect();
        keys.into_iter()
            .filter_map(|k| h.incrblobs.remove(&k))
            .collect()
    };
    for ch in to_close {
        let _ = ch.blob.close();
    }
}

pub(crate) fn has_incrblob_channel(host: &SharedHost, chan_id: &str) -> bool {
    host.borrow().incrblobs.contains_key(chan_id)
}

pub(crate) fn incrblob_eof(host: &SharedHost, chan_id: &str) -> bool {
    host.borrow()
        .incrblobs
        .get(chan_id)
        .is_some_and(|ch| ch.eof)
}

pub(crate) fn incrblob_read(
    host: &SharedHost,
    chan_id: &str,
    n_arg: Option<&str>,
    nonewline: bool,
) -> TclResult<String> {
    incrblob_flush(host, chan_id)?;
    let mut h = host.borrow_mut();
    let Some(ch) = h.incrblobs.get_mut(chan_id) else {
        return Err(TclControl::Error(format!(
            "can not find channel named \"{chan_id}\""
        )));
    };
    let blob_len = ch.blob.len();
    let avail = blob_len.saturating_sub(ch.pos);
    let to_read = if let Some(n_str) = n_arg {
        let req = parse_tcl_int(n_str).unwrap_or(0).max(0) as usize;
        if req >= avail {
            ch.eof = true;
        }
        req.min(avail)
    } else {
        ch.eof = true;
        avail
    };
    // Tcl's channel layer asks the driver for a whole buffer at a time: tclsqlite.c
    // incrblobInput() reads min(bufSize, sqlite3_blob_bytes() - iSeek) bytes, so a request
    // can fail on bytes that lie beyond the ones asked for.
    while ch.rbuf.len() < to_read {
        let fetch_at = ch.pos + ch.rbuf.len();
        let n_read = 4096.min(ch.blob.len().saturating_sub(fetch_at));
        if n_read == 0 {
            break;
        }
        let mut chunk = vec![0u8; n_read];
        ch.blob
            .read_at(&mut chunk, fetch_at)
            .map_err(|e| incrblob_read_error(chan_id, &e))?;
        ch.rbuf.extend_from_slice(&chunk);
    }
    let take = to_read.min(ch.rbuf.len());
    let buf: Vec<u8> = ch.rbuf.drain(..take).collect();
    ch.pos += take;
    let mut s: String = buf.into_iter().map(char::from).collect();
    if nonewline && s.ends_with('\n') {
        s.pop();
    }
    Ok(s)
}

/// The error of Tcl's `read` / `gets` when an incrblob channel's input fails: tclsqlite.c's
/// incrblobInput() hands the SQLite result code back as the channel's errno, and Tcl reports
/// it as `error reading "CHAN": ` followed by Tcl_ErrnoMsg() of that number.
fn incrblob_read_error(chan_id: &str, e: &SqliteError) -> TclControl {
    const TCL_ERRNO_MSG: [&str; 29] = [
        "",
        "not owner",
        "no such file or directory",
        "no such process",
        "interrupted system call",
        "I/O error",
        "no such device or address",
        "argument list too long",
        "exec format error",
        "bad file number",
        "no children",
        "resource temporarily unavailable",
        "not enough memory",
        "permission denied",
        "bad address in system call argument",
        "block device required",
        "mount device busy",
        "file already exists",
        "cross-domain link",
        "no such device",
        "not a directory",
        "illegal operation on a directory",
        "invalid argument",
        "file table overflow",
        "too many open files",
        "inappropriate device for ioctl",
        "text file or pseudo-device busy",
        "file too large",
        "no space left on device",
    ];
    let msg = TCL_ERRNO_MSG.get(e.code as usize).copied().unwrap_or("unknown error");
    TclControl::Error(format!("error reading \"{chan_id}\": {msg}"))
}

/// Tcl `gets` on an incrblob channel: the bytes up to the next newline (dropped), or to the end
/// of the blob, which then sets the channel's EOF.
pub(crate) fn incrblob_gets(host: &SharedHost, chan_id: &str) -> TclResult<(String, bool)> {
    incrblob_flush(host, chan_id)?;
    let mut h = host.borrow_mut();
    let Some(ch) = h.incrblobs.get_mut(chan_id) else {
        return Err(TclControl::Error(format!("can not find channel named \"{chan_id}\"")));
    };
    let avail = ch.blob.len().saturating_sub(ch.pos);
    let mut buf = vec![0u8; avail];
    if avail > 0 {
        ch.blob.read_at(&mut buf, ch.pos).map_err(|e| incrblob_read_error(chan_id, &e))?;
    }
    let (line, consumed, at_eof) = match buf.iter().position(|&b| b == b'\n') {
        Some(nl) => (&buf[..nl], nl + 1, false),
        None => (&buf[..], avail, true),
    };
    let text: String = line.iter().copied().map(char::from).collect();
    ch.pos += consumed;
    ch.rbuf.clear();
    if at_eof {
        ch.eof = true;
    }
    Ok((text, at_eof))
}

/// `Tcl_Flush` on an incrblob channel: the buffered output goes to `incrblobOutput()`
/// (sqlite3_blob_write). A failed write reports EIO ("error flushing ...").
pub(crate) fn incrblob_flush(host: &SharedHost, chan_id: &str) -> TclResult<()> {
    incrblob_flush_as(host, chan_id, "flushing")
}

/// `fconfigure CHAN -buffering MODE` on an incrblob channel.
pub(crate) fn incrblob_set_buffering(host: &SharedHost, chan_id: &str, mode: &str) -> TclResult<()> {
    let b = match mode {
        "full" => 0,
        "line" => 1,
        "none" => 2,
        _ => {
            return Err(TclControl::Error(format!(
                "bad value for -buffering: must be one of full, line, or none"
            )));
        }
    };
    incrblob_flush(host, chan_id)?;
    if let Some(ch) = host.borrow_mut().incrblobs.get_mut(chan_id) {
        ch.buffering = b;
    }
    Ok(())
}

fn incrblob_flush_as(host: &SharedHost, chan_id: &str, verb: &str) -> TclResult<()> {
    let mut ch = {
        let mut h = host.borrow_mut();
        let Some(ch) = h.incrblobs.get(chan_id) else {
            return Ok(());
        };
        if ch.wbuf.is_empty() {
            return Ok(());
        }
        h.incrblobs.remove(chan_id).expect("channel present")
    };
    let data = std::mem::take(&mut ch.wbuf);
    let r = ch.blob.write_at(&data, ch.wstart);
    host.borrow_mut().incrblobs.insert(chan_id.to_owned(), ch);
    r.map_err(|_| {
        TclControl::Error(format!("error {verb} \"{chan_id}\": input/output error"))
    })
}

pub(crate) fn incrblob_puts(
    host: &SharedHost,
    chan_id: &str,
    msg: &str,
    nonewline: bool,
) -> TclResult<String> {
    // (the channel is taken out of the table while the blob is written: the pre-update hook
    // the write invokes runs a Tcl script that needs the host)
    let mut ch = {
        let mut h = host.borrow_mut();
        let Some(ch) = h.incrblobs.get(chan_id) else {
            return Err(TclControl::Error(format!(
                "can not find channel named \"{chan_id}\""
            )));
        };
        if !ch.writable {
            // Tcl_WriteChars() on a channel created without TCL_WRITABLE
            return Err(TclControl::Error(format!("channel \"{chan_id}\" wasn't opened for writing")));
        }
        h.incrblobs.remove(chan_id).expect("channel present")
    };
    let mut raw: Vec<u8> = msg.chars().map(|c| (c as u32 & 0xff) as u8).collect();
    if !nonewline {
        raw.push(b'\n');
    }
    if ch.wbuf.is_empty() {
        ch.wstart = ch.pos;
    }
    ch.wbuf.extend_from_slice(&raw);
    ch.pos += raw.len();
    ch.rbuf.clear();
    let autoflush = ch.buffering == 2 || (ch.buffering == 1 && raw.contains(&b'\n'));
    host.borrow_mut().incrblobs.insert(chan_id.to_owned(), ch);
    if autoflush {
        incrblob_flush_as(host, chan_id, "writing")?;
    }
    Ok(String::new())
}

pub(crate) fn incrblob_seek(
    host: &SharedHost,
    chan_id: &str,
    args: &[String],
) -> TclResult<String> {
    incrblob_flush(host, chan_id)?;
    let mut h = host.borrow_mut();
    let Some(ch) = h.incrblobs.get_mut(chan_id) else {
        return Err(TclControl::Error(format!(
            "can not find channel named \"{chan_id}\""
        )));
    };
    let off = parse_tcl_int(&args[0])
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[0])))?;
    let blob_len = ch.blob.len() as i64;
    let base = match args.get(1).map_or("start", String::as_str) {
        "start" => 0i64,
        "current" => ch.pos as i64,
        "end" => blob_len,
        other => {
            return Err(TclControl::Error(format!(
                "bad origin \"{other}\": must be start, current, or end"
            )));
        }
    };
    let mut new_pos = base + off;
    if new_pos < 0 {
        return Err(TclControl::Error(
            "error during seek: invalid argument".to_string(),
        ));
    }
    if new_pos > blob_len {
        new_pos = blob_len;
    }
    ch.pos = new_pos as usize;
    ch.rbuf.clear();
    ch.eof = false;
    Ok(String::new())
}

pub(crate) fn incrblob_tell(host: &SharedHost, chan_id: &str) -> TclResult<String> {
    let h = host.borrow();
    let Some(ch) = h.incrblobs.get(chan_id) else {
        return Ok("-1".to_string());
    };
    Ok(ch.pos.to_string())
}

pub(crate) fn incrblob_close(host: &SharedHost, chan_id: &str) -> TclResult<String> {
    incrblob_close_in(host, chan_id, None)
}

/// [`incrblob_close`], closing the BLOB on the connection a callback runs on when `scope` is given.
fn incrblob_close_in(host: &SharedHost, chan_id: &str, scope: Option<&mut dyn ScopedScalarSql>) -> TclResult<String> {
    let flushed = incrblob_flush(host, chan_id);
    let ch_opt = host.borrow_mut().incrblobs.remove(chan_id);
    if let Some(ch) = ch_opt {
        match scope {
            Some(scope) => scope.blob_close(ch.blob),
            None => ch.blob.close(),
        }
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    }
    flushed.map(|()| String::new())
}

/// Equivalent of `DbDeleteCmd` / `delDatabaseRef` in `tclsqlite.c`:
/// detaches the Tcl command registration once without prematurely destroying
/// an in-flight `db_eval` or externally-owned `Statement` handles.
fn invoke_db_delete_hook(host: &SharedHost, db_id: DbId) {
    let (dropped_slot, dropped_shared) = {
        let mut h = host.borrow_mut();
        let should_drop = match h.dbs.get_mut(&db_id) {
            Some(DbSlot::Present(db)) => {
                db.cmd_registered = false;
                db.eval_refs == 0
            }
            Some(DbSlot::Closing {
                cmd_registered,
                eval_refs,
                ..
            }) => {
                *cmd_registered = false;
                *eval_refs == 0
            }
            None => false,
        };
        if should_drop {
            let shared_ptrs = Arc::clone(&h.shared_ptrs);
            let mut removed_shared = Vec::new();
            {
                let mut sp = shared_ptrs.lock().unwrap_or_else(|e| e.into_inner());
                let keys: Vec<String> = sp
                    .ptrs
                    .iter()
                    .filter_map(|(k, (id, _))| (*id == db_id).then(|| k.clone()))
                    .collect();
                for k in keys {
                    if let Some((_, c)) = sp.ptrs.remove(&k) {
                        removed_shared.push(c);
                    }
                }
            }
            h.ptr_to_db.retain(|_, &mut id| id != db_id);
            (h.dbs.remove(&db_id), removed_shared)
        } else {
            (None, Vec::new())
        }
    };
    drop(dropped_shared);
    drop(dropped_slot);
}

struct DbEvalScopeGuard {
    host: SharedHost,
    db_id: DbId,
}

impl DbEvalScopeGuard {
    fn enter(host: &SharedHost, db_id: DbId) -> Self {
        let mut h = host.borrow_mut();
        h.active_evals += 1;
        match h.dbs.get_mut(&db_id) {
            Some(DbSlot::Present(db)) => db.eval_refs += 1,
            Some(DbSlot::Closing { eval_refs, .. }) => *eval_refs += 1,
            None => {}
        }
        Self {
            host: Rc::clone(host),
            db_id,
        }
    }
}

impl Drop for DbEvalScopeGuard {
    fn drop(&mut self) {
        let dropped_slot = {
            let mut h = self.host.borrow_mut();
            h.active_evals = h.active_evals.saturating_sub(1);
            let should_remove = match h.dbs.get_mut(&self.db_id) {
                Some(DbSlot::Present(db)) => {
                    db.eval_refs = db.eval_refs.saturating_sub(1);
                    !db.cmd_registered && db.eval_refs == 0
                }
                Some(DbSlot::Closing {
                    cmd_registered,
                    eval_refs,
                    ..
                }) => {
                    *eval_refs = eval_refs.saturating_sub(1);
                    !*cmd_registered && *eval_refs == 0
                }
                None => false,
            };
            if should_remove {
                h.ptr_to_db.retain(|_, &mut id| id != self.db_id);
                h.dbs.remove(&self.db_id)
            } else {
                None
            }
        };
        drop(dropped_slot);
    }
}

pub(crate) fn get_pending_byte_str(host: &SharedHost) -> String {
    host.borrow()
        .lock_geometry
        .pending_byte_offset()
        .to_string()
}

pub(crate) fn set_pending_byte_str(host: &SharedHost, raw: &str) -> Result<u64, String> {
    let val =
        parse_tcl_int(raw.trim()).ok_or_else(|| format!("expected integer but got \"{raw}\""))?;
    if val <= 0 {
        return Err(format!("invalid pending byte offset: {raw}"));
    }
    let new_geom = LockGeometry::try_from_pending_byte(val as u64).map_err(|e| e.to_string())?;

    let mut h = host.borrow_mut();
    let old = h.lock_geometry.pending_byte_offset();
    if new_geom.pending_byte_offset() == old {
        return Ok(old);
    }
    // (SQLITE_TESTCTRL_PENDING_BYTE sets sqlite3PendingByte whatever is open; here the
    // connections opened from now on use it)
    h.lock_geometry = new_geom;
    h.disk_vfs = Arc::new(HarnessVfs {
        inner: OsVfs::with_lock_geometry(new_geom),
        counters: Arc::clone(&h.vfs_counters),
        clock_seconds: Arc::clone(&h.clock_seconds),
        test_name: None,
        io_version: 3,
        script: None,
        wal_index_vfs: None,
        device: None,
        max_pathname: 512,
    });
    // the registered process VFSes follow the new geometry in place (list order is kept)
    sqliters_vfs::vfs_replace(Arc::clone(&h.disk_vfs));
    for name in ["unix-none", "unix-dotfile", "unix-excl"] {
        if let Some(vfs) = h.unix_family_vfs(name) {
            sqliters_vfs::vfs_replace(vfs);
        }
    }
    sqliters_vfs::vfs_replace(MemoryVfs::for_sqlite_uri("", new_geom));
    crate::crash::rebase(Arc::clone(&h.disk_vfs) as Arc<dyn Vfs>);
    crate::crash::writecrash_rebase(Arc::clone(&h.disk_vfs) as Arc<dyn Vfs>);
    Ok(old)
}

pub(crate) fn is_vfs_counter_var(name: &str) -> bool {
    matches!(
        name,
        "sqlite_sync_count"
            | "sqlite_fullsync_count"
            | "sqlite_open_file_count"
            | "sqlite_opentemp_count"
            | "sqlite_io_error_pending"
            | "sqlite_io_error_persist"
            | "sqlite_io_error_hit"
            | "sqlite_io_error_hardhit"
            | "sqlite_diskfull_pending"
            | "sqlite_diskfull"
    )
}

pub(crate) fn get_vfs_counter_str(host: &SharedHost, name: &str) -> Option<String> {
    let h = host.borrow();
    match name {
        "sqlite_sync_count" => Some(
            h.vfs_counters
                .sync_count
                .load(Ordering::Relaxed)
                .to_string(),
        ),
        "sqlite_fullsync_count" => Some(
            h.vfs_counters
                .fullsync_count
                .load(Ordering::Relaxed)
                .to_string(),
        ),
        "sqlite_open_file_count" => Some(
            h.vfs_counters
                .open_file_count
                .load(Ordering::Relaxed)
                .to_string(),
        ),
        "sqlite_opentemp_count" => Some(
            h.vfs_counters
                .opentemp_count
                .load(Ordering::Relaxed)
                .to_string(),
        ),
        _ if name.starts_with("sqlite_io_error_") || name.starts_with("sqlite_diskfull") => h
            .vfs_counters
            .io_fault
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .counter(name)
            .map(|value| value.to_string()),
        _ => None,
    }
}

pub(crate) fn set_vfs_counter_str(host: &SharedHost, name: &str, raw: &str) -> Result<(), String> {
    let val =
        parse_tcl_int(raw.trim()).ok_or_else(|| format!("expected integer but got \"{raw}\""))?;
    let h = host.borrow();
    match name {
        "sqlite_sync_count" => h.vfs_counters.sync_count.store(val, Ordering::Relaxed),
        "sqlite_fullsync_count" => h.vfs_counters.fullsync_count.store(val, Ordering::Relaxed),
        "sqlite_open_file_count" => h.vfs_counters.open_file_count.store(val, Ordering::Relaxed),
        "sqlite_opentemp_count" => h.vfs_counters.opentemp_count.store(val, Ordering::Relaxed),
        _ => {
            if let Some(counter) = h
                .vfs_counters
                .io_fault
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .counter(name)
            {
                *counter = val;
            }
        }
    }
    Ok(())
}

pub fn bootstrap_tester(
    interp: &mut TclInterp,
    host: &SharedHost,
    temp_dir: &Path,
) -> TclResult<()> {
    // tester.tcl:102 `sqlite3_test_control_pending_byte 0x0010000` (a process starts with
    // sqlite3PendingByte = 0x40000000)
    let _ = set_pending_byte_str(host, "0x10000");
    let (preset_testdir, test_dir_str, argv0_str, open_opts, vfs) = {
        let h = host.borrow();
        let script_file = if h.report.file_name.ends_with(".test") {
            h.report.file_name.clone()
        } else {
            format!("{}.test", h.report.file_name)
        };
        let is_core_test_root = h.sqlite_test_dir.file_name().is_some_and(|n| n == "test")
            && h.sqlite_test_dir
                .parent()
                .and_then(|p| p.file_name())
                .is_some_and(|n| n == "sqlite");
        (
            is_core_test_root,
            h.sqlite_test_dir.to_string_lossy().into_owned(),
            h.sqlite_test_dir
                .join(script_file)
                .to_string_lossy()
                .into_owned(),
            h.open_options(),
            h.disk_vfs(),
        )
    };
    if preset_testdir {
        let _ = interp.set_var("testdir", test_dir_str);
    }
    let _ = interp.set_var("argv0", argv0_str);
    let _ = interp.set_var("argv", String::new());
    let _ = interp.set_var("AUTOVACUUM", "0".to_string());
    let _ = interp.set_var("TEMP_STORE", "1".to_string());
    let _ = interp.set_var("sqlite_open_file_count", "0".to_string());
    let _ = interp.set_var("sqlite_sync_count", "0".to_string());
    let _ = interp.set_var("sqlite_fullsync_count", "0".to_string());
    let _ = interp.set_var("sqlite_search_count", "0".to_string());
    let _ = interp.set_var("sqlite_fts3_enable_parentheses", "0".to_string());
    let _ = interp.set_var("sqlite_found_count", "0".to_string());
    let _ = interp.set_var("sqlite_like_count", "0".to_string());
    let _ = interp.set_var("sqlite_sort_count", "0".to_string());
    let _ = interp.set_var("sqlite3_max_blobsize", "0".to_string());
    let _ = interp.set_var("sqlite_xferopt_count", "0".to_string());
    let _ = interp.set_var("sqlite3_xferopt_count", "0".to_string());
    let _ = interp.set_var("sqlite_opentemp_count", "0".to_string());
    let _ = interp.set_var("sqlite_current_time", "0".to_string());
    let _ = interp.set_var("tcl_precision", "15".to_string());
    let _ = interp.set_var("bitmask_size", "64".to_string());
    let _ = interp.set_var("SQLITE_MAX_ATTACHED", "10".to_string());
    let _ = interp.set_var(
        "SQLITE_MAX_PAGE_SIZE",
        sqliters_types::SQLITE_MAX_PAGE_SIZE.to_string(),
    );
    link_config_vars(interp);
    for (counter, initial) in [
        ("errors", "0"),
        ("count", "0"),
        ("fail_list", ""),
        ("omit_list", ""),
        ("warn_list", ""),
    ] {
        interp.set_array_entry("TC", counter, initial.to_owned());
    }
    interp.set_array_entry("cmdlinearg", "soft-heap-limit", "0".to_string());
    interp.set_array_entry("cmdlinearg", "hard-heap-limit", "0".to_string());
    interp.set_array_entry("cmdlinearg", "maxerror", "1000".to_string());
    interp.set_array_entry("cmdlinearg", "verbose", "0".to_string());
    interp.set_array_entry("cmdlinearg", "testdir", String::new());
    let fixture_home = std::env::current_exe().ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| temp_dir.to_path_buf());
    interp.set_array_entry("cmdlinearg", "TESTFIXTURE_HOME", fixture_home.to_string_lossy().into_owned());
    // tester.tcl: `set cmdlinearg(INFO_SCRIPT) [file normalize [info script]]` while it is being
    // sourced, i.e. tester.tcl itself
    let tester_script = host.borrow().sqlite_test_dir.join("tester.tcl");
    interp.set_array_entry("cmdlinearg", "INFO_SCRIPT", tester_script.to_string_lossy().into_owned());

    // Sync `sqlite_options` with `ctime.c` (`sqlite_compileoption_used`) + `test_config.c`.
    for &(cap, default_enabled) in PHASE1_CAPABILITY_TABLE {
        let enabled = sync_capability_from_ctime(cap, default_enabled);
        interp.set_array_entry(
            "sqlite_options",
            cap,
            if enabled { "1" } else { "0" }.to_string(),
        );
    }
    // test_config.c: the entries that carry a value rather than 0/1
    interp.set_array_entry("sqlite_options", "configslower", "1.0".to_string()); // no CONFIG_SLOWDOWN_FACTOR
    interp.set_array_entry(
        "sqlite_options",
        "worker_threads",
        option_env!("SQLITE_MAX_WORKER_THREADS")
            .filter(|s| !s.is_empty())
            .unwrap_or("8")
            .to_string(),
    ); // SQLITE_MAX_WORKER_THREADS

    let db_path = temp_dir.join("test.db");
    let _ = fs::remove_file(&db_path);
    let conn = Connection::open_with_vfs_and_options(
        vfs,
        Some(&db_path),
        OpenFlags::READWRITE | OpenFlags::CREATE,
        open_opts,
    )
    .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    let _ = conn.set_working_dir(Some(temp_dir.to_path_buf()));
    let _ = conn.set_enable_test_functions(true);
    // (testfixture is built with SQLITE_ENABLE_PERCENTILE)
    let _ = conn.register_percentile_functions();

    let (_, ptr_token) = host.borrow_mut().register_new_db("db".to_string(), conn);
    // (tester.tcl opens `db` through its sqlite3 proc: "db cache size 3")
    set_tester_eval_cache(host, "db");
    let _ = interp.set_var("DB", ptr_token);

    interp.eval(TESTER_TCL_PRELUDE)?;
    // The CLI helpers of tester.tcl (shell*.test): taken from the file itself. The shell under
    // test is this build's own, `sqliters`, next to the test executable.
    // (ext/*/ scripts run with their own directory as `sqlite_test_dir`; tester.tcl is then found
    // through the source roots, where `source $testdir/tester.tcl` finds it too)
    let tester = {
        let h = host.borrow();
        std::iter::once(h.sqlite_test_dir.clone())
            .chain(h.source_roots.iter().cloned())
            .map(|d| d.join("tester.tcl"))
            .find(|p| p.is_file())
            .unwrap_or_else(|| h.sqlite_test_dir.join("tester.tcl"))
    };
    if let Ok(text) = std::fs::read_to_string(&tester) {
        for name in ["catchcmd", "catchsafecmd", "catchcmdex", "test_find_binary", "test_find_cli",
            "test_cli_invocation", "test_find_sqldiff", "do_test_with_ansi_output"]
        {
            if let Some(def) = tester_tcl_proc(&text, name) {
                interp.eval(&def)?;
            }
        }
        interp.eval(concat!(
            "proc test_binary_name {nm} {\n",
            "  if {$nm eq \"sqlite3\"} { set nm sqliters }\n",
            "  file normalize [file join $::cmdlinearg(TESTFIXTURE_HOME) $nm]\n",
            "}\n",
        ))?;
    }
    // tester.tcl ends with `source $testdir/thread_common.tcl`: thread_procs and thread_spawn.
    // Its run_thread_tests proc would hide the harness's own command, so it gets another name.
    let thread_common = host.borrow().sqlite_test_dir.join("thread_common.tcl");
    if let Ok(script) = std::fs::read_to_string(&thread_common) {
        let script = script.replace("proc run_thread_tests ", "proc tester_thread_common_run_thread_tests ");
        match interp.eval_file(&script) {
            Ok(_) | Err(TclControl::Return { .. }) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Dispatches SQLite `testfixture` / `tester.tcl` host commands in a fully re-entrant way
/// (never holding a `RefCell` borrow across `interp.eval(...)` or core engine calls).
pub fn invoke_host_cmd(
    host: &SharedHost,
    interp: &mut TclInterp,
    cmd: &str,
    args: &[String],
) -> Option<TclResult<String>> {
    let target = host.borrow().cmd_table.get(cmd).copied()?;
    match target {
        HostCmdTarget::Db(db_id) => Some(dispatch_db_method(host, interp, cmd, db_id, args)),
        HostCmdTarget::Backup(backup_id) => {
            Some(dispatch_backup_method(host, interp, cmd, backup_id, args))
        }
        HostCmdTarget::Intck(id) => Some(dispatch_intck_method(host, cmd, id, args)),
        HostCmdTarget::Expert(id) => Some(dispatch_expert_method(host, interp, cmd, id, args)),
        HostCmdTarget::Recover(id) => Some(dispatch_recover_method(host, interp, cmd, id, args)),
        HostCmdTarget::Session(id) => Some(crate::session_cmds::session_method(host, interp, cmd, id, args)),
        HostCmdTarget::SessionIter(id) => Some(crate::session_cmds::iter_method(host, interp, cmd, id, args)),
        HostCmdTarget::Rebaser(id) => Some(crate::session_cmds::rebaser_method(host, interp, cmd, id, args)),
        HostCmdTarget::Changegroup(id) => Some(crate::session_cmds::changegroup_method(host, interp, cmd, id, args)),
        #[cfg(feature = "rbu")]
        HostCmdTarget::Rbu(id) => Some(crate::rbu_cmds::rbu_method(host, interp, cmd, id, args)),
        HostCmdTarget::Superlock(id) => {
            // superunlock_cmd: no arguments; the command deletes itself
            if !args.is_empty() {
                return Some(Err(TclControl::Error(format!("wrong # args: should be \"{cmd}\""))));
            }
            let lock = {
                let mut h = host.borrow_mut();
                h.cmd_table.remove(cmd);
                h.superlocks.remove(&id)
            };
            if let Some((conn, wal)) = lock {
                superunlock(conn, wal);
            }
            Some(Ok(String::new()))
        }
        HostCmdTarget::Builtin(builtin) => {
            Some(dispatch_host_builtin(host, interp, cmd, builtin, args))
        }
    }
}

fn dispatch_host_builtin(
    host: &SharedHost,
    interp: &mut TclInterp,
    invoked_name: &str,
    builtin: &'static str,
    args: &[String],
) -> TclResult<String> {
    if !matches!(
        builtin,
        "sqlite3_step"
            | "sqlite3_column_count"
            | "sqlite3_data_count"
            | "sqlite3_column_text"
            | "sqlite3_column_int"
            | "sqlite3_column_int64"
            | "sqlite3_column_double"
            | "sqlite3_column_type"
            | "sqlite3_column_bytes"
            | "sqlite3_column_blob"
            | "sqlite3_column_name"
            | "sqlite3_column_decltype"
            | "sqlite3_column_database_name"
            | "sqlite3_column_table_name"
            | "sqlite3_column_origin_name"
            | "sqlite3_column_database_name16"
            | "sqlite3_column_table_name16"
            | "sqlite3_column_origin_name16"
            | "sqlite3_reset"
            | "sqlite3_finalize"
    ) {
        host.borrow_mut().import_shared_db_ptrs(args);
    }
    if let Some(r) = crate::printf_cmds::dispatch(builtin, args) {
        return r;
    }
    if let Some(r) = crate::test4::dispatch(host, interp, invoked_name, builtin, args) {
        return r;
    }
    match builtin {
        "sqlite3" => {
            // (tester.tcl renames the command to sqlite_orig and calls it from its own
            // sqlite3 proc: C's messages name sqlite_orig)
            let shown = if invoked_name == "sqlite3" && interp.get_var("::TC(count)").is_ok() {
                "sqlite_orig"
            } else {
                invoked_name
            };
            if let Some(usage) = tclsqlite_open_usage(shown, args)? {
                return Ok(usage);
            }
            let opened = open_db_cmd(host, interp, args)?;
            // tester.tcl's sqlite3 proc: after a new connection opens it runs
            // "[lindex $args 0] cache size 3" (the proc is not used when the command is
            // invoked as sqlite_orig)
            if invoked_name == "sqlite3" && args.len() >= 2 && !args[0].starts_with('-') {
                set_tester_eval_cache(host, &args[0]);
            }
            Ok(opened)
        }
        "sqlite3_open" | "sqlite3_open16" => cmd_api_open(host, interp, builtin == "sqlite3_open16", args),
        "sqlite3_open_v2" => cmd_api_open_v2(host, interp, args),
        "sqlite3_libversion_number" => Ok(sqliters_types::SQLITE_VERSION_NUMBER.to_string()),
        "sqlite3_global_recover" => {
            // test_global_recover (test1.c): no arguments, the result's code name
            if !args.is_empty() {
                return Err(TclControl::Error("wrong # args: should be \"sqlite3_global_recover\"".to_owned()));
            }
            #[allow(deprecated)]
            let rc = sqliters_core::global_recover();
            Ok(if rc == 0 { "SQLITE_OK".to_owned() } else { rc.to_string() })
        }
        "tcl_objproc" => {
            // test1.c runAsObjProc(): run COMMAND through its objProc interface
            if args.is_empty() {
                return Err(TclControl::Error("wrong # args: should be \"tcl_objproc COMMAND ...\"".to_owned()));
            }
            match interp.eval(&format_list(args)) {
                Err(TclControl::Error(m)) if m == format!("invalid command name \"{}\"", args[0]) => {
                    Err(TclControl::Error(format!("command not found: {}", args[0])))
                }
                other => other,
            }
        }
        "sqlite3_error_offset" => {
            if args.len() != 1 {
                return Err(TclControl::Error("wrong # args: should be \"sqlite3_error_offset DB\"".to_owned()));
            }
            Ok(c_error_offset(host, &args[0]).to_string())
        }
        "sqlite3_test_errstr" => {
            // test1.c test_errstr(): the first code (0..200) whose t1ErrorName() is the
            // argument, then sqlite3ErrStr() of it
            let name = args.first().map_or("", String::as_str);
            let code = (0..200).find(|&i| sqlite_err_name(i) == name).unwrap_or(200);
            // (sqlite3ErrStr(): codes outside aMsg[] are "unknown error")
            Ok(if (code & 0xff) <= 28 && code != 100 && code != 101 {
                ErrorCode::from_raw_primary(code).as_str()
            } else if code == 100 {
                "another row available"
            } else if code == 101 {
                "no more rows available"
            } else {
                "unknown error"
            }
            .to_string())
        }
        "sqlite3_next_stmt" => {
            if args.len() != 2 {
                return Err(TclControl::Error("wrong # args: should be \"sqlite3_next_stmt DB STMT\"".to_owned()));
            }
            let h = host.borrow();
            let Some(db_id) = h.resolve_db_id(&args[0]) else {
                return Err(TclControl::Error(format!("no such db: {}", args[0])));
            };
            // (db->pVdbe: the most recently prepared statement first)
            let mut ids: Vec<u64> = h
                .lock_stmts()
                .iter()
                .filter(|(_, slot)| matches!(slot, StmtSlot::Present(rec) if rec.owner_db_id == db_id))
                .filter_map(|(k, _)| stmt_serial(k))
                .collect();
            ids.sort_unstable_by(|a, b| b.cmp(a));
            let after = stmt_serial(&args[1]);
            let next = match after {
                None => ids.first().copied(),
                Some(cur) => ids.iter().copied().find(|&i| i < cur),
            };
            Ok(next.map_or_else(String::new, stmt_ptr_token))
        }
        "sqlite3_expired" => {
            if args.len() != 1 {
                return Err(TclControl::Error("wrong # args: should be \"sqlite3_expired <STMT>\"".to_owned()));
            }
            let h = host.borrow();
            let expired = match h.lock_stmts().get(args[0].as_str()) {
                Some(StmtSlot::Present(rec)) => rec.stmt.c_expired(),
                _ => true,
            };
            Ok(if expired { "1" } else { "0" }.to_string())
        }
        "sqlite3_set_errmsg" => {
            if args.len() != 3 {
                return Err(TclControl::Error("wrong # args: should be \"sqlite3_set_errmsg DB ERRCODE ERRMSG\"".to_owned()));
            }
            if args[0].is_empty() {
                return Ok("SQLITE_MISUSE".to_string());
            }
            let Some(db_id) = host.borrow().resolve_db_id(&args[0]) else {
                return Err(TclControl::Error(format!("no such db: {}", args[0])));
            };
            let code = parse_tcl_int(args[1].trim())
                .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[1])))? as i32;
            let msg = if args[2].is_empty() {
                ErrorCode::from_raw_primary(code & 0xff).as_str().to_string()
            } else {
                args[2].clone()
            };
            host.borrow_mut().set_db_error(db_id, code & 0xff, code, msg);
            Ok("SQLITE_OK".to_string())
        }
        "sqlite_bind" => cmd_sqlite_bind(host, interp, args),
        "sqlite3_close" | "sqlite3_close_v2" => cmd_api_close(host, interp, builtin, args),
        "sqlite3_system_errno" => {
            if args.len() != 1 {
                return Err(TclControl::Error("wrong # args: should be \"sqlite3_system_errno DB\"".to_owned()));
            }
            let id = host.borrow().resolve_db_id(&args[0]);
            Ok(id.map_or(0, |id| API_OPEN_ERRNO.with(|m| m.borrow().get(&id.0).copied().unwrap_or(0))).to_string())
        }
        "sqlite3_errmsg16" => {
            let dbn = args.first().map_or("db", String::as_str);
            // main.c sqlite3_errmsg16: "if( !db ) return (void *)outOfMem"
            let is_null = parse_tcl_int(dbn.trim()).is_some_and(|n| n == 0);
            let message = if is_null {
                ErrorCode::NoMem.as_str().to_owned()
            } else if api_handle_closed(dbn) {
                ErrorCode::Misuse.as_str().to_owned()
            } else {
                let h = host.borrow();
                h.resolve_db_id(dbn)
                    .map_or_else(|| ErrorCode::Ok.as_str().to_owned(), |id| h.db_error_message(id))
            };
            interp.last_result_is_bytearray = true;
            Ok(utf16_bytearray(&message, false))
        }
        "sqlite3_complete16" => {
            let sql = utf16_arg_text(args.first().map_or("", String::as_str), None);
            Ok(if sqliters_syntax::is_complete(&sql) { "1" } else { "0" }.to_string())
        }
        "sqlite3_prepare16" | "sqlite3_prepare16_v2" => cmd_prepare16(
            host,
            interp,
            invoked_name,
            if builtin == "sqlite3_prepare16" { PrepareMode::V1 } else { PrepareMode::V2 },
            args,
        ),
        "sqlite3_column_text16" => {
            if args.len() != 2 {
                return Err(TclControl::Error(
                    "wrong # args: should be \"sqlite3_column_text16 STMT column\"".to_string(),
                ));
            }
            let col = parse_tcl_int(args[1].trim())
                .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[1])))?;
            if args[0].is_empty() || col < 0 {
                return Ok(String::new());
            }
            let live = {
                let h = host.borrow();
                let mut st = h.lock_stmts();
                match st.get_mut(args[0].as_str()) {
                    Some(StmtSlot::Present(rec)) if rec.current_row.is_some() => {
                        rec.stmt.column_text16_terminated(col as usize)
                    }
                    _ => None,
                }
            };
            if let Some(opt_bytes) = live {
                return Ok(opt_bytes.map_or_else(String::new, |bytes| {
                    interp.last_result_is_bytearray = true;
                    bytes.into_iter().map(char::from).collect()
                }));
            }
            let text = with_current_col_value(host, args, "sqlite3_column_text16", |v| match v {
                None | Some(Value::Null) => None,
                Some(Value::Blob(b)) => Some(String::from_utf8_lossy(b).into_owned()),
                Some(val) => Some(value_to_tcl_str(val, "")),
            })?;
            Ok(text.map_or_else(String::new, |t| {
                interp.last_result_is_bytearray = true;
                utf16_bytearray(&t, true)
            }))
        }
        "sqlite3_column_bytes16" => with_current_col_value(host, args, "sqlite3_column_bytes16", |v| {
            match v {
                None | Some(Value::Null) => 0,
                Some(Value::Blob(b)) => String::from_utf8_lossy(b).encode_utf16().count() * 2,
                Some(val) => value_to_tcl_str(val, "").encode_utf16().count() * 2,
            }
            .to_string()
        }),
        "sqlite3_column_name16"
        | "sqlite3_column_decltype16"
        | "sqlite3_column_database_name16"
        | "sqlite3_column_table_name16"
        | "sqlite3_column_origin_name16" => {
            let text = if builtin == "sqlite3_column_name16" {
                let name = cmd_col_name(host, args)?;
                let in_range = args.len() == 2 && parse_tcl_int(args[1].trim()).is_some_and(|c| {
                    c >= 0 && {
                        let h = host.borrow();
                        let st = h.lock_stmts();
                        match st.get(args[0].as_str()) {
                            Some(StmtSlot::Present(rec)) => (c as usize) < rec.stmt.column_names().len(),
                            Some(StmtSlot::CheckedOut { column_names, .. }) => (c as usize) < column_names.len(),
                            None => false,
                        }
                    }
                });
                in_range.then_some(name)
            } else {
                if args.len() != 2 {
                    return Err(TclControl::Error(format!(
                        "wrong # args: should be \"{builtin} STMT column\""
                    )));
                }
                let col = parse_tcl_int(args[1].trim()).unwrap_or(-1);
                let h = host.borrow();
                let st = h.lock_stmts();
                match st.get(args[0].as_str()) {
                    Some(StmtSlot::Present(rec)) if col >= 0 => match builtin {
                        "sqlite3_column_decltype16" => rec.stmt.column_decltype(col as usize),
                        "sqlite3_column_database_name16" => rec.stmt.column_database_name(col as usize),
                        "sqlite3_column_table_name16" => rec.stmt.column_table_name(col as usize),
                        "sqlite3_column_origin_name16" => rec.stmt.column_origin_name(col as usize),
                        _ => None,
                    },
                    _ => None,
                }
            };
            Ok(text.map_or_else(String::new, |t| {
                interp.last_result_is_bytearray = true;
                utf16_bytearray(&t, true)
            }))
        }
        "run_thread_tests" => {
            if args.len() > 1 {
                return Err(TclControl::Error("wrong # args: should be \"run_thread_tests ?print_warning?\"".to_owned()));
            }
            interp.set_var("::run_thread_tests_called", "1".to_owned()).map_err(TclControl::Error)?;
            Ok("1".to_owned())
        }
        // test_mutex.c:425-465: enter_db_mutex DB / leave_db_mutex DB
        "enter_db_mutex" | "leave_db_mutex" => {
            if args.len() != 1 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} DB\""
                )));
            }
            let mtx = {
                let h = host.borrow();
                let Some(db_id) = h.resolve_db_id(&args[0]) else {
                    return Err(TclControl::Error(format!("not a database: {}", args[0])));
                };
                let ptr_token = h
                    .ptr_to_db
                    .iter()
                    .find_map(|(k, &v)| (v == db_id).then(|| k.clone()))
                    .unwrap_or_else(|| db_ptr_token(db_id.0));
                let mut sp = h.shared_ptrs.lock().unwrap_or_else(|e| e.into_inner());
                Arc::clone(
                    sp.mutexes
                        .entry(ptr_token)
                        .or_insert_with(|| Arc::new(ReentrantDbMutex::new())),
                )
            };
            if builtin == "enter_db_mutex" {
                mtx.enter();
            } else {
                mtx.leave();
            }
            Ok(String::new())
        }
        // test_thread.c:235-359: sqlthread spawn|open|id|parent
        "sqlthread" => {
            let Some(method) = args.first().map(String::as_str) else {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} SUB-COMMAND\""
                )));
            };
            match method {
                "spawn" => {
                    if args.len() < 3 {
                        return Err(TclControl::Error(
                            "wrong # args: should be \"sqlthread spawn VARNAME SCRIPT\"".to_owned(),
                        ));
                    }
                    let (sqlite_test_dir, roots, pending_byte, shared_ptrs) = {
                        let host = host.borrow();
                        (
                            host.sqlite_test_dir.clone(),
                            host.source_roots.clone(),
                            host.lock_geometry.pending_byte_offset(),
                            Arc::clone(&host.shared_ptrs),
                        )
                    };
                    interp.spawn_sql_thread(
                        args[1].clone(),
                        args[2].clone(),
                        sqlite_test_dir,
                        roots,
                        pending_byte,
                        shared_ptrs,
                    )
                }
                "open" => {
                    if args.len() < 2 {
                        return Err(TclControl::Error(
                            "wrong # args: should be \"sqlthread open DBNAME\"".to_owned(),
                        ));
                    }
                    let ptr = cmd_api_open(host, interp, false, &[args[1].clone()])?;
                    if let Ok((_, conn, _)) = resolve_db_conn_and_cmd_name(host, &ptr) {
                        // test_thread.c:255-285: xBusy sleeps 50ms and retries.
                        let _ = conn.busy_handler(Some(Box::new(|_| {
                            std::thread::sleep(std::time::Duration::from_millis(50));
                            true
                        })));
                    }
                    Ok(ptr)
                }
                "id" => {
                    // test_thread.c:300-310: Tcl_GetCurrentThread() as integer.
                    static NEXT_TID: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(1);
                    thread_local! {
                        static THREAD_NUM: u64 = NEXT_TID.fetch_add(1, Ordering::Relaxed);
                    }
                    let id = THREAD_NUM.with(|&n| n);
                    Ok(id.to_string())
                }
                "parent" => {
                    if args.len() < 2 {
                        return Err(TclControl::Error(
                            "wrong # args: should be \"sqlthread parent SCRIPT\"".to_owned(),
                        ));
                    }
                    Ok(String::new())
                }
                _ => Err(TclControl::Error(format!(
                    "bad sub-command \"{method}\": must be parent, spawn, open, or id"
                ))),
            }
        }
        #[cfg(feature = "sqllog")]
        "sqlite3_config_sqllog" => {
            if !args.is_empty() {
                return Err(TclControl::Error(
                    "wrong # args: should be \"sqlite3_config_sqllog\"".to_owned(),
                ));
            }
            sync_sqllog_from_tcl_env(interp);
            Ok(String::new())
        }
        "sqlite3_initialize" | "sqlite3_shutdown" => {
            if !args.is_empty() {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name}\""
                )));
            }
            if invoked_name == "sqlite3_shutdown" {
                let mut h = host.borrow_mut();
                // sqlite3_shutdown(): each initialized subsystem is shut down (wrMemShutdown,
                // wrMutexEnd, wrPCacheShutdown clear their flag)
                h.sqlite_initialized = false;
                h.init_wrap.mutex_init = false;
                h.init_wrap.mem_init = false;
                h.init_wrap.pcache_init = false;
                #[cfg(feature = "sqllog")]
                sqliters_core::sqllog::disable();
                return Ok("SQLITE_OK".to_owned());
            }
            #[cfg(feature = "sqllog")]
            sync_sqllog_from_tcl_env(interp);
            let mut h = host.borrow_mut();
            if h.sqlite_initialized {
                return Ok("SQLITE_OK".to_owned());
            }
            // main.c sqlite3_initialize(): sqlite3MutexInit, sqlite3MallocInit, then
            // sqlite3PcacheInitialize; each is skipped once initialized and the first failure
            // is returned with the later ones not started
            let w = &mut h.init_wrap;
            let (mutex_fail, mem_fail, pcache_fail) = if w.installed {
                (w.mutex_fail, w.mem_fail, w.pcache_fail)
            } else {
                (false, false, false)
            };
            if !w.mutex_init {
                if mutex_fail {
                    return Ok("SQLITE_ERROR".to_owned());
                }
                w.mutex_init = true;
            }
            if !w.mem_init {
                if mem_fail {
                    return Ok("SQLITE_ERROR".to_owned());
                }
                if sqliters_types::membudget::init_heap().is_err() {
                    return Ok("SQLITE_NOMEM".to_owned());
                }
                w.mem_init = true;
            }
            if !w.pcache_init {
                if pcache_fail {
                    return Ok("SQLITE_ERROR".to_owned());
                }
                w.pcache_init = true;
            }
            h.sqlite_initialized = true;
            Ok("SQLITE_OK".to_owned())
        }
        "init_wrapper_install" => {
            // test_init.c installInitWrappers() + init_wrapper_install(): the library is shut
            // down and every subsystem is wrapped; the arguments name the ones that fail
            let mut h = host.borrow_mut();
            h.init_wrap = InitWrapped { installed: true, ..InitWrapped::default() };
            h.sqlite_initialized = false;
            for a in args {
                match a.as_str() {
                    "mem" => h.init_wrap.mem_fail = true,
                    "mutex" => h.init_wrap.mutex_fail = true,
                    "pcache" => h.init_wrap.pcache_fail = true,
                    z => return Err(TclControl::Error(format!("Unknown argument: \"{z}\""))),
                }
            }
            Ok(String::new())
        }
        "init_wrapper_uninstall" | "init_wrapper_clear" | "init_wrapper_query" => {
            if !args.is_empty() {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} \"")));
            }
            let mut h = host.borrow_mut();
            match invoked_name {
                "init_wrapper_uninstall" => {
                    h.sqlite_initialized = false;
                    h.init_wrap.installed = false;
                    h.init_wrap.mutex_init = false;
                    h.init_wrap.mem_init = false;
                    h.init_wrap.pcache_init = false;
                    Ok(String::new())
                }
                "init_wrapper_clear" => {
                    h.init_wrap.mutex_fail = false;
                    h.init_wrap.mem_fail = false;
                    h.init_wrap.pcache_fail = false;
                    Ok(String::new())
                }
                _ => {
                    let w = &h.init_wrap;
                    let mut l = Vec::new();
                    if w.mutex_init {
                        l.push("mutex");
                    }
                    if w.mem_init {
                        l.push("mem");
                    }
                    if w.pcache_init {
                        l.push("pcache");
                    }
                    Ok(l.join(" "))
                }
            }
        }
        "sqlite3_config" => {
            // test_mutex.c test_config(): singlethread / multithread / serialized or an integer;
            // sqlite3_config() is SQLITE_MISUSE while the library is initialized (the threading
            // mode has no further effect on this harness)
            let [option] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} \"")));
            };
            let known = ["singlethread", "multithread", "serialized"];
            if !known.contains(&option.as_str()) && parse_tcl_int(option.trim()).is_none() {
                return Err(TclControl::Error(format!(
                    "bad flag \"{option}\": must be singlethread, multithread, or serialized"
                )));
            }
            if host.borrow().sqlite_initialized {
                return Ok("SQLITE_MISUSE".to_owned());
            }
            // main.c:470-495: the three options set bCoreMutex/bFullMutex
            match option.as_str() {
                "singlethread" => sqliters_core::ThreadingMode::set_global(sqliters_core::ThreadingMode::SingleThread),
                "multithread" => sqliters_core::ThreadingMode::set_global(sqliters_core::ThreadingMode::MultiThread),
                "serialized" => sqliters_core::ThreadingMode::set_global(sqliters_core::ThreadingMode::Serialized),
                _ => {}
            }
            Ok("SQLITE_OK".to_owned())
        }
        "sorter_test_fakeheap" => {
            // test1.c: sets or clears sqlite3GlobalConfig.pHeap, which the 3.54 sorter does not
            // read
            let [flag] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} BOOL\"")));
            };
            parse_tcl_bool(flag).map_err(TclControl::Error)?;
            Ok(String::new())
        }
        "sorter_test_sort4_helper" => cmd_sorter_test_sort4_helper(host, args),
        "sqlite3_intck" => cmd_sqlite3_intck(host, args),
        "sqlite3_expert_new" => cmd_sqlite3_expert_new(host, interp, args),
        "session_cmd" => crate::session_cmds::dispatch_builtin(host, interp, invoked_name, args),
        #[cfg(feature = "rbu")]
        "rbu_cmd" => crate::rbu_cmds::dispatch_builtin(host, interp, invoked_name, args),
        "sqlite3_recover_init" | "sqlite3_recover_init_sql" => cmd_sqlite3_recover_init(host, invoked_name, args),
        "sqlite3_dbdata_init" => cmd_sqlite3_dbdata_init(host, invoked_name, args),
        "create_null_module" => {
            // test1.c `create_null_module DB NAME`: sqlite3_create_module(db, zName, 0, 0)
            let [db, name] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} DB DBNAME\"")));
            };
            let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)?;
            let _ = conn.unregister_module(name);
            Ok(String::new())
        }
        "sqlite3_auto_extension_sqr" | "sqlite3_auto_extension_cube" | "sqlite3_auto_extension_broken" => {
            // test_autoext.c: sqlite3_auto_extension(sqr_init / cube_init / broken_init)
            let ext = test_auto_extension(invoked_name.rsplit('_').next().unwrap_or(""));
            Ok(sqliters_core::auto_extension(&ext).to_string())
        }
        "sqlite3_cancel_auto_extension_sqr"
        | "sqlite3_cancel_auto_extension_cube"
        | "sqlite3_cancel_auto_extension_broken" => {
            let ext = test_auto_extension(invoked_name.rsplit('_').next().unwrap_or(""));
            Ok(sqliters_core::cancel_auto_extension(&ext).to_string())
        }
        "sqlite3_reset_auto_extension" => {
            sqliters_core::reset_auto_extension();
            Ok(String::new())
        }
        "test_do_intck" => cmd_test_do_intck(host, args),
        "sqlite3_config_cis" => {
            // test_malloc.c test_config_cis(): sqlite3_config(SQLITE_CONFIG_COVERING_INDEX_SCAN, B)
            let [flag] = args else {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} BOOL\""
                )));
            };
            let on = parse_tcl_bool(flag).map_err(TclControl::Error)?;
            if host.borrow().sqlite_initialized {
                return Ok("SQLITE_MISUSE".to_owned());
            }
            sqliters_core::set_global_covering_index_scan(on);
            Ok("SQLITE_OK".to_owned())
        }
        "sqlite3_config_pmasz" => {
            // test_malloc.c test_config_pmasz(): sqlite3_config(SQLITE_CONFIG_PMASZ, N)
            let [size] = args else {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} BOOL\""
                )));
            };
            let n = parse_tcl_int(size.trim())
                .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{size}\"")))?;
            if host.borrow().sqlite_initialized {
                return Ok("SQLITE_MISUSE".to_owned());
            }
            sqliters_vdbe::vdbesort::set_global_pmasz(n as i32 as u32);
            Ok("SQLITE_OK".to_owned())
        }
        "sqlite3_config_uri" => {
            let [setting] = args else {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} BOOL\""
                )));
            };
            let enabled = parse_tcl_bool(setting).map_err(TclControl::Error)?;
            let mut host = host.borrow_mut();
            if host.sqlite_initialized {
                return Ok("SQLITE_MISUSE".to_owned());
            }
            host.default_uri = enabled;
            Ok("SQLITE_OK".to_owned())
        }
        "sqlite3_simulate_device" => cmd_simulate_device(host, args),
        "sqlite3_crash_enable" => cmd_crash_enable(host, invoked_name, args),
        "sqlite3_crashparams" => cmd_crashparams(args),
        "sqlite3_crash_on_write" => {
            // test6.c writeCrashObjCmd -> devsym_crash_on_write()
            let [n_write] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} NWRITE\"")));
            };
            let n_write = parse_tcl_int(n_write)
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{n_write}\"")))?;
            let h = host.borrow_mut();
            let orig = h.disk_vfs();
            if crate::crash::crash_on_write(n_write, || orig)
                && let Some(vfs) = crate::crash::writecrash_current()
            {
                sqliters_vfs::vfs_register(vfs, false);
            }
            Ok(String::new())
        }
        "sqlite3_crash_now" => {
            // test6.c crashNowCmd: writeListSync(0, 1) never returns
            if !args.is_empty() {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name}\"")));
            }
            crate::crash::crash_now();
            Ok(String::new())
        }
        "unregister_devsim" => {
            // test6.c dsUnregisterObjCmd -> devsym_unregister(): sqlite3_vfs_unregister() of the
            // devsym VFS (open connections keep using it); its device settings go back to 0
            if !args.is_empty() {
                return Err(TclControl::Error("wrong # args: should be \"unregister_devsim\"".to_owned()));
            }
            let mut h = host.borrow_mut();
            h.named_vfs.remove("devsym");
            sqliters_vfs::vfs_unregister("devsym");
            sqliters_vfs::vfs_unregister("writecrash");
            crate::crash::writecrash_unregister();
            Ok(String::new())
        }
        "test_sqlite3_log" => cmd_test_sqlite3_log(host, invoked_name, args),
        command @ ("test_wal_recovery_alloc_fail" | "test_wal_checkpoint_alloc_fail") => {
            use sqliters_types::test_diagnostics::{WalAllocationSite, configure_wal_allocation_fault};
            let [armed] = args else {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} BOOLEAN\""
                )));
            };
            let armed = parse_tcl_bool(armed).map_err(TclControl::Error)?;
            let site = if command == "test_wal_recovery_alloc_fail" {
                WalAllocationSite::ReadOnlyRecovery
            } else {
                WalAllocationSite::CheckpointIndex
            };
            let hit = configure_wal_allocation_fault(site, armed);
            Ok(u8::from(hit).to_string())
        }
        "do_test" => cmd_do_test(host, interp, args),
        "set_test_counter" => cmd_set_test_counter(interp, args),
        "source" => cmd_source(host, interp, args),
        "ifcapable" => cmd_ifcapable(host, interp, args),
        "capable" => eval_capable_expr(host, interp, args.first().map_or("1", String::as_str))
            .map(|b| if b { "1" } else { "0" }.to_string()),
        "reset_db" => cmd_reset_db(host, interp),
        // test1.c extra_schema_checks: sqlite3_test_control(SQLITE_TESTCTRL_EXTRA_SCHEMA_CHECKS)
        // test1.c test_sleep: sqlite3_sleep(ms) -> sqlite3OsSleep(pVfs, ms<0 ? 0 : 1000*ms)/1000;
        // unixSleep returns the microseconds it was asked to sleep
        "sqlite3_sleep" => {
            if args.len() != 1 {
                return Err(TclControl::Error(
                    "wrong # args: should be \"sqlite3_sleep MILLISECONDS\"".to_string(),
                ));
            }
            let ms = crate::expr::parse_tcl_int(args[0].trim())
                .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[0])))?;
            // (main.c sqlite3_sleep: "pVfs = sqlite3_vfs_find(0); if( pVfs==0 ) return 0;")
            if sqliters_vfs::vfs_find(None).is_none() {
                return Ok("0".to_string());
            }
            let ms = ms.clamp(0, i64::from(i32::MAX / 1000));
            std::thread::sleep(std::time::Duration::from_millis(ms as u64));
            Ok(ms.to_string())
        }
        // test2.c faultInstallCmd: SQLITE_TESTCTRL_FAULT_INSTALL sets the callback and returns
        // sqlite3FaultSim(0) - the callback called with 0, or 0 when it was removed
        "sqlite3_test_control_fault_install" => {
            if args.len() > 1 {
                return Err(TclControl::Error(
                    "wrong # args: should be \"sqlite3_test_control_fault_install SCRIPT\"".to_string(),
                ));
            }
            let script = args.first().cloned().unwrap_or_default();
            if script.is_empty() {
                host.borrow_mut().fault_sim_script = None;
                sqliters_types::test_diagnostics::set_fault_sim_callback(None);
                return Ok("0".to_string());
            }
            host.borrow_mut().fault_sim_script = Some(script.clone());
            {
                // (faultSimCallback: SCRIPT with the argument appended; its integer result)
                let script = script.clone();
                sqliters_types::test_diagnostics::set_fault_sim_callback(Some(std::rc::Rc::new(
                    move |n: i32| {
                        eval_global_in_active_interp(&format!("{script} {n}"))
                            .and_then(|(r, _)| r.ok())
                            .and_then(|r| r.trim().parse::<i32>().ok())
                            .unwrap_or(0)
                    },
                )));
            }
            let rc = match interp.eval(&format!("{script} 0")) {
                Ok(r) => r.trim().parse::<i64>().unwrap_or(0),
                Err(_) => 1,
            };
            Ok(rc.to_string())
        }
        "extra_schema_checks" => {
            if args.len() != 1 {
                return Err(TclControl::Error(
                    "wrong # args: should be \"extra_schema_checks BOOLEAN\"".to_string(),
                ));
            }
            let on = crate::expr::parse_tcl_bool(args[0].trim()).map_err(TclControl::Error)?;
            sqliters_core::set_extra_schema_checks(on);
            Ok(String::new())
        }
        "finish_test" => {
            let mut h = host.borrow_mut();
            h.report.finished = true;
            if h.report.passed == 0 && h.report.failed.is_empty() {
                h.report.skipped_zero_subtests = true;
            }
            Err(TclControl::FinishTest)
        }
        "sqlite_complete" | "sqlite3_complete" => {
            let sql = args.first().map_or("", String::as_str);
            Ok(if sqliters_syntax::is_complete(sql) {
                "1"
            } else {
                "0"
            }
            .to_string())
        }
        "working_64bit_int" => Ok("1".to_string()),
        "fpnum_compare" => {
            let a = args.first().map_or("", String::as_str);
            let b = args.get(1).map_or("", String::as_str);
            Ok(if fpnum_compare(a, b) { "1" } else { "0" }.to_string())
        }
        "randstr" => cmd_randstr(host, args),
        "hexio_read" => cmd_hexio_read(interp, args),
        "hexio_write" => cmd_hexio_write(interp, args),
        "fake_big_file" => cmd_fake_big_file(interp, args),
        "hexio_get_int" => {
            let hex = args.first().map_or("0", String::as_str);
            let val = i64::from_str_radix(hex.trim(), 16).unwrap_or(0);
            Ok(val.to_string())
        }
        "hexio_render_int32" => {
            let v = args
                .first()
                .and_then(|s| parse_tcl_int(s.trim()))
                .unwrap_or(0) as u32;
            Ok(format!("{v:08X}"))
        }
        "hexio_render_int16" => {
            let v = args
                .first()
                .and_then(|s| parse_tcl_int(s.trim()))
                .unwrap_or(0) as u16;
            Ok(format!("{v:04X}"))
        }
        "md5" => {
            let s = args.first().map_or("", String::as_str);
            Ok(md5_hex(s.as_bytes()))
        }
        "md5sum" => {
            let mut combined = String::new();
            let db_tok = args.first().map_or("db", String::as_str);
            if let Some(db_id) = host.borrow().resolve_db_id(db_tok) {
                for tbl in &args[1..] {
                    let sql = format!("SELECT * FROM \"{tbl}\"");
                    if let Ok(vals) = run_sql_flat(host, interp, db_id, &sql) {
                        for v in vals {
                            combined.push_str(&v);
                            combined.push('\n');
                        }
                    }
                }
            }
            Ok(md5_hex(combined.as_bytes()))
        }
        "strftime" => {
            let fmt = args.first().map_or("%Y-%m-%d %H:%M:%S", String::as_str);
            let sec = args.get(1).map_or("0", String::as_str);
            let sql = format!(
                "SELECT strftime('{}', {}, 'unixepoch')",
                fmt.replace('\'', "''"),
                parse_tcl_int(sec).unwrap_or(0)
            );
            let opts = host.borrow().open_options();
            if let Ok(conn) = Connection::open_in_memory_with_options(opts)
                && let Ok(Some(row)) = conn.query_row(&sql, &[])
            {
                return Ok(value_to_tcl_str(&row[0], ""));
            }
            Ok(String::new())
        }
        "md5file" => {
            // test_md5.c md5file_cmd: FILENAME [OFFSET AMT] (atoi), AMT bytes from OFFSET
            if args.len() != 1 && args.len() != 3 {
                return Err(TclControl::Error("wrong # args: should be \"md5file FILENAME [OFFSET AMT]\"".into()));
            }
            let p = interp.resolve_path(&args[0]);
            let Ok(data) = fs::read(p) else {
                return Err(TclControl::Error(format!("unable to open file \"{}\" for reading", args[0])));
            };
            let atoi = |v: &str| {
                let t = v.trim_start();
                let (neg, d) = t.strip_prefix('-').map_or((false, t.strip_prefix('+').unwrap_or(t)), |r| (true, r));
                let n: i64 = d.chars().take_while(char::is_ascii_digit).fold(0i64, |a, c| a.saturating_mul(10).saturating_add(i64::from(c as u8 - b'0')));
                if neg { -n } else { n }
            };
            let (off, amt) = if args.len() == 3 { (atoi(&args[1]), atoi(&args[2])) } else { (0, i64::from(i32::MAX)) };
            let start = (off.max(0) as usize).min(data.len());
            let end = start.saturating_add(amt.max(0) as usize).min(data.len());
            Ok(md5_hex(&data[start..end]))
        }
        "sqlite3_connection_pointer" => {
            // test1.c get_sqlite_pointer(): Tcl_GetCommandInfo on the connection's command
            let [dbn] = args else {
                return Err(TclControl::Error(
                    "wrong # args: should be \"sqlite3_connection_pointer SQLITE-CONNECTION\"".to_string(),
                ));
            };
            let db_id = host
                .borrow()
                .resolve_db_id(dbn)
                .ok_or_else(|| TclControl::Error(format!("command not found: {dbn}")))?;
            Ok(db_ptr_token(db_id.0))
        }
        "sqlite3_get_autocommit" => {
            let dbn = args.first().map_or("db", String::as_str);
            let ac = {
                let h = host.borrow();
                h.resolve_db_id(dbn)
                    .and_then(|id| match h.dbs.get(&id) {
                        Some(DbSlot::Present(db)) => Some(i32::from(db.conn.is_autocommit())),
                        _ => None,
                    })
                    .unwrap_or(1)
            };
            Ok(ac.to_string())
        }
        "sqlite3_txn_state" => {
            let dbn = args.first().map_or("db", String::as_str);
            let schema = args.get(1).map(String::as_str);
            let st = {
                let h = host.borrow();
                h.resolve_db_id(dbn)
                    .and_then(|id| match h.dbs.get(&id) {
                        Some(DbSlot::Present(db)) => db.conn.txn_state(schema).ok(),
                        _ => None,
                    })
                    .unwrap_or(0)
            };
            Ok(st.to_string())
        }
        "sqlite3_errcode" => {
            let dbn = args.first().map_or("db", String::as_str);
            let code = {
                let h = host.borrow();
                h.resolve_db_id(dbn)
                    .and_then(|id| h.db_last_codes(id).map(|(c, ec)| h.db_result_code(id, c, ec)))
                    .unwrap_or(0)
            };
            Ok(sqlite_err_name(code).to_string())
        }
        "sqlite3_extended_errcode" => {
            let dbn = args.first().map_or("db", String::as_str);
            let code = {
                let h = host.borrow();
                h.resolve_db_id(dbn)
                    .and_then(|id| h.db_last_codes(id).map(|(_, ec)| ec))
                    .unwrap_or(0)
            };
            Ok(sqlite_err_name(code).to_string())
        }
        "sqlite3_extended_result_codes" => {
            if args.len() != 2 {
                return Err(TclControl::Error(
                    "wrong # args: should be \"sqlite3_extended_result_codes DB ONOFF\""
                        .to_string(),
                ));
            }
            let onoff = parse_tcl_bool(&args[1]).map_err(TclControl::Error)?;
            let mut h = host.borrow_mut();
            let db_id = h
                .resolve_db_id(&args[0])
                .ok_or_else(|| TclControl::Error(format!("not a database: {}", args[0])))?;
            if let Some(DbSlot::Present(db)) = h.dbs.get_mut(&db_id) {
                db.extended_result_codes = onoff;
                db.conn.set_extended_result_codes(onoff);
            }
            {
                let mut sp = h.shared_ptrs.lock().unwrap_or_else(|e| e.into_inner());
                sp.diags.entry(db_id).or_default().extended_result_codes = onoff;
            }
            Ok(String::new())
        }
        // test_quota.c test_quota_glob: PATTERN TEXT
        "sqlite3_quota_glob" => {
            let [pat, text] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} PATTERN TEXT\"")));
            };
            Ok(i32::from(quota_strglob(pat.as_bytes(), text.as_bytes())).to_string())
        }
        // test3.c btree_varint_test: START MULTIPLIER COUNT INCREMENT
        "btree_varint_test" => {
            let [a, b, c, d] = args else {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} START MULTIPLIER COUNT INCREMENT\""
                )));
            };
            let get = |s: &str| -> TclResult<u32> {
                crate::expr::parse_tcl_int(s.trim())
                    .filter(|v| (i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(v))
                    .map(|v| v as u32)
                    .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{s}\"")))
            };
            let (start, mult, count, incr) = (get(a)?, get(b)?, get(c)?, get(d)?);
            let mut input = u64::from(start).wrapping_mul(u64::from(mult));
            let mut buf = [0u8; 100];
            for _ in 0..(count as i32).max(0) {
                let n1 = sqliters_types::put_varint(&mut buf, input);
                if !(1..=9).contains(&n1) {
                    return Err(TclControl::Error(format!("putVarint returned {n1} - should be between 1 and 9")));
                }
                let (out, n2) = sqliters_types::get_varint(&buf).unwrap_or((0, 0));
                if n1 != n2 {
                    return Err(TclControl::Error(format!("putVarint returned {n1} and getVarint returned {n2}")));
                }
                if input != out {
                    return Err(TclControl::Error(format!("Wrote 0x{input:016x} and got back 0x{out:016x}")));
                }
                if input & 0xffff_ffff == input {
                    let out32 = out as u32;
                    if u64::from(out32) != input {
                        return Err(TclControl::Error(format!(
                            "Wrote 0x{input:016x} and got back 0x{:016x} from GetVarint32",
                            u64::from(out32)
                        )));
                    }
                }
                input = input.wrapping_add(u64::from(incr));
            }
            Ok(String::new())
        }
        // test1.c test_normalize: SQL (ext/misc/normalize.c)
        "sqlite3_normalize" => {
            let [sql] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} SQL\"")));
            };
            Ok(crate::normalize_ext::sqlite3_normalize(sql).unwrap_or_default())
        }
        // test1.c test_db_cacheflush: DB
        // test1.c test_mmap_warm: DB ?DBNAME? -> sqlite3ErrName(sqlite3_mmap_warm(db, zDb))
        "sqlite3_mmap_warm" => {
            if !(1..=2).contains(&args.len()) {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} DB ?DBNAME?\"")));
            }
            let conn = {
                let h = host.borrow();
                h.resolve_db_id(&args[0]).and_then(|id| match h.dbs.get(&id) {
                    Some(DbSlot::Present(db)) => Some(Arc::clone(&db.conn)),
                    _ => None,
                })
            };
            let Some(conn) = conn else {
                return Err(TclControl::Error(format!("not a database: {}", args[0])));
            };
            Ok(sqlite_err_name(mmap_warm(&conn, args.get(1).map(String::as_str))).to_owned())
        }
        "sqlite3_db_cacheflush" => {
            if args.len() != 1 {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} DB\"")));
            }
            let conn = {
                let h = host.borrow();
                h.resolve_db_id(&args[0]).and_then(|id| match h.dbs.get(&id) {
                    Some(DbSlot::Present(db)) => Some(Arc::clone(&db.conn)),
                    _ => None,
                })
            };
            let Some(conn) = conn else {
                return Err(TclControl::Error(format!("not a database: {}", args[0])));
            };
            match conn.db_cacheflush() {
                Ok(()) => Ok(String::new()),
                // (sqlite3ErrStr(rc))
                Err(e) => Err(TclControl::Error(e.code.as_str().to_owned())),
            }
        }
        // test1.c test_table_column_metadata: DB dbname tblname ?colname?
        "sqlite3_table_column_metadata" => {
            if !(3..=4).contains(&args.len()) {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} DB dbname tblname colname\""
                )));
            }
            let conn = {
                let h = host.borrow();
                h.resolve_db_id(&args[0]).and_then(|id| match h.dbs.get(&id) {
                    Some(DbSlot::Present(db)) => Some((id, Arc::clone(&db.conn))),
                    _ => None,
                })
            };
            let Some((db_id, conn)) = conn else {
                return Err(TclControl::Error(format!("not a database: {}", args[0])));
            };
            let db_name = (!args[1].is_empty()).then_some(args[1].as_str());
            match conn.table_column_metadata(db_name, &args[2], args.get(3).map(String::as_str)) {
                Ok(m) => {
                    host.borrow_mut().clear_db_error(db_id);
                    Ok(format_list(&[
                        m.data_type.unwrap_or_default(),
                        m.collation,
                        i32::from(m.not_null).to_string(),
                        i32::from(m.primary_key).to_string(),
                        i32::from(m.autoincrement).to_string(),
                    ]))
                }
                Err(e) => {
                    let msg = e.message.clone();
                    let _ = host.borrow_mut().set_db_error(db_id, e.code as i32, e.extended_code, msg.clone());
                    Err(TclControl::Error(msg))
                }
            }
        }
        "sqlite3_errmsg" => {
            let dbn = args.first().map_or("db", String::as_str);
            if api_handle_closed(dbn) {
                return Ok(ErrorCode::Misuse.as_str().to_owned());
            }
            let h = host.borrow();
            let message = h.resolve_db_id(dbn)
                .map_or_else(|| ErrorCode::Ok.as_str().to_owned(), |id| h.db_error_message(id));
            Ok(message)
        }
        "sqlite3_changes" => {
            let dbn = args.first().map_or("db", String::as_str);
            let n = {
                let h = host.borrow();
                h.resolve_db_id(dbn)
                    .and_then(|id| match h.dbs.get(&id) {
                        Some(DbSlot::Present(db)) => Some(db.conn.changes()),
                        _ => None,
                    })
                    .unwrap_or(0)
            };
            Ok(n.to_string())
        }
        "sqlite3_total_changes" => {
            let dbn = args.first().map_or("db", String::as_str);
            let n = {
                let h = host.borrow();
                h.resolve_db_id(dbn)
                    .and_then(|id| match h.dbs.get(&id) {
                        Some(DbSlot::Present(db)) => Some(db.conn.total_changes()),
                        _ => None,
                    })
                    .unwrap_or(0)
            };
            Ok(n.to_string())
        }
        "sqlite3_last_insert_rowid" => {
            let dbn = args.first().map_or("db", String::as_str);
            let id_val = {
                let h = host.borrow();
                h.resolve_db_id(dbn)
                    .and_then(|id| match h.dbs.get(&id) {
                        Some(DbSlot::Present(db)) => Some(db.conn.last_insert_rowid()),
                        _ => None,
                    })
                    .unwrap_or(0)
            };
            Ok(id_val.to_string())
        }
        "sqlite3_interrupt" => {
            let dbn = args.first().ok_or_else(|| {
                TclControl::Error("wrong # args: should be \"sqlite3_interrupt DB\"".to_string())
            })?;
            let ih = {
                let h = host.borrow();
                let db_id = h
                    .resolve_db_id(dbn)
                    .ok_or_else(|| TclControl::Error(format!("not a database: {dbn}")))?;
                match h.dbs.get(&db_id) {
                    Some(DbSlot::Present(db)) => db.conn.interrupt_handle(),
                    Some(DbSlot::Closing { interrupt, .. }) => interrupt.clone(),
                    _ => return Err(TclControl::Error(format!("not a database: {dbn}"))),
                }
            };
            ih.interrupt();
            Ok(String::new())
        }
        "sqlite3_is_interrupted" => {
            let dbn = args.first().ok_or_else(|| {
                TclControl::Error(
                    "wrong # args: should be \"sqlite3_is_interrupted DB\"".to_string(),
                )
            })?;
            let interrupted = {
                let h = host.borrow();
                let db_id = h
                    .resolve_db_id(dbn)
                    .ok_or_else(|| TclControl::Error(format!("not a database: {dbn}")))?;
                match h.dbs.get(&db_id) {
                    Some(DbSlot::Present(db)) => db.conn.interrupt_handle().is_interrupted(),
                    Some(DbSlot::Closing { interrupt, .. }) => interrupt.is_interrupted(),
                    _ => return Err(TclControl::Error(format!("not a database: {dbn}"))),
                }
            };
            Ok(if interrupted { "1" } else { "0" }.to_string())
        }
        "sqlite3_exec" | "sqlite3_exec_hex" => {
            let [dbn, raw] = args else {
                let u = if builtin == "sqlite3_exec" { "DB SQL" } else { "DB HEX" };
                return Err(TclControl::Error(format!("wrong # args: should be \"{builtin} {u}")));
            };
            let Some(db_id) = host.borrow().resolve_db_id(dbn) else {
                return Err(TclControl::Error(format!("not a database: {dbn}")));
            };
            // test_exec(): every %HH becomes that byte; test_exec_hex(): %HH only when two
            // characters follow, and at most 500 bytes of SQL
            let raw = raw.as_bytes();
            let mut sql = Vec::with_capacity(raw.len());
            let mut i = 0;
            while i < raw.len() {
                if builtin == "sqlite3_exec_hex" && sql.len() >= 500 {
                    break;
                }
                let hex_ok = if builtin == "sqlite3_exec" { true } else { i + 2 < raw.len() };
                if raw[i] == b'%' && hex_ok {
                    let h = |c: Option<&u8>| c.map_or(0u8, |&c| test_hex_to_int(c));
                    sql.push((h(raw.get(i + 1)) << 4).wrapping_add(h(raw.get(i + 2))));
                    i += 3;
                } else {
                    sql.push(raw[i]);
                    i += 1;
                }
            }
            if let Some(nul) = sql.iter().position(|&b| b == 0) {
                sql.truncate(nul);
            }
            let res = match std::str::from_utf8(&sql) {
                Ok(s) => run_sql_exec_with_headers(host, interp, db_id, s),
                Err(_) => run_sql_exec_bytes_with_headers(host, interp, db_id, &sql),
            };
            match res {
                Ok(flat) => Ok(format_list(&["0".to_string(), format_list(&flat)])),
                Err(e) => {
                    // (sqlite3_exec()'s return code is the connection's error code under errMask)
                    let rc = {
                        let h = host.borrow();
                        match h.dbs.get(&db_id) {
                            Some(DbSlot::Present(db)) if db.last_errcode != 0 => {
                                h.db_result_code(db_id, db.last_errcode, db.last_extended_errcode)
                            }
                            _ => 1,
                        }
                    };
                    Ok(format_list(&[rc.to_string(), e.err_msg()]))
                }
            }
        }
        // test1.c:2253 sqlite_abort: immediate unclean process exit(255) to simulate a crash.
        "sqlite_abort" => {
            std::process::exit(255);
        }
        // test1.c:9033 test_dbconfig_maindbname_icecube: sqlite3_db_config(db, MAINDBNAME, "icecube").
        "dbconfig_maindbname_icecube" => {
            let [dbn] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} DB\"")));
            };
            let db_id = host
                .borrow()
                .resolve_db_id(dbn)
                .ok_or_else(|| TclControl::Error(format!("not a database: {dbn}")))?;
            let rc = {
                let h = host.borrow();
                let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
                    return Err(TclControl::Error(format!("not a database: {dbn}")));
                };
                match db.conn.db_config_maindbname("icecube") {
                    Ok(()) => 0,
                    Err(e) => e.code as i32,
                }
            };
            Ok(rc.to_string())
        }
        // test_malloc.c test_vfs_oom_test: ?INTEGER?; sets and returns sqlite3_memdebug_vfs_oom_test
        "sqlite3_memdebug_vfs_oom_test" => {
            if args.len() > 1 {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} ?INTEGER?\"")));
            }
            if let Some(v) = args.first() {
                let n = parse_tcl_int(v.trim())
                    .and_then(|n| i32::try_from(n).ok())
                    .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{v}\"")))?;
                host.borrow_mut().memdebug_vfs_oom_test = n;
            }
            Ok(host.borrow().memdebug_vfs_oom_test.to_string())
        }
        // test_thread.c clock_seconds_proc / clock_milliseconds_proc: Tcl_GetTime()
        "clock_seconds" | "clock_milliseconds" => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64);
            Ok(if builtin == "clock_seconds" { now / 1000 } else { now }.to_string())
        }
        // test1.c vfs_list: the names of the registered VFSes, the default first
        "sqlite3_vfs_list" => {
            if !args.is_empty() {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name}\"")));
            }
            let names: Vec<String> = sqliters_vfs::vfs_list().iter().map(|v| v.name().to_owned()).collect();
            Ok(format_list(&names))
        }
        // test1.c vfs_open_tempfile ?VFS?: xOpen(NULL name, TEMP_DB|READWRITE|CREATE|EXCLUSIVE|
        // DELETEONCLOSE), closed at once; returns "RC OUTFLAGS"
        "vfs_open_tempfile" => {
            if args.len() > 1 {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} ?VFS?\"")));
            }
            let vfs = sqliters_vfs::vfs_find(args.first().map(String::as_str));
            let Some(vfs) = vfs else {
                return Err(TclControl::Error("no such vfs".to_owned()));
            };
            let flags = OpenFlags::TEMP_DB | OpenFlags::READWRITE | OpenFlags::CREATE
                | OpenFlags::EXCLUSIVE | OpenFlags::DELETEONCLOSE;
            match vfs.open(None, flags) {
                Ok(mut file) => {
                    // (xOpen's *pOutFlags: READWRITE, or READONLY when the file turned out read-only)
                    let out_flags = if file.is_readonly() { 0x01 } else { 0x02 };
                    let _ = file.close();
                    Ok(format_list(&["0".to_owned(), out_flags.to_string()]))
                }
                Err(e) => Ok(format_list(&[e.extended_code.to_string(), "0".to_owned()])),
            }
        }
        // test1.c file_control_tempfilename DB ?AUXDB?
        // test1.c file_control_vfsname DB ?AUXDB?: the stack of VFS names
        "file_control_vfsname" => {
            if args.is_empty() || args.len() > 2 {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} DB ?AUXDB?")));
            }
            let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
            let name = args.get(1).map(String::as_str).unwrap_or("main");
            let name = (name != "main").then_some(name);
            let n = conn.file_control_vfsname(name).map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
            Ok(n.unwrap_or_default())
        }
        "file_control_tempfilename" => {
            if args.is_empty() || args.len() > 2 {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} DB ?AUXDB?")));
            }
            let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
            let name = args.get(1).map(String::as_str).unwrap_or("main");
            let name = (name != "main").then_some(name);
            let temp = conn.file_control_tempfilename(name).map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
            Ok(temp.unwrap_or_default())
        }
        // test1.c test_exec_nr: DB SQL; sqlite3_exec() with no callback. The results are
        // discarded, and sqlite3TestErrCode() only complains when the result code is not the
        // connection's error code, which does not happen here.
        "sqlite3_exec_nr" => {
            let [dbn, sql] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{builtin} DB SQL")));
            };
            let Some(db_id) = host.borrow().resolve_db_id(dbn) else {
                return Err(TclControl::Error(format!("not a database: {dbn}")));
            };
            let _ = run_sql_exec_with_headers(host, interp, db_id, sql);
            Ok(String::new())
        }
        // test1.c test_exec_printf: DB FORMAT STRING
        "sqlite3_exec_printf" => {
            let [dbn, fmt, arg] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{builtin} DB FORMAT STRING")));
            };
            let Some(db_id) = host.borrow().resolve_db_id(dbn) else {
                return Err(TclControl::Error(format!("not a database: {dbn}")));
            };
            let sql = crate::printf_cmds::mprintf_str(fmt, arg);
            match run_sql_exec_with_headers(host, interp, db_id, &sql) {
                Ok(flat) => Ok(format_list(&["0".to_string(), format_list(&flat)])),
                Err(e) => {
                    let rc = {
                        let h = host.borrow();
                        match h.dbs.get(&db_id) {
                            Some(DbSlot::Present(db)) if db.last_errcode != 0 => {
                                h.db_result_code(db_id, db.last_errcode, db.last_extended_errcode)
                            }
                            _ => 1,
                        }
                    };
                    Ok(format_list(&[rc.to_string(), e.err_msg()]))
                }
            }
        }
        // test1.c test_get_table_printf: DB FORMAT STRING ?COUNT?
        "sqlite3_get_table_printf" => cmd_get_table_printf(host, interp, builtin, args),
        "sqlite3_prepare" => cmd_prepare(host, interp, invoked_name, PrepareMode::V1, args),
        "sqlite3_prepare_v2" => cmd_prepare(host, interp, invoked_name, PrepareMode::V2, args),
        "sqlite3_prepare_v3" => {
            // test1.c test_prepare_v3: DB sql bytes flags ?tailvar? (sqlite3_prepare_v3)
            if args.len() != 4 && args.len() != 5 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} DB sql bytes flags tailvar"
                )));
            }
            let flags = parse_tcl_int(args[3].trim())
                .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[3])))?;
            let mut v2_args: Vec<String> = args[..3].to_vec();
            v2_args.extend(args.get(4).cloned());
            // (the flags are `unsigned int`: sqlite3_prepare_v3(..., (unsigned int)flags, ...))
            cmd_prepare_flags(host, interp, invoked_name, PrepareMode::V2, &v2_args, Some(flags as u32), None)
        }
        "sqlite3_step" => cmd_step(host, interp, args, None),
        "sqlite3_column_count" => cmd_col_count(host, false, args),
        "sqlite3_data_count" => cmd_col_count(host, true, args),
        "sqlite3_column_name" => cmd_col_name(host, args),
        "sqlite3_column_decltype" => cmd_col_meta_str(host, args, "sqlite3_column_decltype", |s, i| s.column_decltype(i)),
        #[cfg(feature = "column-metadata")]
        "sqlite3_column_database_name" => cmd_col_meta_str(host, args, "sqlite3_column_database_name", |s, i| s.column_database_name(i)),
        #[cfg(feature = "column-metadata")]
        "sqlite3_column_table_name" => cmd_col_meta_str(host, args, "sqlite3_column_table_name", |s, i| s.column_table_name(i)),
        #[cfg(feature = "column-metadata")]
        "sqlite3_column_origin_name" => cmd_col_meta_str(host, args, "sqlite3_column_origin_name", |s, i| s.column_origin_name(i)),
        "sqlite3_column_type" => cmd_col_type(host, args),
        "sqlite3_column_text" => cmd_col_text(host, args),
        "sqlite3_column_int" => cmd_col_int(host, false, args),
        "sqlite3_column_int64" => cmd_col_int(host, true, args),
        "sqlite3_column_double" => cmd_col_double(host, args),
        "sqlite3_column_bytes" => cmd_col_bytes(host, args),
        "sqlite3_column_blob" => cmd_col_blob(host, args),
        "sqlite3_sql" => cmd_stmt_sql(host, args),
        "sqlite3_stmt_busy" => cmd_stmt_busy(host, args),
        // test1.c test_ex_sql: STMT
        "sqlite3_expanded_sql" => {
            let [id] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} STMT\"")));
            };
            let h = host.borrow();
            let st = h.lock_stmts();
            match st.get(id.as_str()) {
                Some(StmtSlot::Present(rec)) => Ok(rec.stmt.expanded_sql().unwrap_or_default()),
                _ => Ok(String::new()),
            }
        }
        // test1.c:5727 test_norm_sql: STMT (`SQLITE_ENABLE_NORMALIZE`)
        #[cfg(feature = "normalize")]
        "sqlite3_normalized_sql" => {
            let [id] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} STMT\"")));
            };
            let h = host.borrow();
            let st = h.lock_stmts();
            match st.get(id.as_str()) {
                Some(StmtSlot::Present(rec)) => Ok(rec.stmt.normalized_sql().unwrap_or_default()),
                _ => Ok(String::new()),
            }
        }
        // test1.c:2417 test_stmt_scanstatus (`SQLITE_ENABLE_STMT_SCANSTATUS`)
        #[cfg(feature = "stmt-scanstatus")]
        "sqlite3_stmt_scanstatus" => cmd_sqlite3_stmt_scanstatus(host, args),
        // test1.c:2555 test_stmt_scanstatus_reset (`SQLITE_ENABLE_STMT_SCANSTATUS`)
        #[cfg(feature = "stmt-scanstatus")]
        "sqlite3_stmt_scanstatus_reset" => cmd_sqlite3_stmt_scanstatus_reset(host, args),
        // test1.c:2683-2935 (`SQLITE_ENABLE_SNAPSHOT`)
        #[cfg(feature = "snapshot")]
        "sqlite3_snapshot_get" => {
            if args.len() != 2 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} DB DBNAME\""
                )));
            }
            let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
            match conn.snapshot_get(&args[1]) {
                Ok(snap) => {
                    let mut h = host.borrow_mut();
                    let id = h.next_snapshot_id;
                    h.next_snapshot_id += 1;
                    let ptr = format!("0x{:08x}", 0x7000_0000u64 + id);
                    h.snapshots.insert(ptr.clone(), snap);
                    Ok(ptr)
                }
                Err(e) => Err(TclControl::Error(sqlite_err_name(e.extended_code).to_owned())),
            }
        }
        #[cfg(feature = "snapshot")]
        "sqlite3_snapshot_recover" => {
            if args.len() != 2 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} DB DBNAME\""
                )));
            }
            let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
            match conn.snapshot_recover(&args[1]) {
                Ok(()) => Ok(String::new()),
                Err(e) => Err(TclControl::Error(sqlite_err_name(e.extended_code).to_owned())),
            }
        }
        #[cfg(feature = "snapshot")]
        "sqlite3_snapshot_open" => {
            if args.len() != 3 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} DB DBNAME SNAPSHOT\""
                )));
            }
            let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
            let snap = host
                .borrow()
                .snapshots
                .get(&args[2])
                .copied()
                .ok_or_else(|| TclControl::Error("bad SNAPSHOT".to_owned()))?;
            match conn.snapshot_open(&args[1], &snap) {
                Ok(()) => Ok(String::new()),
                Err(e) => Err(TclControl::Error(sqlite_err_name(e.extended_code).to_owned())),
            }
        }
        #[cfg(feature = "snapshot")]
        "sqlite3_snapshot_free" => {
            if args.len() != 1 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} SNAPSHOT\""
                )));
            }
            host.borrow_mut().snapshots.remove(&args[0]);
            Ok(String::new())
        }
        #[cfg(feature = "snapshot")]
        "sqlite3_snapshot_cmp" => {
            if args.len() != 2 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} SNAPSHOT1 SNAPSHOT2\""
                )));
            }
            let (s1, s2) = {
                let h = host.borrow();
                let s1 = h
                    .snapshots
                    .get(&args[0])
                    .copied()
                    .ok_or_else(|| TclControl::Error("bad SNAPSHOT".to_owned()))?;
                let s2 = h
                    .snapshots
                    .get(&args[1])
                    .copied()
                    .ok_or_else(|| TclControl::Error("bad SNAPSHOT".to_owned()))?;
                (s1, s2)
            };
            Ok(Connection::snapshot_cmp(&s1, &s2).to_string())
        }
        #[cfg(feature = "snapshot")]
        "sqlite3_snapshot_get_blob" => {
            if args.len() != 2 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} DB DBNAME\""
                )));
            }
            let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
            match conn.snapshot_get(&args[1]) {
                Ok(snap) => {
                    let bytes = snap.to_bytes();
                    Ok(bytes.iter().map(|&b| b as char).collect())
                }
                Err(e) => Err(TclControl::Error(sqlite_err_name(e.extended_code).to_owned())),
            }
        }
        #[cfg(feature = "snapshot")]
        "sqlite3_snapshot_open_blob" => {
            if args.len() != 3 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} DB DBNAME SNAPSHOT\""
                )));
            }
            let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
            let raw_bytes: Vec<u8> = if args[2].chars().all(|c| (c as u32) <= 0xff) {
                args[2].chars().map(|c| c as u8).collect()
            } else {
                return Err(TclControl::Error("bad SNAPSHOT".to_owned()));
            };
            let Ok(arr): std::result::Result<[u8; sqliters_core::WalSnapshot::SIZE], _> =
                raw_bytes.try_into()
            else {
                return Err(TclControl::Error("bad SNAPSHOT".to_owned()));
            };
            let snap = sqliters_core::WalSnapshot::from_bytes(&arr);
            match conn.snapshot_open(&args[1], &snap) {
                Ok(()) => Ok(String::new()),
                Err(e) => Err(TclControl::Error(sqlite_err_name(e.extended_code).to_owned())),
            }
        }
        #[cfg(feature = "snapshot")]
        "sqlite3_snapshot_cmp_blob" => {
            if args.len() != 2 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} SNAPSHOT1 SNAPSHOT2\""
                )));
            }
            let decode = |s: &str| -> TclResult<sqliters_core::WalSnapshot> {
                if !s.chars().all(|c| (c as u32) <= 0xff) {
                    return Err(TclControl::Error("bad SNAPSHOT".to_owned()));
                }
                let raw: Vec<u8> = s.chars().map(|c| c as u8).collect();
                let Ok(arr): std::result::Result<[u8; sqliters_core::WalSnapshot::SIZE], _> =
                    raw.try_into()
                else {
                    return Err(TclControl::Error("bad SNAPSHOT".to_owned()));
                };
                Ok(sqliters_core::WalSnapshot::from_bytes(&arr))
            };
            let s1 = decode(&args[0])?;
            let s2 = decode(&args[1])?;
            Ok(Connection::snapshot_cmp(&s1, &s2).to_string())
        }
        // test1.c:7751 (`SQLITE_ENABLE_UNLOCK_NOTIFY`)
        #[cfg(feature = "unlock-notify")]
        "sqlite3_unlock_notify" => cmd_sqlite3_unlock_notify(host, interp, args),
        // test_thread.c:550, 574 (`SQLITE_ENABLE_UNLOCK_NOTIFY`)
        #[cfg(feature = "unlock-notify")]
        "sqlite3_blocking_step" => cmd_blocking_step(host, interp, args),
        #[cfg(feature = "unlock-notify")]
        "sqlite3_blocking_prepare_v2" => cmd_blocking_prepare_v2(host, interp, invoked_name, true, args),
        #[cfg(feature = "unlock-notify")]
        "sqlite3_nonblocking_prepare_v2" => cmd_blocking_prepare_v2(host, interp, invoked_name, false, args),
        // test1.c test_stmt_status: STMT PARAMETER RESETFLAG
        "sqlite3_stmt_status" => {
            let [id, op_name, reset] = args else {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} STMT PARAMETER RESETFLAG\""
                )));
            };
            const OPS: &[(&str, i32)] = &[
                ("SQLITE_STMTSTATUS_FULLSCAN_STEP", 1),
                ("SQLITE_STMTSTATUS_SORT", 2),
                ("SQLITE_STMTSTATUS_AUTOINDEX", 3),
                ("SQLITE_STMTSTATUS_VM_STEP", 4),
                ("SQLITE_STMTSTATUS_REPREPARE", 5),
                ("SQLITE_STMTSTATUS_RUN", 6),
                ("SQLITE_STMTSTATUS_MEMUSED", 99),
            ];
            let op = match OPS.iter().find(|(n, _)| n == op_name) {
                Some(&(_, v)) => v,
                None => crate::expr::parse_tcl_int(op_name.trim())
                    .map(|v| v as i32)
                    .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{op_name}\"")))?,
            };
            let reset = match reset.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                other => match crate::expr::parse_tcl_int(other) {
                    Some(v) => v != 0,
                    None => return Err(TclControl::Error(format!("expected boolean value but got \"{reset}\""))),
                },
            };
            let h = host.borrow();
            let mut st = h.lock_stmts();
            match st.get_mut(id.as_str()) {
                Some(StmtSlot::Present(rec)) => Ok(rec.stmt.stmt_status(op, reset).to_string()),
                _ => Err(TclControl::Error(format!("no such statement: {id}"))),
            }
        }
        "sqlite3_stmt_readonly" | "sqlite3_stmt_isexplain" => cmd_stmt_readonly_isexplain(host, builtin, args),
        "sqlite3_stmt_explain" => cmd_stmt_explain(host, builtin, args),
        // test1.c save_prng_state / restore_prng_state / reset_prng_state
        "save_prng_state" => {
            sqliters_vfs::prng::save_state();
            Ok(String::new())
        }
        "restore_prng_state" => {
            sqliters_vfs::prng::restore_state();
            Ok(String::new())
        }
        "reset_prng_state" => {
            sqliters_vfs::prng::reset();
            Ok(String::new())
        }
        "db_enter" | "db_leave" => {
            // test1.c: sqlite3_mutex_enter / leave on db->mutex (one thread runs the harness)
            if args.len() != 1 {
                return Err(TclControl::Error(format!("wrong # args: should be \"{builtin} DB")));
            }
            Ok(String::new())
        }
        "sqlite3_blob_open" | "sqlite3_blob_close" | "sqlite3_blob_bytes" | "sqlite3_blob_read"
        | "sqlite3_blob_write" | "sqlite3_blob_reopen" => cmd_test_blob(host, interp, builtin, args, None),
        "uses_stmt_journal" => cmd_uses_stmt_journal(host, args),
        "sqlite3_bind_int" => cmd_bind_scalar(host, "int", args),
        "sqlite3_bind_int64" => cmd_bind_scalar(host, "int64", args),
        "sqlite3_bind_double" => cmd_bind_scalar(host, "double", args),
        "sqlite3_bind_null" => cmd_bind_scalar(host, "null", args),
        "sqlite3_bind_text" => cmd_bind_scalar(host, "text", args),
        "sqlite3_bind_blob" => cmd_bind_scalar(host, "blob", args),
        "sqlite3_bind_zeroblob" => cmd_bind_scalar(host, "zeroblob", args),
        "sqlite3_bind_zeroblob64" => cmd_bind_scalar(host, "zeroblob64", args),
        "sqlite3_bind_value_from_select" => cmd_bind_value_from_select(host, args),
        "sqlite3_carray_bind" => cmd_carray_bind(host, args),
        "bind_carray_intptr" => cmd_bind_carray_intptr(host, args),
        "intarray_addr" | "int64array_addr" | "doublearray_addr" | "textarray_addr" => {
            cmd_array_addr(builtin, args)
        }
        "sqlite3_bind_value_from_preupdate" => cmd_bind_value_from_preupdate(host, args),
        "sqlite3_bind_text16" => cmd_bind_text16(host, args),
        "sqlite3_bind_parameter_count" => cmd_bind_param_count(host, args),
        "sqlite3_bind_parameter_name" => cmd_bind_param_name(host, args),
        "test_syscall" => cmd_test_syscall(host, args),
        "sqlite3_bind_parameter_index" => cmd_bind_param_index(host, args),
        "sqlite3_clear_bindings" => cmd_clear_bindings(host, args),
        "sqlite3_transfer_bindings" => cmd_transfer_bindings(host, args),
        "sqlite3_reset" => cmd_stmt_reset(host, interp, args, None),
        "sqlite3_finalize" => cmd_stmt_finalize(host, interp, args, None),
        "sqlite3_test_control_pending_byte" | "test_control_pending_byte" => {
            cmd_pending_byte(host, invoked_name, args)
        }
        "sqlite3_wal_checkpoint" => cmd_wal_checkpoint(host, interp, args),
        "sqlite3_wal_checkpoint_v2" => cmd_wal_checkpoint_v2(host, interp, args),
        "sqlite3_wal_autocheckpoint" => cmd_wal_autocheckpoint(host, args),
        "sqlite3_multiplex_initialize" => cmd_multiplex_initialize(host, invoked_name, args),
        name if name.starts_with("sqlite3_quota_") && name != "sqlite3_quota_glob" => {
            // (the over-quota callback of an fwrite runs a script in this interpreter)
            let _interp = enter_interp_scope(interp);
            cmd_quota(host, invoked_name, name, args)
        }
        "sqlite3_multiplex_shutdown" => cmd_multiplex_shutdown(host, invoked_name, args),
        "sqlite3_multiplex_control" => cmd_multiplex_control(host, invoked_name, args),
        "file_control_persist_wal" => cmd_file_control_persist_wal(host, invoked_name, args),
        "file_control_powersafe_overwrite" => cmd_file_control_powersafe_overwrite(host, args),
        "file_control_external_reader" => cmd_file_control_external_reader(host, args),
        "sqlite3_delete_database" => {
            // test1.c test_delete_database FILE -> test_delete.c sqlite3_delete_database()
            let [file] = args else {
                return Err(TclControl::Error(
                    "wrong # args: should be \"sqlite3_delete_database FILE\"".to_owned(),
                ));
            };
            let path = interp.resolve_path(file).to_string_lossy().into_owned();
            Ok(if test_delete_database(&path) { "SQLITE_OK" } else { "SQLITE_ERROR" }.to_owned())
        }
        "file_control_reservebytes" => {
            // test1.c file_control_reservebytes DB N: the result code's name
            let [db, n] = args else {
                return Err(TclControl::Error(
                    "wrong # args: should be \"file_control_reservebytes DB N\"".to_owned(),
                ));
            };
            let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)?;
            let n = parse_tcl_int(n.trim())
                .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{n}\"")))?;
            Ok(match conn.file_control_reserve_bytes(Some("main"), n as i32) {
                Ok(_) => "SQLITE_OK".to_owned(),
                Err(e) => sqlite_err_name(e.extended_code).to_owned(),
            })
        }
        "file_control_sizehint_test" => {
            // test1.c file_control_sizehint_test DB DBNAME SIZE ("" names main)
            let [db, db_name, size] = args else {
                return Err(TclControl::Error(
                    "wrong # args: should be \"file_control_sizehint_test DB DBNAME SIZE\"".to_owned(),
                ));
            };
            let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)?;
            let n = parse_tcl_int(size.trim())
                .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{size}\"")))?;
            let name = (!db_name.is_empty()).then_some(db_name.as_str());
            match conn.file_control_size_hint(name, n) {
                Ok(()) => Ok(String::new()),
                Err(e) => Err(TclControl::Error(sqlite_err_name(e.extended_code).to_owned())),
            }
        }
        "file_control_chunksize_test" => {
            // test1.c file_control_chunksize_test DB DBNAME SIZE ("" names main)
            let [db, db_name, size] = args else {
                return Err(TclControl::Error(
                    "wrong # args: should be \"file_control_chunksize_test DB DBNAME SIZE\"".to_owned(),
                ));
            };
            let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)?;
            let n = parse_tcl_int(size.trim())
                .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{size}\"")))?;
            let name = (!db_name.is_empty()).then_some(db_name.as_str());
            match conn.file_control_chunk_size(name, n as i32) {
                Ok(()) => Ok(String::new()),
                Err(e) => Err(TclControl::Error(sqlite_err_name(e.extended_code).to_owned())),
            }
        }
        "file_control_data_version" => {
            // test1.c file_control_data_version DB ?DBNAME?: "%u" of iVers, or the error name
            if args.is_empty() || args.len() > 2 {
                return Err(TclControl::Error(
                    "wrong # args: should be \"file_control_data_version DB [DBNAME]\"".to_owned(),
                ));
            }
            let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
            match conn.file_control_data_version(args.get(1).map(String::as_str)) {
                Ok(v) => Ok(v.to_string()),
                Err(e) => Err(TclControl::Error(sqlite_err_name(e.extended_code).to_owned())),
            }
        }
        "vfs_shmlock" => cmd_vfs_shmlock(host, args),
        "vfs_set_readmark" => cmd_vfs_set_readmark(host, args),
        "sqlite3_pager_refcounts" => cmd_pager_refcounts(host, args),
        "sqlite3_db_filename" => cmd_db_filename(host, invoked_name, args),
        "sqlite3_db_readonly" => cmd_db_readonly(host, args),
        "sqlite3_autovacuum_pages" => cmd_autovacuum_pages(host, args),
        "btree_from_db" => cmd_btree_from_db(host, args),
        "btree_open" | "btree_close" | "btree_begin_transaction" | "btree_cursor" | "btree_close_cursor"
        | "btree_first" | "btree_next" | "btree_payload_size" | "btree_insert" => cmd_test3_btree(host, builtin, args),
        "btree_set_cache_size" => cmd_btree_set_cache_size(host, args),
        "btree_pager_stats" => cmd_btree_pager_stats(host, args),
        "btree_ismemdb" => cmd_btree_ismemdb(host, args),
        // test1.c:7708 test_pcache_stats -> pcache1.c:1312 sqlite3PcacheStats. The reference
        // build is not SQLITE_ENABLE_MEMORY_MANAGEMENT and is threadsafe, so pcache1Init sets
        // pcache1.separateCache (pcache1.c: "Always use a unified cache if MEMORY_MANAGEMENT");
        // every PCache then owns its PGroup (as in this port) and the global group
        // `pcache1.grp` stays zeroed: nPurgeable = nMaxPage = nMinPage = 0 and no LRU entry.
        // test1.c:6935 file_control_test DB: arity and DB lookup, then four sqlite3_file_control()
        // calls whose results are only assert()ed (NOTFOUND for a NULL zDbName, ERROR for an
        // unknown name, NOTFOUND for op -1 on "main"/"temp"). The port has no generic
        // sqlite3_file_control(db, name, op, arg) (only one accessor per verb), so those
        // assertions are not evaluated here.
        // test1.c:6967 file_control_lasterrno_test DB: sqlite3_file_control(db, 0,
        // SQLITE_LAST_ERRNO, &iArg); a non-zero rc is returned as the error, a non-zero errno
        // as "Unexpected non-zero errno". A freshly opened database has lastErrno 0
        // (os_unix.c:4171); the port's VFS keeps it per thread (`store_last_errno`) and has no
        // per-file accessor, so only the arity and the DB lookup are checked here.
        "file_control_lasterrno_test" => {
            if args.len() != 1 {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} DB")));
            }
            resolve_db_conn_and_cmd_name(host, &args[0])?;
            Ok(String::new())
        }
        // test1.c:7121 file_control_lockproxy_test DB PWD: the body is compiled only for
        // SQLITE_ENABLE_LOCKING_STYLE on __APPLE__; elsewhere only the arguments are checked
        "file_control_lockproxy_test" => {
            if args.len() != 2 {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} DB PWD")));
            }
            resolve_db_conn_and_cmd_name(host, &args[0])?;
            Ok(String::new())
        }
        "file_control_test" => {
            if args.len() != 1 {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} DB")));
            }
            resolve_db_conn_and_cmd_name(host, &args[0])?;
            Ok(String::new())
        }
        // test1.c:6257 tcl_variable_type VARIABLE: the name of the internal representation of the
        // variable's value (pVar->typePtr->name); a pure string object has none, so the result
        // is empty. (Tcl 8.6 names every integer "int"; the interpreter models the
        // representations in `Rep`, a byte array carries its own flag.)
        "tcl_variable_type" => {
            let [name] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} VARIABLE\"")));
            };
            let value = interp.get_scalar(name).map_err(TclControl::Error)?;
            use crate::interp::Rep;
            Ok(if value.bytearray {
                "bytearray"
            } else {
                match interp.eff_rep(&value) {
                    Rep::Int => "int",
                    Rep::Double => "double",
                    Rep::List => "list",
                    Rep::ByteArray | Rep::PureByteArray => "bytearray",
                    Rep::Infer | Rep::Str | Rep::Lit => "",
                }
            }
            .to_owned())
        }
        // test1.c:6893 vfs_unregister_all: "apVfs[i] = sqlite3_vfs_find(0); if( apVfs[i]==0 )
        // break; sqlite3_vfs_unregister(apVfs[i]);" at most ArraySize(apVfs)==20 times
        // test1.c:9103,9124 test_register_cksumvfs / test_unregister_cksumvfs
        "sqlite3_register_cksumvfs" | "sqlite3_unregister_cksumvfs" => {
            if !args.is_empty() {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name}\"")));
            }
            let rc = if invoked_name == "sqlite3_register_cksumvfs" {
                sqliters_core::misc_ext::cksumvfs::sqlite3_register_cksumvfs()
            } else {
                sqliters_core::misc_ext::cksumvfs::sqlite3_unregister_cksumvfs()
            };
            Ok(sqlite_err_name(rc).to_owned())
        }
        "vfs_unregister_all" => {
            let mut h = host.borrow_mut();
            h.saved_vfs.clear();
            while h.saved_vfs.len() < 20
                && let Some(vfs) = sqliters_vfs::vfs_find(None)
            {
                sqliters_vfs::vfs_unregister(vfs.name());
                h.saved_vfs.push(vfs);
            }
            Ok(String::new())
        }
        // test1.c:6911 vfs_reregister_all: "for(i=nVfs-1; i>=0; i--) sqlite3_vfs_register(apVfs[i], 1)"
        "vfs_reregister_all" => {
            let h = host.borrow_mut();
            for vfs in h.saved_vfs.clone().into_iter().rev() {
                sqliters_vfs::vfs_register(vfs, true);
            }
            Ok(String::new())
        }
        // test1.c:5325 sqlite3_prepare_tkt3134 DB: sqlite3_prepare_v2(db, &zSql[1], 0, &pStmt, 0)
        // on a zero-length string (nByte 0): no statement is made, the result is empty
        "sqlite3_prepare_tkt3134" => {
            let [db] = args else {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} DB sql bytes tailvar\""
                )));
            };
            cmd_prepare(
                host,
                interp,
                invoked_name,
                PrepareMode::V2,
                &[db.clone(), String::new(), "0".to_owned(), "tkt3134_tail".to_owned()],
            )
        }
        // test_intarray.c:299 sqlite3_intarray_create DB NAME
        "sqlite3_intarray_create" => {
            let [db, name] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} DB\"")));
            };
            let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)?;
            crate::intarray::create(&conn, name).map_err(|e| {
                TclControl::Error(sqlite_err_name(e.extended_code).to_owned())
            })
        }
        // test_intarray.c:334 sqlite3_intarray_bind INTARRAY ?VALUE ...?: a value that is not a
        // wide integer counts as 0 (Tcl_GetWideIntFromObj(0, ..) leaves x = 0)
        "sqlite3_intarray_bind" => {
            let Some((array, values)) = args.split_first() else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} INTARRAY\"")));
            };
            let values = values.iter().map(|v| parse_tcl_int(v.trim()).unwrap_or(0)).collect();
            crate::intarray::bind(array, values);
            Ok(String::new())
        }
        "pcache_stats" => {
            Ok("current 0 max 0 min 0 recyclable 0".to_string())
        }
        "sqlite3_limit" => cmd_sqlite3_limit(host, invoked_name, args),
        "optimization_control" => cmd_optimization_control(host, args),
        "sqlite3_db_config" => cmd_sqlite3_db_config(host, invoked_name, args),
        // test1.c:2620 test_config_sorterref (`SQLITE_CONFIG_SORTERREF_SIZE`)
        "sqlite3_config_sorterref" => {
            let [val_str] = args else {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} NBYTE\""
                )));
            };
            let v = parse_tcl_int(val_str.trim()).ok_or_else(|| {
                TclControl::Error(format!("expected integer but got \"{val_str}\""))
            })? as i32;
            sqliters_types::set_sorterref_size(v);
            Ok(String::new())
        }
        "decode_hexdb" => cmd_decode_hexdb(args),
        "sqlite3_backup" => cmd_sqlite3_backup(host, interp, invoked_name, args),
        "sqlite3demo_superlock" => cmd_superlock(host, interp, args),
        "sqlite3_create_window_function" => cmd_create_window_function(host, invoked_name, args),
        "test_create_window_function_misuse" => {
            cmd_create_window_function_misuse(host, invoked_name, args)
        }
        "test_create_sumint" => cmd_create_sumint(host, invoked_name, args),
        "test_override_sum" => cmd_override_sum(host, invoked_name, args),
        "sqlite3_create_aggregate" => cmd_create_aggregate(host, invoked_name, args),
        "add_test_collate" => cmd_add_test_collate(host, invoked_name, args),
        "add_test_utf16bin_collate" => cmd_add_test_utf16bin_collate(host, invoked_name, args),
        "add_test_function" => cmd_add_test_function(host, args),
        "binarize" => {
            // test5.c binarize(): the UTF-8 bytes of the string and its terminator
            let mut out: Vec<u8> = args.first().map_or_else(Vec::new, |a| a.as_bytes().to_vec());
            out.push(0);
            interp.last_result_is_bytearray = true;
            Ok(out.into_iter().map(char::from).collect())
        }
        "translate_selftest" => {
            // test5.c -> sqlite3UtfSelfTest(): every code point survives UTF-8 -> UTF-16 (both
            // byte orders) -> UTF-8
            for cp in (0u32..0x11_0000).filter(|c| !(0xD800..0xE000).contains(c)) {
                let ch = char::from_u32(cp).expect("scalar value");
                let s = ch.to_string();
                let le: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
                let be: Vec<u8> = s.encode_utf16().flat_map(u16::to_be_bytes).collect();
                let back = |b: &[u8], big: bool| {
                    let units: Vec<u16> = b
                        .chunks_exact(2)
                        .map(|c| if big { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) })
                        .collect();
                    String::from_utf16(&units).ok()
                };
                if back(&le, false).as_deref() != Some(s.as_str()) || back(&be, true).as_deref() != Some(s.as_str()) {
                    return Err(TclControl::Error(format!("UTF self test failed at U+{cp:04X}")));
                }
            }
            Ok(String::new())
        }
        "test_translate" => {
            // test5.c test_translate(): the text converted from one encoding to another, as a
            // byte array with its terminator
            if args.len() != 3 && args.len() != 4 {
                return Err(TclControl::Error(
                    "wrong # args: should be \"test_translate <string/blob> <from enc> <to enc>\"".to_string(),
                ));
            }
            let enc_of = |name: &str| -> TclResult<TextEncoding> {
                match name.to_ascii_uppercase().as_str() {
                    "UTF8" => Ok(TextEncoding::Utf8),
                    "UTF16LE" => Ok(TextEncoding::Utf16Le),
                    "UTF16BE" => Ok(TextEncoding::Utf16Be),
                    "UTF16" => Ok(NATIVE_UTF16),
                    _ => Err(TclControl::Error(format!("No such encoding: {name}"))),
                }
            };
            let from = enc_of(&args[1])?;
            let to = enc_of(&args[2])?;
            let text: String = if from == TextEncoding::Utf8 {
                args[0].split('\0').next().unwrap_or("").to_string()
            } else {
                let mut bytes: Vec<u8> = args[0].chars().map(|c| (c as u32 & 0xff) as u8).collect();
                // sqlite3VdbeMemHandleBom(): a byte-order mark decides the order and is dropped
                let mut big = from == TextEncoding::Utf16Be;
                if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
                    big = false;
                    bytes.drain(..2);
                } else if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
                    big = true;
                    bytes.drain(..2);
                }
                let units: Vec<u16> = bytes
                    .chunks_exact(2)
                    .map(|c| if big { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) })
                    .take_while(|&u| u != 0)
                    .collect();
                String::from_utf16_lossy(&units)
            };
            let mut out: Vec<u8> = match to {
                TextEncoding::Utf8 => text.into_bytes(),
                TextEncoding::Utf16Le => text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
                TextEncoding::Utf16Be => text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
            };
            out.extend(std::iter::repeat_n(0u8, if to == TextEncoding::Utf8 { 1 } else { 2 }));
            interp.last_result_is_bytearray = true;
            Ok(out.into_iter().map(char::from).collect())
        }
        "add_alignment_test_collations" => {
            // test1.c add_alignment_test_collations(): utf16_unaligned (SQLITE_UTF16) and
            // utf16_aligned (SQLITE_UTF16_ALIGNED), both memcmp() of the UTF-16 text then
            // the length difference
            if let Some(db_tok) = args.first() {
                let conn = {
                    let h = host.borrow();
                    let Some(id) = h.resolve_db_id(db_tok) else {
                        return Err(TclControl::Error(format!("no such db: {db_tok}")));
                    };
                    let Some(DbSlot::Present(db)) = h.dbs.get(&id) else {
                        return Err(TclControl::Error(format!("no such db: {db_tok}")));
                    };
                    Arc::clone(&db.conn)
                };
                for name in ["utf16_unaligned", "utf16_aligned"] {
                    let f: sqliters_core::execution_context::CollationFn = Arc::new(|a: &str, b: &str| {
                        let ab: Vec<u8> = a.encode_utf16().flat_map(|u| u.to_ne_bytes()).collect();
                        let bb: Vec<u8> = b.encode_utf16().flat_map(|u| u.to_ne_bytes()).collect();
                        let n = ab.len().min(bb.len());
                        Ok(ab[..n].cmp(&bb[..n]).then(ab.len().cmp(&bb.len())))
                    });
                    let res = conn.create_collation_for_encoding(name, NATIVE_UTF16, Some(f));
                    record_collation_failure(host, db_tok, &res);
                }
            }
            Ok(String::new())
        }
        "add_test_collate_needed" => cmd_add_test_collate_needed(host, interp, args),
        "__sqliters_test_collate_needed" => {
            // test_collate_needed_cb(): records the name, defines test_collate for ENC(db)
            let [db_tok, name] = args else { return Ok(String::new()) };
            let _ = interp.set_var("::sqlite_last_needed_collation", name.clone());
            let conn = {
                let h = host.borrow();
                match h.resolve_db_id(db_tok).and_then(|id| match h.dbs.get(&id) {
                    Some(DbSlot::Present(db)) => Some(Arc::clone(&db.conn)),
                    _ => None,
                }) {
                    Some(c) => c,
                    None => return Ok(String::new()),
                }
            };
            let enc = conn.text_encoding();
            let label = match enc {
                TextEncoding::Utf8 => "UTF-8",
                TextEncoding::Utf16Le => "UTF-16LE",
                TextEncoding::Utf16Be => "UTF-16BE",
            };
            let f: sqliters_core::execution_context::CollationFn = Arc::new(move |a: &str, b: &str| {
                let line = format_list(&["test_collate".to_string(), label.to_string(), a.to_string(), b.to_string()]);
                let n = match eval_global_in_active_interp(&line) {
                    Some((Ok(r), _)) => parse_tcl_int(r.trim()).unwrap_or(0),
                    _ => 0,
                };
                Ok(n.cmp(&0))
            });
            let res = conn.create_collation_for_encoding("test_collate", enc, Some(f));
            record_collation_failure(host, db_tok, &res);
            Ok(String::new())
        }
        "sqlite3_create_collation_v2" => {
            let _interp = enter_interp_scope(interp);
            cmd_create_collation_v2(host, invoked_name, args)
        }
        // test9.c c_collation_test: sqlite3_create_collation(db, "collate", 456, 0, 0) on a fresh
        // :memory: connection must answer SQLITE_MISUSE
        "c_collation_test" | "c_realloc_test" => {
            if !args.is_empty() {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} \"")));
            }
            let failed = |what: &str| TclControl::Error(format!("Error testing function: {what}"));
            if builtin == "c_collation_test" {
                let opts = host.borrow().open_options();
                let conn = Connection::open_in_memory_with_options(opts).map_err(|_| failed("sqlite3_open"))?;
                match conn.create_collation_text_rep("collate", 456, None) {
                    Err(e) if e.code == ErrorCode::Misuse => Ok(String::new()),
                    _ => Err(failed("sqlite3_create_collation")),
                }
            } else {
                // test9.c c_realloc_test: sqlite3_malloc(5), then sqlite3_realloc(p, -1) frees the
                // block and returns NULL
                let (buf, guard) = sqliters_types::membudget::alloc_zeroed(5, sqliters_types::membudget::Kind::Heap)
                    .map_err(|_| failed("sqlite3_malloc"))?;
                drop((buf, guard));
                Ok(String::new())
            }
        }
        "sqlite3_create_function" if args.len() == 1 => cmd_test_create_function(host, args),
        "sqlite3_create_function" => cmd_create_function_legacy(host, args),
        "sqlite3_create_function_v2" => {
            let _interp = enter_interp_scope(interp);
            with_function_destructor_result(|| cmd_create_function_v2(host, invoked_name, args))
        }
        "abuse_create_function" => cmd_check_function_registration(host, invoked_name, args),
        "sqlite_register_test_function" => cmd_register_test_function(host, invoked_name, args),
        "sqlite_delete_function" => {
            let _interp = enter_interp_scope(interp);
            cmd_delete_function(host, invoked_name, args)
        }
        "sqlite_delete_collation" => {
            let _interp = enter_interp_scope(interp);
            cmd_delete_collation(host, invoked_name, args)
        }
        "sqlite3_busy_timeout" => cmd_busy_timeout(host, invoked_name, args),
        "sqlite3_setlk_timeout" => cmd_setlk_timeout(host, invoked_name, args),
        "load_static_extension" => cmd_load_static_extension(host, invoked_name, args),
        "sqlite3_load_extension" => cmd_sqlite3_load_extension(host, invoked_name, args),
        "register_dbstat_vtab" => cmd_register_dbstat_vtab(host, invoked_name, args),
        "register_wholenumber_module" => cmd_register_wholenumber_module(host, invoked_name, args),
        "register_schema_module" => cmd_register_schema_module(host, invoked_name, args),
        "register_tclvar_module" => cmd_register_tclvar_module(host, interp, invoked_name, args),
        "register_tcl_module" => cmd_register_tcl_module(host, invoked_name, args),
        "register_echo_module" => cmd_register_echo_module(host, invoked_name, args),
        "register_fs_module" => {
            let [database] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} DB\"")));
            };
            let (_, conn, _) = resolve_db_conn_and_cmd_name(host, database)?;
            crate::fs_metadata_fixture::register(&conn, &interp.cwd)
                .map_err(|error| TclControl::Error(sqlite_err_text(&error)))?;
            Ok(String::new())
        }
        "register_cube_geom" | "register_circle_geom" | "register_box_geom" | "register_box_query" => {
            cmd_register_rtree_geometry(host, invoked_name, args)
        }
        "sqlite3_declare_vtab" => cmd_sqlite3_declare_vtab(host, invoked_name, args),
        "sqlite3_db_status" => cmd_db_status(host, invoked_name, args),
        "sqlite3_fts5_may_be_corrupt" => cmd_fts5_may_be_corrupt(host, invoked_name, args),
        "sqlite3_fts5_create_function" => cmd_fts5_create_function(host, invoked_name, args),
        "sqlite3_fts5_create_tokenizer" => cmd_fts5_create_tokenizer(host, invoked_name, args),
        "sqlite3_fts5_token" => {
            crate::fts5_fixture::emit_token_args(args)?;
            Err(TclControl::Error("sqlite3_fts5_token may only be used by tokenizer callback".to_owned()))
        }
        "sqlite3_fts5_locale" => {
            if !args.is_empty() {
                return Err(TclControl::Error("wrong # args: should be \"sqlite3_fts5_locale\"".to_owned()));
            }
            Err(TclControl::Error("sqlite3_fts5_locale may only be used by tokenizer callback".to_owned()))
        }
        "sqlite3_fts5_tokenize" => cmd_fts5_tokenize(host, interp, invoked_name, args),
        "sqlite3_fts5_register_fts5tokenize" => cmd_fts5_register_tokenize_module(host, invoked_name, args),
        "sqlite3_fts5_register_matchinfo" => cmd_fts5_register_matchinfo(host, invoked_name, args),
        "fts5_test_matchinfo_alloc_fail" => cmd_fts5_matchinfo_alloc_fail(host, invoked_name, args),
        "sqlite3_fts5_register_origintext" => cmd_fts5_register_origintext(host, invoked_name, args),
        "sqlite3_fts5_register_str" => cmd_fts5_register_str(host, invoked_name, args),
        "sqlite3_fts5_token_hash" => {
            // fts5_tcl.c f5tTokenHash: f5t_fts5HashKey(NSLOT, TOKEN) - the bytes as C's
            // (signed) char
            let [nslot, token] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} NSLOT TOKEN\"")));
            };
            let n_slot = parse_tcl_int(nslot.trim())
                .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{nslot}\"")))? as i32;
            let mut h: u32 = 13;
            for &b in token.as_bytes().iter().rev() {
                h = (h << 3) ^ h ^ (i32::from(b as i8) as u32);
            }
            Ok(if n_slot == 0 { 0 } else { (h % (n_slot as u32)) as i32 }.to_string())
        }
        "sqlite3_fts5_drop_corrupt_table" => {
            cmd_fts5_drop_corrupt_table(host, interp, invoked_name, args)
        }
        "testvfs" => cmd_testvfs(host, interp, args),
        "testvfs_instance" => cmd_testvfs_instance(host, interp, invoked_name, args),
        "sqlite3_test_control" => {
            if args.first().is_some_and(|op| op == "SQLITE_TESTCTRL_INTERNAL_FUNCTIONS") {
                let [_, database] = args else {
                    return Err(TclControl::Error(
                        "wrong # args: should be \"sqlite3_test_control SQLITE_TESTCTRL_INTERNAL_FUNCTIONS DB\"".to_owned(),
                    ));
                };
                let (_, connection, _) = resolve_db_conn_and_cmd_name(host, database)?;
                connection.toggle_test_internal_functions()
                    .map_err(|error| TclControl::Error(sqlite_err_text(&error)))?;
                return Ok(String::new());
            }
            if args.first().is_some_and(|op| op == "SQLITE_TESTCTRL_IMPOSTER") {
                // test1.c: "sqlite3_test_control SQLITE_TESTCTRL_IMPOSTER DB dbName onOff tnum"
                let [_, database, db_name, on_off, tnum] = args else {
                    return Err(TclControl::Error(
                        "wrong # args: should be \"sqlite3_test_control SQLITE_TESTCTRL_IMPOSTER DB dbName onOff tnum\"".to_owned(),
                    ));
                };
                let int = |v: &String| {
                    parse_tcl_int(v.trim())
                        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{v}\"")))
                };
                let (on, tnum) = (int(on_off)?, int(tnum)?);
                let (_, connection, _) = resolve_db_conn_and_cmd_name(host, database)?;
                connection
                    .test_control_imposter(db_name, on as i32, tnum)
                    .map_err(|error| TclControl::Error(sqlite_err_text(&error)))?;
                return Ok(String::new());
            }
            if args.first().is_some_and(|op| op == "SQLITE_TESTCTRL_TRACEFLAGS") {
                // test1.c: sqlite3_test_control SQLITE_TESTCTRL_TRACEFLAGS KIND VALUE
                let kind = args
                    .get(1)
                    .and_then(|v| parse_tcl_int(v.trim()))
                    .unwrap_or(0);
                let val = args
                    .get(2)
                    .and_then(|v| parse_tcl_int(v.trim()))
                    .map_or(u32::MAX, |n| n as u32);
                let prev = match kind {
                    1 => sqliters_types::set_tree_trace(val),
                    3 => sqliters_types::set_where_trace(val),
                    _ => 0,
                };
                return Ok(prev.to_string());
            }
            if args.first().is_some_and(|op| op == "SQLITE_TESTCTRL_FP_DIGITS") {
                // test1.c:8205: "sqlite3_test_control SQLITE_TESTCTRL_FP_DIGITS DB ?NDIGIT?"
                if args.len() < 2 || args.len() > 3 {
                    return Err(TclControl::Error(
                        "wrong # args: should be \"sqlite3_test_control SQLITE_TESTCTRL_FP_DIGITS DB ?NDIGIT?\"".to_owned(),
                    ));
                }
                let n_in = match args.get(2) {
                    Some(v) => parse_tcl_int(v.trim())
                        .and_then(|n| i32::try_from(n).ok())
                        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{v}\"")))?,
                    None => 0,
                };
                let (_, connection, _) = resolve_db_conn_and_cmd_name(host, &args[1])?;
                return Ok(connection.test_control_fp_digits(n_in).to_string());
            }
            if args.first().is_some_and(|op| op == "SQLITE_TESTCTRL_SORTER_MMAP") {
                // test1.c:8257-8268: "sqlite3_test_control SQLITE_TESTCTRL_SORTER_MMAP DB LIMIT"
                let [_, db_arg, limit_arg] = args else {
                    return Err(TclControl::Error(
                        "wrong # args: should be \"sqlite3_test_control SQLITE_TESTCTRL_SORTER_MMAP DB LIMIT\""
                            .to_owned(),
                    ));
                };
                let val = parse_tcl_int(limit_arg.trim())
                    .and_then(|n| i32::try_from(n).ok())
                    .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{limit_arg}\"")))?;
                let (_, connection, _) = resolve_db_conn_and_cmd_name(host, db_arg)?;
                let _ = connection.set_sorter_mmap_limit(val);
                return Ok(String::new());
            }
            if args.first().is_some_and(|op| op == "SQLITE_TESTCTRL_TUNE") {
                // main.c:4899: "sqlite3_test_control SQLITE_TESTCTRL_TUNE ID ?VALUE?"
                if args.len() < 2 || args.len() > 3 {
                    return Err(TclControl::Error(
                        "wrong # args: should be \"sqlite3_test_control SQLITE_TESTCTRL_TUNE ID ?VALUE?\""
                            .to_owned(),
                    ));
                }
                let id = parse_tcl_int(args[1].trim())
                    .and_then(|n| i32::try_from(n).ok())
                    .ok_or_else(|| {
                        TclControl::Error(format!("expected integer but got \"{}\"", args[1]))
                    })?;
                let mut val = match args.get(2) {
                    Some(v) => parse_tcl_int(v.trim())
                        .and_then(|n| i32::try_from(n).ok())
                        .ok_or_else(|| {
                            TclControl::Error(format!("expected integer but got \"{v}\""))
                        })?,
                    None => 0,
                };
                if !sqliters_types::test_control_tune(id, &mut val) {
                    return Err(TclControl::Error("SQLITE_NOTFOUND".to_owned()));
                }
                return Ok(val.to_string());
            }
            if args.first().is_some_and(|op| op == "SQLITE_TESTCTRL_MXHASH") {
                // test1.c:8233 (trunk 195a22d): "sqlite3_test_control SQLITE_TESTCTRL_MXHASH VAL"
                let [_, value] = args else {
                    return Err(TclControl::Error(
                        "wrong # args: should be \"sqlite3_test_control SQLITE_TESTCTRL_MXHASH 0|1|2\""
                            .to_owned(),
                    ));
                };
                let val = parse_tcl_int(value.trim())
                    .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{value}\"")))?;
                sqliters_types::set_mx_hash((val as u64 & 0xffff_ffff) as u32);
                return Ok(String::new());
            }
            if args.first().is_none_or(|op| op != "SQLITE_TESTCTRL_LOCALTIME_FAULT") {
                return Ok("0".to_string());
            }
            let [_, value] = args else {
                return Err(TclControl::Error(
                    "wrong # args: should be \"sqlite3_test_control SQLITE_TESTCTRL_LOCALTIME_FAULT 0|1|2\""
                        .to_string(),
                ));
            };
            let mode = parse_tcl_int(value.trim())
                .and_then(|integer| i32::try_from(integer).ok())
                .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{value}\"")))?;
            sqliters_vdbe::functions::set_test_localtime_fault(mode);
            Ok(String::new())
        }
        // test_malloc.c test_memory_used
        "sqlite3_memory_used" => {
            if !args.is_empty() {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name}\"")));
            }
            Ok(sqliters_types::membudget::memory_used().to_string())
        }
        // test_malloc.c test_memory_highwater: ?RESETFLAG?
        "sqlite3_memory_highwater" => {
            if args.len() > 1 {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} ?RESET?\"")));
            }
            let reset = match args.first() {
                Some(v) => parse_tcl_bool(v).map_err(TclControl::Error)?,
                None => false,
            };
            Ok(sqliters_types::membudget::memory_highwater(reset).to_string())
        }
        // test_malloc.c test_status: PARAMETER RESETFLAG -> {rc current highwater}
        "sqlite3_status" => {
            if args.len() != 2 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} PARAMETER RESETFLAG\""
                )));
            }
            use sqliters_types::membudget as mb;
            let op = match args[0].as_str() {
                "SQLITE_STATUS_MEMORY_USED" => mb::STATUS_MEMORY_USED,
                "SQLITE_STATUS_MALLOC_SIZE" => mb::STATUS_MALLOC_SIZE,
                "SQLITE_STATUS_PAGECACHE_USED" => mb::STATUS_PAGECACHE_USED,
                "SQLITE_STATUS_PAGECACHE_OVERFLOW" => mb::STATUS_PAGECACHE_OVERFLOW,
                "SQLITE_STATUS_PAGECACHE_SIZE" => mb::STATUS_PAGECACHE_SIZE,
                "SQLITE_STATUS_SCRATCH_USED" => mb::STATUS_SCRATCH_USED,
                "SQLITE_STATUS_SCRATCH_OVERFLOW" => mb::STATUS_SCRATCH_OVERFLOW,
                "SQLITE_STATUS_SCRATCH_SIZE" => mb::STATUS_SCRATCH_SIZE,
                "SQLITE_STATUS_PARSER_STACK" => mb::STATUS_PARSER_STACK,
                "SQLITE_STATUS_MALLOC_COUNT" => mb::STATUS_MALLOC_COUNT,
                other => parse_tcl_int(other.trim())
                    .and_then(|n| i32::try_from(n).ok())
                    .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{other}\"")))?,
            };
            let reset = parse_tcl_bool(&args[1]).map_err(TclControl::Error)?;
            // sqlite3_status() returns SQLITE_MISUSE (21) for an unknown opcode
            let (rc, cur, hi) = match mb::status(op, reset) {
                Some((c, h)) => (0, c, h),
                None => (21, 0, 0),
            };
            Ok(format_list(&[rc.to_string(), cur.to_string(), hi.to_string()]))
        }
        // test1.c test_soft_heap_limit / test_hard_heap_limit: ?N?
        "sqlite3_soft_heap_limit" | "sqlite3_soft_heap_limit64" | "sqlite3_hard_heap_limit64" => {
            if args.len() > 1 {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} ?N?\"")));
            }
            let n = match args.first() {
                Some(v) => parse_tcl_int(v.trim())
                    .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{v}\"")))?,
                None => -1,
            };
            Ok(if builtin == "sqlite3_hard_heap_limit64" {
                sqliters_types::membudget::hard_heap_limit64(n)
            } else {
                sqliters_types::membudget::soft_heap_limit64(n)
            }
            .to_string())
        }
        // test1.c test_enable_shared: ?BOOLEAN?, returns `sharedCacheEnabled` as it was
        "sqlite3_enable_shared_cache" => {
            if args.len() > 1 {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} ?BOOLEAN?\"")));
            }
            let prev = sqliters_btree::shared_cache_enabled();
            if let Some(v) = args.first() {
                sqliters_btree::enable_shared_cache(parse_tcl_bool(v).map_err(TclControl::Error)?);
            }
            Ok(if prev { "1" } else { "0" }.to_string())
        }
        // test_btree.c sqlite3BtreeSharedCacheReport: file name and nRef of every shared BtShared
        "sqlite3_shared_cache_report" => {
            let mut items = Vec::new();
            for (name, n_ref) in sqliters_btree::shared_cache_report() {
                items.push(name);
                items.push(n_ref.to_string());
            }
            Ok(format_list(&items))
        }
        // test1.c:6422 test_release_memory (`SQLITE_ENABLE_MEMORY_MANAGEMENT`)
        "sqlite3_release_memory" => {
            #[cfg(not(feature = "memory-management"))]
            {
                Ok(String::new())
            }
            #[cfg(feature = "memory-management")]
            {
                if args.len() > 1 {
                    return Err(TclControl::Error(format!(
                        "wrong # args: should be \"{invoked_name} ?N?\""
                    )));
                }
                let n = match args.first() {
                    Some(raw) => parse_tcl_int(raw.trim())
                        .and_then(|v| i32::try_from(v).ok())
                        .ok_or_else(|| {
                            TclControl::Error(format!("expected integer but got \"{raw}\""))
                        })?,
                    None => -1,
                };
                Ok(Connection::release_memory(n).to_string())
            }
        }
        // test1.c test_thread_cleanup: sqlite3_thread_cleanup() is a no-op (main.c:4078)
        "sqlite3_thread_cleanup" => Ok(String::new()),
        // test_malloc.c test_malloc / test_realloc / test_free: raw sqlite3_malloc() & co on the
        // memory budget; the "pointer" is a text key of the held buffer ("0" is NULL)
        "sqlite3_malloc" | "sqlite3_realloc" | "sqlite3_free" => {
            let int = |v: &String| {
                parse_tcl_int(v.trim())
                    .and_then(|n| i32::try_from(n).ok())
                    .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{v}\"")))
            };
            let want = match builtin {
                "sqlite3_malloc" => 1,
                "sqlite3_realloc" => 2,
                _ => 1,
            };
            if args.len() != want {
                let usage = match builtin {
                    "sqlite3_malloc" => "NBYTES",
                    "sqlite3_realloc" => "PRIOR NBYTES",
                    _ => "PRIOR",
                };
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} {usage}\"")));
            }
            let mut h = host.borrow_mut();
            let (prior, n) = match builtin {
                "sqlite3_malloc" => (None, int(&args[0])?),
                "sqlite3_realloc" => (Some(args[0].clone()), int(&args[1])?),
                _ => (Some(args[0].clone()), 0),
            };
            if let Some(key) = &prior {
                if key != "0" && !h.tcl_mallocs.contains_key(key) {
                    return Err(TclControl::Error(format!("bad pointer: {key}")));
                }
            }
            if builtin == "sqlite3_free" {
                if let Some(key) = prior {
                    h.tcl_mallocs.remove(&key);
                }
                return Ok(String::new());
            }
            // sqlite3_malloc(n): n<=0 gives NULL; sqlite3_realloc(p, 0) frees p
            if n <= 0 {
                if let Some(key) = prior {
                    h.tcl_mallocs.remove(&key);
                }
                return Ok("0".to_string());
            }
            let Ok((buf, guard)) = sqliters_types::membudget::alloc_zeroed(
                n as usize,
                sqliters_types::membudget::Kind::Heap,
            ) else {
                return Ok("0".to_string());
            };
            let (mut buf, guard) = (buf, guard);
            if let Some((old, _)) = prior.as_ref().and_then(|k| h.tcl_mallocs.get(k)) {
                let m = old.len().min(buf.len());
                buf[..m].copy_from_slice(&old[..m]);
            }
            if let Some(key) = prior {
                h.tcl_mallocs.remove(&key);
            }
            h.tcl_malloc_next += 0x1000;
            let key = format!("0x{:016x}", h.tcl_malloc_next);
            h.tcl_mallocs.insert(key.clone(), (buf, guard));
            Ok(key)
        }
        // test_malloc.c test_config_memstatus: BOOLEAN -> result code
        "sqlite3_config_memstatus" => {
            if args.len() != 1 {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} BOOLEAN\"")));
            }
            let on = parse_tcl_bool(&args[0]).map_err(TclControl::Error)?;
            sqliters_types::membudget::config_memstatus(on);
            Ok("0".to_string())
        }
        // test1.c test_db_release_memory: DB -> result code
        "sqlite3_db_release_memory" => {
            if args.len() != 1 {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} DB\"")));
            }
            let (_, connection, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
            connection.db_release_memory().map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
            Ok("0".to_string())
        }
        // test_malloc.c:1013 test_config_heap: NBYTE NMINALLOC -> SQLITE_OK / SQLITE_MISUSE
        "sqlite3_config_heap" => {
            if args.len() != 2 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} NBYTE NMINALLOC\""
                )));
            }
            let int = |v: &String| {
                parse_tcl_int(v.trim())
                    .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{v}\"")))
            };
            let (n_byte, mn_req) = (int(&args[0])?, int(&args[1])?);
            if host.borrow().sqlite_initialized {
                return Ok("SQLITE_MISUSE".to_owned());
            }
            sqliters_types::membudget::config_heap(n_byte, mn_req);
            Ok("SQLITE_OK".to_owned())
        }
        // test_malloc.c test_config_pagecache: SIZE N -> {prior-size prior-n}
        "sqlite3_config_pagecache" => {
            if args.len() != 2 {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} SIZE N\"")));
            }
            let int = |v: &String| {
                parse_tcl_int(v.trim())
                    .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{v}\"")))
            };
            let (sz, n) = (int(&args[0])?, int(&args[1])?);
            let (psz, pn) = sqliters_types::membudget::config_pagecache(sz, n);
            Ok(format_list(&[psz.to_string(), pn.to_string()]))
        }
        // test_malloc.c:882 test_alt_pcache: INSTALLFLAG ?DISCARDCHANCE? ?PRNGSEED? ?HIGHSTRESS?
        "sqlite3_config_alt_pcache" => {
            if args.is_empty() || args.len() > 4 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} INSTALLFLAG DISCARDCHANCE PRNGSEEED HIGHSTRESS\""
                )));
            }
            let int = |v: &String| {
                parse_tcl_int(v.trim())
                    .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{v}\"")))
            };
            let install_flag = int(&args[0])?;
            let discard_chance = if args.len() >= 2 { int(&args[1])? } else { 0 };
            let prng_seed = if args.len() >= 3 { int(&args[2])? } else { 0 };
            let high_stress = if args.len() >= 4 { int(&args[3])? } else { 0 };
            if !(0..=100).contains(&discard_chance) {
                return Err(TclControl::Error(
                    "discard-chance should be between 0 and 100".to_owned(),
                ));
            }
            sqliters_pager::set_alt_pcache(
                install_flag != 0,
                discard_chance as u32,
                prng_seed as u32,
                high_stress != 0,
            );
            Ok(String::new())
        }
        // test_malloc.c test_memdebug_fail: COUNTER ?-repeat N? ?-benigncnt VAR?
        "sqlite3_memdebug_fail" => {
            if args.is_empty() {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} COUNTER ?OPTIONS?\""
                )));
            }
            let int = |v: &String| {
                parse_tcl_int(v.trim())
                    .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{v}\"")))
            };
            let delay = int(&args[0])?;
            let mut repeat = 1;
            let mut benign_var: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                let opt = args[i].as_str();
                let is = |full: &str| opt.len() > 1 && full.starts_with(opt);
                if is("-repeat") {
                    let v = args.get(i + 1).ok_or_else(|| {
                        TclControl::Error(format!("option requires an argument: {opt}"))
                    })?;
                    repeat = int(v)?;
                } else if is("-benigncnt") {
                    let v = args.get(i + 1).ok_or_else(|| {
                        TclControl::Error(format!("option requires an argument: {opt}"))
                    })?;
                    benign_var = Some(v.clone());
                } else {
                    return Err(TclControl::Error(format!("unknown option: {opt}")));
                }
                i += 2;
            }
            let (benign, fail) = sqliters_types::membudget::memdebug_fail(delay, repeat);
            if let Some(var) = benign_var {
                interp.set_var(&var, benign.to_string()).map_err(TclControl::Error)?;
            }
            Ok(fail.to_string())
        }
        // test2.c testBitvecBuiltinTest: sqlite3BitvecBuiltinTest SIZE PROGRAM
        // (sqlite3_test_control(SQLITE_TESTCTRL_BITVEC_TEST, sz, aProg), main.c:4378)
        "sqlite3BitvecBuiltinTest" => {
            let [size, program] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} SIZE PROGRAM\"")));
            };
            let sz = parse_tcl_int(size.trim())
                .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{size}\"")))?;
            // "while( nProg<99 && *z ){ skip non-digits; aProg[nProg++] = atoi(z); skip digits }"
            let mut prog: Vec<i32> = Vec::new();
            let bytes = program.as_bytes();
            let mut z = 0usize;
            while prog.len() < 99 && z < bytes.len() {
                while z < bytes.len() && !bytes[z].is_ascii_digit() {
                    z += 1;
                }
                if z >= bytes.len() {
                    break;
                }
                let start = z;
                while z < bytes.len() && bytes[z].is_ascii_digit() {
                    z += 1;
                }
                prog.push(program[start..z].parse::<i64>().unwrap_or(0) as i32);
            }
            prog.resize(100, 0);
            let end = prog.len();
            prog[end - 1] = 0;
            let rc = sqliters_types::bitvec::bitvec_builtin_test(sz as i32, &mut prog);
            Ok(rc.to_string())
        }
        // test_malloc.c test_memdebug_pending
        "sqlite3_memdebug_pending" => {
            if !args.is_empty() {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name}\"")));
            }
            Ok(sqliters_types::membudget::memdebug_pending().to_string())
        }
        // test_malloc.c test_memdebug_dump (:496): the dump itself needs SQLITE_MEMDEBUG
        // (mem2.c), which the reference build does not define (malloc_count is -1)
        "sqlite3_memdebug_dump" => {
            if args.len() != 1 {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} FILENAME\"")));
            }
            Ok(String::new())
        }
        // test_malloc.c test_memdebug_malloc_count: -1 without SQLITE_MEMDEBUG
        "sqlite3_memdebug_malloc_count" => {
            if !args.is_empty() {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name}\"")));
            }
            Ok("-1".to_string())
        }
        "noop_zero" => Ok("0".to_string()),
        // test1.c:2963-3005 (`test_atomic_batch_write`): checks SQLITE_IOCAP_BATCH_ATOMIC
        // on the default VFS for PATH.
        "atomic_batch_write" => {
            if args.len() != 1 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} PATH\""
                )));
            }
            let path = interp.resolve_path(&args[0]);
            let vfs = host.borrow().disk_vfs();
            let supported = vfs
                .open(
                    Some(&path),
                    OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB,
                )
                .map(|mut f| {
                    let ok = (f.device_characteristics() & sqliters_vfs::IOCAP_BATCH_ATOMIC) != 0;
                    let _ = f.close();
                    ok
                })
                .unwrap_or(false);
            Ok(if supported { "1" } else { "0" }.to_string())
        }
        // test1.c:350 clang_sanitize_address: 1 for an AddressSanitizer build (never this one),
        // and also 1 "if( getenv("ENABLE_MISUSE")==0 )": the misuse tests only run when asked.
        "clang_sanitize_address" => Ok(if std::env::var_os("ENABLE_MISUSE").is_none() { "1" } else { "0" }.to_string()),
        // test_hexio.c:306 utf8_to_utf8 HEX: sqlite3Utf8To8() of the bytes, as hex
        "utf8_to_utf8" => {
            if !sqliters_types::debug_enabled() {
                return Err(TclControl::Error("[utf8_to_utf8] unavailable - SQLITE_DEBUG not defined".to_owned()));
            }
            let [hex] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} HEX\"")));
            };
            let digits: Vec<u8> = hex.bytes().collect();
            let mut bytes = Vec::with_capacity(digits.len() / 2);
            for pair in digits.chunks(2) {
                let h = |c: u8| (c as char).to_digit(16).unwrap_or(0) as u8;
                bytes.push((h(pair[0]) << 4) | pair.get(1).map_or(0, |c| h(*c)));
            }
            let out = sqliters_vdbe::utf::utf8_to_8(&bytes);
            Ok(out.iter().map(|b| format!("{b:02X}")).collect())
        }
        // test_hexio.c read_fts3varint BLOB VARNAME
        "read_fts3varint" => {
            let [blob, var] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} BLOB VARNAME\"")));
            };
            let bytes: Vec<u8> = blob.chars().map(|c| (c as u32 & 0xff) as u8).collect();
            // getFts3Varint: at most 9 bytes of 7 bits; the ninth contributes all its bits
            let mut v: u64 = 0;
            let mut n = 0usize;
            loop {
                let c = bytes.get(n).copied().unwrap_or(0) as u64;
                v |= (c & 0x7f) << (7 * n as u32);
                n += 1;
                if c & 0x80 == 0 || n >= 10 {
                    break;
                }
            }
            interp.set_var(var, (v as i64).to_string()).map_err(|e| TclControl::Error(e.to_string()))?;
            Ok(n.to_string())
        }
        // test_hexio.c make_fts3record ARGLIST
        "make_fts3record" => {
            let [list] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} LIST\"")));
            };
            let mut out: Vec<u8> = Vec::new();
            for el in crate::list::parse_list(list).map_err(TclControl::Error)? {
                if let Some(w) = parse_tcl_int(el.trim()) {
                    // putFts3Varint
                    let mut vu = w as u64;
                    loop {
                        out.push((vu & 0x7f) as u8 | 0x80);
                        vu >>= 7;
                        if vu == 0 {
                            break;
                        }
                    }
                    let l = out.len();
                    out[l - 1] &= 0x7f;
                } else {
                    out.extend_from_slice(el.as_bytes());
                }
            }
            interp.last_result_is_bytearray = true;
            Ok(out.into_iter().map(char::from).collect())
        }
        // test_func.c install_fts3_rank_function DB
        "install_fts3_rank_function" => {
            let [db] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} DB\"")));
            };
            let conn = {
                let h = host.borrow();
                let Some(id) = h.resolve_db_id(db) else {
                    return Err(TclControl::Error(format!("no such db: {db}")));
                };
                let Some(DbSlot::Present(d)) = h.dbs.get(&id) else {
                    return Err(TclControl::Error(format!("no such db: {db}")));
                };
                Arc::clone(&d.conn)
            };
            conn.create_scalar_function("rank", -1, FunctionFlags::NONE, move |args| {
                // rankfunc (test_func.c:859)
                let wrong = || SqliteError::new(sqliters_types::ErrorCode::Error, "wrong number of arguments to function rank()");
                if args.is_empty() {
                    return Err(wrong());
                }
                let blob: Vec<u8> = match &args[0].value {
                    Value::Blob(b) => b.clone(),
                    Value::Null => Vec::new(),
                    other => other.to_text_lossy().into_bytes(),
                };
                let a: Vec<i32> = blob.chunks_exact(4).map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
                let (mut n_phrase, mut n_col) = (0i64, 0i64);
                if a.len() >= 2 {
                    n_phrase = a[0] as i64;
                    n_col = a[1] as i64;
                }
                if a.len() as i64 != 2 + 3 * n_col * n_phrase {
                    return Err(SqliteError::new(
                        sqliters_types::ErrorCode::Error,
                        "invalid matchinfo blob passed to function rank()",
                    ));
                }
                if args.len() as i64 != 1 + n_col {
                    return Err(wrong());
                }
                let mut score = 0.0f64;
                for i_phrase in 0..n_phrase {
                    for i_col in 0..n_col {
                        let base = (2 + i_phrase * n_col * 3 + 3 * i_col) as usize;
                        let (hit, global) = (a[base], a[base + 1]);
                        let weight = match &args[i_col as usize + 1].value {
                            Value::Integer(i) => *i as f64,
                            Value::Real(f) => *f,
                            other => other.to_text_lossy().trim().parse::<f64>().unwrap_or(0.0),
                        };
                        if hit > 0 {
                            score += (hit as f64 / global as f64) * weight;
                        }
                    }
                }
                Ok(Value::Real(score).into())
            }).map_err(|e| TclControl::Error(e.to_string()))?;
            Ok(String::new())
        }
        // test1.c test_drop_modules: sqlite3_drop_modules DB ?NAME ...?
        "sqlite3_drop_modules" => {
            if args.is_empty() {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} DB\"")));
            }
            let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
            let keep: Vec<String> = args[1..].to_vec();
            conn.drop_modules(if args.len() > 1 { Some(&keep) } else { None })
                .map_err(|e| TclControl::Error(e.to_string()))?;
            Ok(String::new())
        }
        // fts3_test.c fts3_test_tokenizer_cmd: the pointer to the test tokenizer module as a
        // byte array
        "fts3_test_tokenizer" => {
            if !args.is_empty() {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} \"")));
            }
            interp.last_result_is_bytearray = true;
            Ok(sqliters_core::fts3_test_tokenizer_blob().into_iter().map(char::from).collect())
        }
        // fts3_test.c fts3_test_varint_cmd
        "fts3_test_varint" => {
            let [arg] = args else {
                return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} INTEGER\"")));
            };
            // Tcl_GetWideIntFromObj accepts a bignum of up to 64 bits and keeps its low 64 bits
            let t = arg.trim();
            let w: i64 = t
                .parse::<i64>()
                .ok()
                .or_else(|| t.parse::<u64>().ok().map(|u| u as i64))
                .or_else(|| t.strip_prefix('-').and_then(|m| m.parse::<u64>().ok()).map(|u| u.wrapping_neg() as i64))
                .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{arg}\"")))?;
            sqliters_core::fts3_test_varint(w).map_err(TclControl::Error)?;
            Ok(String::new())
        }
        // fts3_test.c fts3_configure_incr_load_cmd: test_fts3_node_chunksize and
        // test_fts3_node_chunk_threshold (FTS3_NODE_CHUNKSIZE, FTS3_NODE_CHUNK_THRESHOLD)
        "fts3_configure_incr_load" => {
            static CFG: std::sync::Mutex<(i64, i64)> = std::sync::Mutex::new((4096, 4 * 4096));
            if args.len() != 0 && args.len() != 2 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} ?CHUNKSIZE THRESHOLD?\""
                )));
            }
            let mut cfg = CFG.lock().unwrap();
            let ret = format!("{} {}", cfg.0, cfg.1);
            if args.len() == 2 {
                let a: i32 = args[0].trim().parse().map_err(|_| TclControl::Error(format!("expected integer but got \"{}\"", args[0])))?;
                let b: i32 = args[1].trim().parse().map_err(|_| TclControl::Error(format!("expected integer but got \"{}\"", args[1])))?;
                *cfg = (a as i64, b as i64);
            }
            Ok(ret)
        }
        // fts3_test.c fts3_near_match_cmd: fts3_near_match DOCUMENT EXPR ?OPTION VALUE?...
        "fts3_near_match" => {
            if args.len() < 2 || args.len() % 2 == 1 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{invoked_name} DOCUMENT EXPR ?OPTION VALUE?...\""
                )));
            }
            let mut phrasecount: Option<String> = None;
            let mut i = 2;
            while i < args.len() {
                if !args[i].is_empty() && "-phrasecountvar".starts_with(args[i].as_str()) {
                    phrasecount = Some(args[i + 1].clone());
                } else {
                    return Err(TclControl::Error(format!(
                        "bad option \"{}\": must be -phrasecountvar", args[i]
                    )));
                }
                i += 2;
            }
            let doc: Vec<Vec<u8>> = crate::list::parse_list(&args[0]).map_err(TclControl::Error)?
                .into_iter().map(String::into_bytes).collect();
            let expr = crate::list::parse_list(&args[1]).map_err(TclControl::Error)?;
            let n_phrase = (expr.len() + 1) / 2;
            let mut phrases = Vec::new();
            for ii in 0..n_phrase {
                let toks = crate::list::parse_list(&expr[ii * 2]).map_err(TclControl::Error)?;
                if toks.len() > 12 {
                    return Err(TclControl::Error("Too many tokens in phrase".to_owned()));
                }
                phrases.push(sqliters_core::Fts3NearPhrase {
                    n_near: 0,
                    tokens: toks.into_iter().map(String::into_bytes).collect(),
                });
            }
            for ii in 1..n_phrase {
                let z = &expr[2 * ii - 1];
                phrases[ii].n_near = z.trim().parse().map_err(|_| {
                    TclControl::Error(format!("expected integer but got \"{z}\""))
                })?;
            }
            let counts = sqliters_core::fts3_near_match_counts(&doc, &phrases);
            let total: i32 = counts.iter().sum();
            if let Some(var) = phrasecount {
                let list = counts.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(" ");
                interp.set_var(&var, list).map_err(|e| TclControl::Error(e.to_string()))?;
            }
            Ok(i32::from(total > 0).to_string())
        }
        // fts3_test.c fts3_may_be_corrupt: sqlite3_fts3_may_be_corrupt ?BOOLEAN?
        "fts3_may_be_corrupt" => {
            static FTS3_MAY_BE_CORRUPT: AtomicBool = AtomicBool::new(true);
            match args {
                [] => {}
                [value] => {
                    let new = parse_tcl_bool(value).map_err(TclControl::Error)?;
                    let old = FTS3_MAY_BE_CORRUPT.swap(new, Ordering::SeqCst);
                    return Ok(i32::from(old).to_string());
                }
                _ => return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} ?BOOLEAN?\""))),
            }
            Ok(i32::from(FTS3_MAY_BE_CORRUPT.load(Ordering::SeqCst)).to_string())
        }
        _ => Err(TclControl::Error(format!(
            "invalid command name \"{invoked_name}\""
        ))),
    }
}

fn cmd_pending_byte(host: &SharedHost, cmd_name: &str, args: &[String]) -> TclResult<String> {
    match args.len() {
        0 => Ok(get_pending_byte_str(host)),
        1 => {
            let val = parse_tcl_int(args[0].trim()).ok_or_else(|| {
                TclControl::Error(format!("expected integer but got \"{}\"", args[0]))
            })?;
            if val == 0 {
                return Ok(get_pending_byte_str(host));
            }
            if val < 0 {
                return Err(TclControl::Error(format!(
                    "invalid pending byte offset: {}",
                    args[0]
                )));
            }
            set_pending_byte_str(host, &args[0])
                .map(|old| old.to_string())
                .map_err(TclControl::Error)
        }
        _ => Err(TclControl::Error(format!(
            "wrong # args: should be \"{cmd_name} ?PENDING-BYTE?\""
        ))),
    }
}

/// tester.tcl's sqlite3 proc: `[lindex $args 0] cache size 3` on every connection it opens.
const TESTER_EVAL_CACHE_LIMIT: usize = 3;

fn set_tester_eval_cache(host: &SharedHost, cmd_name: &str) {
    let name = cmd_name.strip_prefix("::").unwrap_or(cmd_name);
    let mut h = host.borrow_mut();
    if let Some(HostCmdTarget::Db(db_id)) = h.cmd_table.get(name).cloned()
        && let Some(DbSlot::Present(db)) = h.dbs.get_mut(&db_id)
    {
        db.eval_cache_limit = TESTER_EVAL_CACHE_LIMIT;
    }
}

#[cfg(feature = "sqllog")]
fn sync_sqllog_from_tcl_env(interp: &TclInterp) {
    let dir = interp.get_var("::env(SQLITE_SQLLOG_DIR)").ok().filter(|s| !s.is_empty());
    let reuse = interp
        .get_var("::env(SQLITE_SQLLOG_REUSE_FILES)")
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .is_none_or(|v| v != 0);
    let conditional = interp.get_var("::env(SQLITE_SQLLOG_CONDITIONAL)").is_ok();
    sqliters_core::sqllog::init_from_config(dir, reuse, conditional);
}

fn open_db_cmd(host: &SharedHost, interp: &mut TclInterp, args: &[String]) -> TclResult<String> {
    if args.is_empty() {
        return Err(TclControl::Error("wrong # args to sqlite3".to_string()));
    }
    #[cfg(feature = "sqllog")]
    {
        let need_init = {
            let mut h = host.borrow_mut();
            if !h.sqlite_initialized {
                h.sqlite_initialized = true;
                true
            } else {
                false
            }
        };
        if need_init {
            sync_sqllog_from_tcl_env(interp);
        }
    }
    if args[0] == "-version" {
        return Ok(sqliters_types::SQLITE_VERSION.to_string());
    }
    if args[0] == "-has-codec" {
        return Ok("0".to_string());
    }
    let handle_name = args[0].strip_prefix("::").unwrap_or(&args[0]).to_string();
    // Per `tclsqlite.c:DbMain` (`zArg = (objc>=3) ? Tcl_GetString(objv[2]) : ""`),
    // omitting the filename opens an isolated private temporary database (`""`), NOT `:memory:`.
    let raw_path = args.get(1).map_or("", String::as_str);

    let mut readonly = false;
    let mut create = true;
    let mut uri = false;
    let mut nofollow = false;
    let mut requested_vfs: Option<&str> = None;
    let mut i = 2;
    while i + 1 < args.len() {
        match args[i].as_str() {
            "-readonly" => readonly = parse_tcl_bool(&args[i + 1]).unwrap_or(false),
            "-create" => create = parse_tcl_bool(&args[i + 1]).unwrap_or(true),
            "-uri" => uri = parse_tcl_bool(&args[i + 1]).unwrap_or(false),
            "-nofollow" => nofollow = parse_tcl_bool(&args[i + 1]).unwrap_or(false),
            "-vfs" => requested_vfs = Some(args[i + 1].as_str()),
            _ => {}
        }
        i += 2;
    }

    let (mut opts, vfs) = {
        let mut h = host.borrow_mut();
        h.sqlite_initialized = true;
        let uri_vfs = (uri || h.default_uri)
            .then(|| Connection::uri_selected_vfs_name(raw_path))
            .flatten();
        let selected_vfs = uri_vfs.as_deref().or(requested_vfs);
        let vfs = match selected_vfs {
            None | Some("") => h.disk_vfs(),
            Some("memdb") if uri_vfs.is_some() => h.disk_vfs(),
            // `-vfs memdb` (memdb.c memdbOpen): the file name selects the in-memory database
            Some("memdb") => sqliters_vfs::MemoryVfs::for_sqlite_uri(raw_path, h.lock_geometry) as Arc<dyn Vfs>,
            Some(name) => sqliters_vfs::vfs_find(Some(name))
                .ok_or_else(|| TclControl::Error(format!("no such vfs: {name}")))?,
        };
        (h.open_options(), vfs)
    };
    opts.uri |= uri;
    let mut base_flags = if readonly {
        OpenFlags::READONLY
    } else if create {
        OpenFlags::READWRITE | OpenFlags::CREATE
    } else {
        OpenFlags::READWRITE
    };
    if uri {
        base_flags = OpenFlags(base_flags.0 | OpenFlags::URI.0);
    }
    if nofollow {
        base_flags = OpenFlags(base_flags.0 | OpenFlags::NOFOLLOW.0);
    }

    let path = if raw_path.is_empty() {
        None
    } else if raw_path == ":memory:" {
        base_flags = base_flags | OpenFlags::MEMORY;
        Some(PathBuf::from(raw_path))
    } else if opts.uri && raw_path.starts_with("file:") {
        Some(PathBuf::from(resolve_file_uri_in_cwd(raw_path, &interp.cwd)))
    } else {
        // unixFullPathname(): "osGetcwd(zPwd, ...)" for a relative name; failure is
        // SQLITE_CANTOPEN (os_unix.c:7060-7064)
        #[cfg(unix)]
        if !raw_path.starts_with('/') && sqliters_vfs::getcwd_fails() {
            return Err(TclControl::Error(ErrorCode::CantOpen.as_str().to_owned()));
        }
        Some(interp.resolve_path(raw_path))
    };
    let conn = {
        let _interp = enter_interp_scope(interp);
        // (DbMain reports sqlite3_errmsg(): the text of the result code, unless the open set
        // its own message - a URI, VFS or access-mode error)
        Connection::open_with_vfs_and_options(vfs, path.as_deref(), base_flags, opts)
            .map_err(|e| {
                if matches!(e.code, ErrorCode::Error | ErrorCode::Perm) {
                    TclControl::Error(sqlite_err_text(&e))
                } else {
                    TclControl::Error(ErrorCode::from_raw_primary(e.extended_code & 0xff).as_str().to_owned())
                }
            })?
    };
    let _ = conn.set_working_dir(Some(interp.cwd.clone()));
    let _ = conn.set_enable_test_functions(true);
    // (testfixture is built with SQLITE_ENABLE_PERCENTILE)
    let _ = conn.register_percentile_functions();

    // Per `tclsqlite.c:DbMain`, only after the new connection opens successfully do we
    // replace any existing Tcl command of the same name (running its delete hook once).
    interp.remove_non_host_cmd(&handle_name);
    delete_host_cmd_if_exists(host, interp, &handle_name);

    let _ = host.borrow_mut().register_new_db(handle_name, conn);
    Ok(String::new())
}

/// test6.c processDevSymArgs: `-sectorsize N` and `-characteristics LIST` pairs; the settings
/// the arguments gave (`setSectorsize` / `setDeviceChar`).
fn process_devsym_args(args: &[String]) -> TclResult<(Option<i32>, Option<i32>)> {
    const CHARACTERISTICS: &[(&str, i32)] = &[
        ("atomic", 0x01),
        ("atomic512", 0x02),
        ("atomic1k", 0x04),
        ("atomic2k", 0x08),
        ("atomic4k", 0x10),
        ("atomic8k", 0x20),
        ("atomic16k", 0x40),
        ("atomic32k", 0x80),
        ("atomic64k", 0x100),
        ("sequential", sqliters_vfs::IOCAP_SEQUENTIAL as i32),
        ("safe_append", sqliters_vfs::IOCAP_SAFE_APPEND as i32),
        ("powersafe_overwrite", sqliters_vfs::IOCAP_POWERSAFE_OVERWRITE as i32),
        ("batch-atomic", 0x4000),
    ];
    let mut sector_size = None;
    let mut characteristics = None;
    for option in args.chunks(2) {
        let [flag, value] = option else {
            return Err(TclControl::Error(format!(
                "Option requires an argument: \"{}\"", option[0]
            )));
        };
        if flag.len() >= 2 && "-sectorsize".starts_with(flag) {
            let size = parse_tcl_int(value)
                .and_then(|size| i32::try_from(size).ok())
                .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{value}\"")))?;
            sector_size = Some(size);
        } else if flag.len() >= 2 && "-characteristics".starts_with(flag) {
            let mut bits = 0;
            for name in parse_list(value).map_err(TclControl::Error)? {
                let lowercase = name.to_ascii_lowercase();
                if let Some((_, bit)) = CHARACTERISTICS.iter().find(|(name, _)| *name == lowercase) {
                    bits |= *bit;
                    continue;
                }
                let mut candidates = CHARACTERISTICS
                    .iter()
                    .filter(|(name, _)| name.starts_with(&lowercase));
                match (candidates.next(), candidates.next()) {
                    (Some((_, bit)), None) => bits |= *bit,
                    _ => {
                        return Err(TclControl::Error(format!("invalid device characteristic: {name}")));
                    }
                }
            }
            characteristics = Some(bits);
        } else {
            return Err(TclControl::Error(format!(
                "Bad option: \"{flag}\" - must be \"-characteristics\" or \"-sectorsize\""
            )));
        }
    }
    Ok((sector_size, characteristics))
}

/// test6.c crashParamsObjCmd: `sqlite3_crashparams ?OPTIONS? DELAY CRASHFILE`.
fn cmd_crashparams(args: &[String]) -> TclResult<String> {
    if args.len() < 2 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_crashparams ?OPTIONS? DELAY CRASHFILE\"".to_owned(),
        ));
    }
    let crash_file = &args[args.len() - 1];
    if crash_file.len() >= 500 {
        return Err(TclControl::Error(format!("Filename is too long: \"{crash_file}\"")));
    }
    let delay = &args[args.len() - 2];
    let delay = parse_tcl_int(delay)
        .and_then(|d| i32::try_from(d).ok())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{delay}\"")))?;
    let (sector_size, characteristics) = process_devsym_args(&args[..args.len() - 2])?;
    crate::crash::set_params(
        characteristics.unwrap_or(-1),
        sector_size.unwrap_or(-1),
        delay,
        crash_file,
    )
    .map_err(TclControl::Error)?;
    Ok(String::new())
}

/// test6.c crashEnableCmd: `sqlite3_crash_enable ENABLE ?DEFAULT?`.
fn cmd_crash_enable(host: &SharedHost, cmd_name: &str, args: &[String]) -> TclResult<String> {
    if args.is_empty() || args.len() > 2 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{cmd_name} ENABLE ?DEFAULT?\""
        )));
    }
    let bool_arg = |value: &String| {
        parse_tcl_bool(value)
            .map_err(|_| TclControl::Error(format!("expected boolean value but got \"{value}\"")))
    };
    let enable = bool_arg(&args[0])?;
    let make_default = match args.get(1) {
        Some(value) => bool_arg(value)?,
        None => false,
    };
    let h = host.borrow_mut();
    // (sqlite3_vfs_find(0): the default VFS at the time of enabling)
    let orig = h.disk_vfs();
    match crate::crash::enable(enable, || orig) {
        Some(true) => {
            if let Some(vfs) = crate::crash::current() {
                sqliters_vfs::vfs_register(vfs, make_default);
            }
        }
        Some(false) => sqliters_vfs::vfs_unregister("crash"),
        None => {}
    }
    Ok(String::new())
}

fn cmd_simulate_device(host: &SharedHost, args: &[String]) -> TclResult<String> {
    let (sector_size, characteristics) = process_devsym_args(args)?;
    let sector_size = match sector_size {
        Some(size) if size >= 0 => size,
        _ => 512,
    };
    let characteristics = characteristics.unwrap_or(0);
    let mut host = host.borrow_mut();
    if let Some(device) = host
        .named_vfs
        .get("devsym")
        .filter(|vfs| vfs.lock_geometry() == host.lock_geometry)
        .and_then(|vfs| vfs.device.as_ref())
    {
        device.sector_size.store(sector_size, Ordering::Relaxed);
        device.characteristics.store(characteristics, Ordering::Relaxed);
    } else {
        let vfs = Arc::new(HarnessVfs {
            inner: OsVfs::with_lock_geometry(host.lock_geometry),
            counters: Arc::clone(&host.vfs_counters),
            clock_seconds: Arc::clone(&host.clock_seconds),
            test_name: Some("devsym".to_owned()),
            io_version: 3,
            script: None,
            wal_index_vfs: None,
            device: Some(Arc::new(TestDevice::new(sector_size, characteristics))),
            max_pathname: 512,
        });
        host.named_vfs.insert("devsym".to_owned(), Arc::clone(&vfs));
        sqliters_vfs::vfs_register(vfs, false);
    }
    Ok(String::new())
}

fn cmd_test_sqlite3_log(host: &SharedHost, name: &str, args: &[String]) -> TclResult<String> {
    let callback: Option<sqliters_types::test_diagnostics::LogCallback> = match args {
        [script] if !script.is_empty() => {
            let prefix = parse_list(script).map_err(TclControl::Error)?;
            let owner = Rc::downgrade(host);
            Some(Rc::new(move |code, message| {
                if owner.upgrade().is_some() {
                    let mut words = prefix.clone();
                    words.extend([sqlite_err_name(code).to_owned(), message.to_owned()]);
                    let _ = eval_global_in_active_interp(&format_list(&words));
                }
            }))
        }
        [] | [_] => None,
        _ => {
            return Err(TclControl::Error(format!(
                "wrong # args: should be \"{name} SCRIPT\""
            )));
        }
    };
    sqliters_types::test_diagnostics::set_log_callback(callback);
    Ok(String::new())
}

fn cmd_testvfs(host: &SharedHost, interp: &mut TclInterp, args: &[String]) -> TclResult<String> {
    let Some((name, options)) = args.split_first() else {
        return Err(TclControl::Error(
            "wrong # args: should be \"testvfs NAME ?OPTIONS?\"".to_owned(),
        ));
    };
    let mut io_version = 3;
    let mut max_pathname = 512usize;
    let mut make_default = false;
    let mut no_shm = false;
    let mut full_shm = false;
    // (testvfs_cmd, test_vfs.c: "VFSNAME ?-noshm BOOL? ...": every switch takes a value, and
    // may be abbreviated to at least three characters)
    if options.len() % 2 != 0 {
        return Err(TclControl::Error(
            "wrong # args: should be \"testvfs VFSNAME ?-noshm BOOL? ?-fullshm BOOL? ?-default BOOL? ?-mxpathname INT? ?-szosfile INT? ?-iversion INT?\"".to_owned(),
        ));
    }
    let int_arg = |value: &String| {
        parse_tcl_int(value)
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{value}\"")))
    };
    for option in options.chunks(2) {
        let [flag, value] = option else { unreachable!() };
        let is = |full: &str| flag.len() > 2 && full.starts_with(flag.as_str());
        if is("-noshm") {
            no_shm = parse_tcl_bool(value).map_err(TclControl::Error)?;
            if no_shm {
                full_shm = false;
            }
        } else if is("-default") {
            make_default = parse_tcl_bool(value).map_err(TclControl::Error)?;
        } else if is("-mxpathname") {
            max_pathname = int_arg(value)?.max(0) as usize;
        } else if is("-szosfile") {
            int_arg(value)?;
        } else if is("-iversion") {
            io_version = int_arg(value)?;
        } else if is("-fullshm") {
            full_shm = parse_tcl_bool(value).map_err(TclControl::Error)?;
            if full_shm {
                no_shm = false;
            }
        } else {
            return Err(TclControl::Error(
                "wrong # args: should be \"testvfs VFSNAME ?-noshm BOOL? ?-fullshm BOOL? ?-default BOOL? ?-mxpathname INT? ?-szosfile INT? ?-iversion INT?\"".to_owned(),
            ));
        }
    }
    interp.remove_non_host_cmd(name);
    delete_host_cmd_if_exists(host, interp, name);
    let mut h = host.borrow_mut();
    let vfs = Arc::new(HarnessVfs {
        inner: OsVfs::with_lock_geometry(h.lock_geometry),
        counters: Arc::clone(&h.vfs_counters),
        clock_seconds: Arc::clone(&h.clock_seconds),
        test_name: Some(name.clone()),
        io_version: if no_shm { 1 } else { io_version },
        script: Some(Arc::new(Mutex::new(TestVfsScript {
            prefix: String::new(),
            events: TestVfsEvent::EVENTS.into_iter().fold(0, |mask, event| mask | event.mask()),
            full_fault: TestVfsFullFault::default(),
            ioerr_fault: TestVfsFullFault::default(),
            cantopen_fault: TestVfsFullFault::default(),
        }))),
        wal_index_vfs: (!full_shm && !no_shm && io_version >= 2)
            .then(|| Arc::new(MemoryVfs::with_lock_geometry(h.lock_geometry))),
        device: Some(Arc::new(TestDevice::new(-1, -1))),
        max_pathname,
    });
    h.named_vfs.insert(name.clone(), Arc::clone(&vfs));
    sqliters_vfs::vfs_register(vfs, make_default);
    h.cmd_table.insert(name.clone(), HostCmdTarget::Builtin("testvfs_instance"));
    Ok(name.clone())
}

fn cmd_testvfs_instance(host: &SharedHost, interp: &mut TclInterp, name: &str, args: &[String]) -> TclResult<String> {
    if let [action] = args && action == "delete" {
        let mut h = host.borrow_mut();
        h.named_vfs.remove(name);
        sqliters_vfs::vfs_unregister(name);
        h.cmd_table.remove(name);
        return Ok(String::new());
    }
    let vfs = host
        .borrow()
        .named_vfs
        .get(name)
        .cloned()
        .ok_or_else(|| TclControl::Error(format!("no such vfs: {name}")))?;
    if let Some((action, rest)) = args.split_first()
        && let Some(device) = &vfs.device
    {
        match (action.as_str(), rest) {
            ("devchar", [] | [_]) => return testvfs_devchar(device, rest.first()),
            ("devchar", _) => {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{name} devchar ?ATTR-LIST?\""
                )));
            }
            ("sectorsize", [] | [_]) => {
                if let [size] = rest {
                    let size = parse_tcl_int(size).and_then(|n| i32::try_from(n).ok())
                        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{size}\"")))?;
                    device.sector_size.store(size, Ordering::Relaxed);
                }
                return Ok(device.sector_size.load(Ordering::Relaxed).to_string());
            }
            ("sectorsize", _) => {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{name} sectorsize ?VALUE?\""
                )));
            }
            _ => {}
        }
    }
    let mut config = vfs
        .script
        .as_ref()
        .expect("named VFS script configuration")
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    match args.split_first() {
        Some((action, rest))
            if (action.len() >= 2 && "fullerr".starts_with(action.as_str()))
                || (!action.is_empty() && "ioerr".starts_with(action.as_str()))
                || (!action.is_empty() && "cantopenerr".starts_with(action.as_str())) =>
        {
            // (CMD_IOERR / CMD_FULLERR / CMD_CANTOPENERR: "?CNT PERSIST?"; returns the number of faults injected)
            let fault = if "fullerr".starts_with(action.as_str()) {
                &mut config.full_fault
            } else if "ioerr".starts_with(action.as_str()) {
                &mut config.ioerr_fault
            } else {
                &mut config.cantopen_fault
            };
            let previous = std::mem::take(fault);
            match rest {
                [] => {}
                [count, persistent] => {
                    let count = parse_tcl_int128(count)
                        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{count}\"")))?;
                    let int_limit = i128::from(u32::MAX);
                    if !(-int_limit..=int_limit).contains(&count) {
                        return Err(TclControl::Error("integer value too large to represent".to_owned()));
                    }
                    let persistent = parse_tcl_bool(persistent).map_err(TclControl::Error)?;
                    fault.countdown = Some((count as i32, persistent));
                }
                _ => return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{name} {action} ?CNT PERSIST?\""
                ))),
            }
            Ok(previous.hits.to_string())
        }
        Some((action, rest)) if action == "script" => {
            if let [prefix] = rest {
                config.prefix.clone_from(prefix);
            } else if !rest.is_empty() {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{name} script ?SCRIPT?\""
                )));
            }
            Ok(config.prefix.clone())
        }
        Some((action, rest)) if action == "shm" && (rest.len() == 1 || rest.len() == 2) => {
            // (TESTVFS shm FILE ?VALUE?: the wal-index buffer of FILE's full path)
            drop(config);
            let path = vfs.inner.full_pathname(&interp.resolve_path(&rest[0]))
                .map_err(|_| TclControl::Error(format!("failed to get full path: {}", rest[0])))?;
            let new_bytes = rest.get(1).map(|v| v.chars().map(|c| (c as u32 & 0xff) as u8).collect::<Vec<u8>>());
            let content = vfs.wal_index_vfs.as_ref()
                .map(|m| m.test_shm_contents(&path, new_bytes.as_deref()))
                .transpose()
                .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?
                .flatten()
                .ok_or_else(|| TclControl::Error(format!("no such file: {}", rest[0])))?;
            interp.last_result_is_bytearray = true;
            Ok(content.iter().map(|&b| char::from(b)).collect())
        }
        Some((action, _)) if action == "shm" => Err(TclControl::Error(format!(
            "wrong # args: should be \"{name} shm FILE ?VALUE?\""
        ))),
        Some((action, [list])) if action == "filter" => {
            let mut events = 0;
            for method in parse_list(list).map_err(TclControl::Error)? {
                let event = TestVfsEvent::EVENTS.into_iter().find(|event| event.name() == method)
                    .ok_or_else(|| TclControl::Error(format!("unsupported testvfs event: {method}")))?;
                events |= event.mask();
            }
            config.events = events;
            Ok(String::new())
        }
        _ => Err(TclControl::Error("unsupported testvfs method".to_owned())),
    }
}

fn testvfs_devchar(device: &TestDevice, values: Option<&String>) -> TclResult<String> {
    const FLAGS: &[(&str, i32)] = &[
        ("default", -1),
        ("atomic", 0x01),
        ("atomic512", 0x02),
        ("atomic1k", 0x04),
        ("atomic2k", 0x08),
        ("atomic4k", 0x10),
        ("atomic8k", 0x20),
        ("atomic16k", 0x40),
        ("atomic32k", 0x80),
        ("atomic64k", 0x100),
        ("sequential", sqliters_vfs::IOCAP_SEQUENTIAL as i32),
        ("safe_append", sqliters_vfs::IOCAP_SAFE_APPEND as i32),
        ("undeletable_when_open", sqliters_vfs::IOCAP_UNDELETABLE_WHEN_OPEN as i32),
        ("powersafe_overwrite", sqliters_vfs::IOCAP_POWERSAFE_OVERWRITE as i32),
        ("immutable", 0x2000),
        ("batch_atomic", sqliters_vfs::IOCAP_BATCH_ATOMIC as i32),
    ];
    if let Some(values) = values {
        let names = parse_list(values).map_err(TclControl::Error)?;
        let mut mask = 0x10000000;
        for name in &names {
            let exact = FLAGS.iter().find(|(flag, _)| *flag == name.as_str());
            let mut prefixes = FLAGS.iter().filter(|(flag, _)| flag.starts_with(name.as_str()));
            let matched = exact.or_else(|| {
                let first = prefixes.next();
                if name.is_empty() || prefixes.next().is_some() { None } else { first }
            });
            let Some((_, flag)) = matched else {
                return Err(TclControl::Error(format!("invalid device characteristic: {name}")));
            };
            if *flag < 0 && names.len() > 1 {
                return Err(TclControl::Error(format!("bad flags: {values}")));
            }
            mask |= *flag;
        }
        device.characteristics.store(mask, Ordering::Relaxed);
    }
    let mask = device.characteristics.load(Ordering::Relaxed);
    Ok(format_list(&FLAGS.iter().filter_map(|(name, flag)| (mask & flag != 0).then_some(*name))
        .collect::<Vec<_>>()))
}

fn dispatch_db_method(
    host: &SharedHost,
    interp: &mut TclInterp,
    db_name: &str,
    db_id: DbId,
    args: &[String],
) -> TclResult<String> {
    if args.is_empty() {
        return Err(TclControl::Error(format!("wrong # args: should be \"{db_name} SUBCOMMAND ...\"")));
    }
    // tclsqlite.c DbObjCmd(): Tcl_GetIndexFromObj (a unique prefix names a method), then the
    // argument count each method checks
    let resolved = tclsqlite_method(&args[0])?;
    if let Some(usage) = tclsqlite_wrong_args(resolved, args.len() + 1) {
        return Err(TclControl::Error(format!("wrong # args: should be \"{db_name} {resolved} {usage}\"")));
    }
    let sub = resolved;
    match sub {
        "close" => {
            let _interp = enter_interp_scope(interp);
            with_function_destructor_result(|| db_close_cmd(host, db_name, db_id))
        }
        "nullvalue" | "null" => {
            let mut h = host.borrow_mut();
            let Some(DbSlot::Present(db)) = h.dbs.get_mut(&db_id) else {
                return Err(TclControl::Error(format!("unknown db {db_name}")));
            };
            if let Some(nv) = args.get(1) {
                db.nullvalue = nv.clone();
                DB_NULLVALUES.with(|m| m.borrow_mut().insert(db_id.0, nv.clone()));
            }
            Ok(db.nullvalue.clone())
        }
        "format" => db_format_cmd(host, interp, db_id, args),
        "changes" => {
            let h = host.borrow();
            let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
                return Err(TclControl::Error(format!("unknown db {db_name}")));
            };
            Ok(db.conn.changes().to_string())
        }
        "total_changes" => {
            let h = host.borrow();
            let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
                return Err(TclControl::Error(format!("unknown db {db_name}")));
            };
            Ok(db.conn.total_changes().to_string())
        }
        "last_insert_rowid" => {
            let h = host.borrow();
            let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
                return Err(TclControl::Error(format!("unknown db {db_name}")));
            };
            Ok(db.conn.last_insert_rowid().to_string())
        }
        "errorcode" => {
            let h = host.borrow();
            let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
                return Err(TclControl::Error(format!("unknown db {db_name}")));
            };
            Ok(h.db_result_code(db_id, db.last_errcode, db.last_extended_errcode).to_string())
        }
        "complete" => {
            let sql = args.get(1).map_or("", String::as_str);
            Ok(if sqliters_syntax::is_complete(sql) {
                "1"
            } else {
                "0"
            }
            .to_string())
        }
        "version" => {
            if args.len() == 1 {
                Ok(sqliters_types::SQLITE_VERSION.to_string())
            } else {
                let mut i = 1;
                let mut out = String::new();
                while i < args.len() {
                    if args[i] == "-last-stmt-ptr" {
                        let h = host.borrow();
                        let ptr = match h.dbs.get(&db_id) {
                            Some(DbSlot::Present(db)) => db
                                .eval_statements
                                .front()
                                .and_then(|s| s.handle_id_raw())
                                .map_or_else(|| "0x0".to_owned(), |id| format!("ptr:0x{id:x}")),
                            _ => "0x0".to_owned(),
                        };
                        out = ptr;
                        i += 1;
                    } else if args[i] == "-use-legacy-prepare" && i + 1 < args.len() {
                        i += 2;
                    } else {
                        return Err(TclControl::Error(format!(
                            "unknown argument: {}",
                            args[i]
                        )));
                    }
                }
                Ok(out)
            }
        }
        "eval" => db_eval(host, interp, db_id, &args[1..]),
        "one" | "onecolumn" | "exists" => {
            let sql = args.get(1).map_or("", String::as_str);
            db_eval_first(host, interp, db_id, sql, sub == "exists")
        }
        "interrupt" => {
            let ih = {
                let h = host.borrow();
                let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
                    return Err(TclControl::Error(format!("unknown db {db_name}")));
                };
                db.conn.interrupt_handle()
            };
            ih.interrupt();
            Ok(String::new())
        }
        "transaction" => db_transaction_cmd(host, interp, db_name, db_id, args),
        "timeout" => {
            if let Some(ms_str) = args.get(1) {
                let ms = parse_tcl_int(ms_str.trim()).ok_or_else(|| {
                    TclControl::Error(format!("expected integer but got \"{ms_str}\""))
                })?;
                let conn = {
                    let h = host.borrow();
                    let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
                        return Err(TclControl::Error(format!("unknown db {db_name}")));
                    };
                    Arc::clone(&db.conn)
                };
                let timeout_ms = if ms <= 0 { 0u64 } else { ms as u64 };
                conn.busy_timeout(timeout_ms)
                    .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
            }
            Ok(String::new())
        }
        "status" => {
            let h = host.borrow();
            match args.get(1).map(|s| s.as_str()) {
                Some("vmstep") => {
                    let count = match h.dbs.get(&db_id) {
                        Some(DbSlot::Present(db)) => db.last_vmstep,
                        Some(DbSlot::Closing { last_vmstep, .. }) => *last_vmstep,
                        None => 0,
                    };
                    Ok(count.to_string())
                }
                Some("sort") => {
                    let count = match h.dbs.get(&db_id) {
                        Some(DbSlot::Present(db)) => db.last_sort,
                        Some(DbSlot::Closing { last_sort, .. }) => *last_sort,
                        None => 0,
                    };
                    Ok(count.to_string())
                }
                Some("step") => {
                    let count = match h.dbs.get(&db_id) {
                        Some(DbSlot::Present(db)) => db.last_step,
                        Some(DbSlot::Closing { last_step, .. }) => *last_step,
                        None => 0,
                    };
                    Ok(count.to_string())
                }
                Some("autoindex") => {
                    let count = match h.dbs.get(&db_id) {
                        Some(DbSlot::Present(db)) => db.last_autoindex,
                        Some(DbSlot::Closing { last_autoindex, .. }) => *last_autoindex,
                        None => 0,
                    };
                    Ok(count.to_string())
                }
                _ => Err(TclControl::Error(
                    "bad argument: should be autoindex, step, sort or vmstep".to_string(),
                )),
            }
        }
        "deserialize" => db_deserialize_cmd(host, db_name, db_id, &args[1..]),
        // tclsqlite.c DB_SERIALIZE: sqlite3_serialize() of the schema (main by default); a
        // database it cannot serialize gives an empty byte array
        "serialize" => {
            if args.len() != 1 && args.len() != 2 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{db_name} serialize ?DATABASE?\""
                )));
            }
            let schema = args.get(1).map_or("main", String::as_str).to_owned();
            let (conn, _) = checkout_db_conn(host, db_id)?;
            let data = conn.serialize(&schema).ok().flatten().unwrap_or_default();
            drop(conn);
            Ok(data.into_iter().map(char::from).collect())
        }
        "config" => db_config_subcmd(host, db_name, db_id, &args[1..]),
        "function" | "func" => {
            let _interp = enter_interp_scope(interp);
            with_function_destructor_result(|| db_function_cmd(host, db_name, db_id, &args[1..], None))
        }
        "collate" => {
            let _interp = enter_interp_scope(interp);
            db_collate_cmd(host, db_name, db_id, &args[1..], None)
        }
        "busy" => db_busy_cmd(host, db_name, db_id, &args[1..]),
        "progress" => db_progress_cmd(host, db_name, db_id, &args[1..], None),
        "authorizer" | "auth" => db_authorizer_cmd(host, db_name, db_id, &args[1..], None),
        "update_hook" => db_update_hook_cmd(host, db_name, db_id, &args[1..]),
        "preupdate" => db_preupdate_cmd(host, db_name, db_id, &args[1..]),
        "commit_hook" => db_commit_hook_cmd(host, db_name, db_id, &args[1..]),
        "rollback_hook" => db_rollback_hook_cmd(host, db_name, db_id, &args[1..]),
        "trace" => db_trace_cmd(host, db_name, db_id, &args[1..]),
        "trace_v2" => db_trace_v2_cmd(host, db_name, db_id, &args[1..]),
        "wal_hook" => db_wal_hook_cmd(host, db_name, db_id, &args[1..]),
        "unlock_notify" => db_unlock_notify_cmd(host, interp, db_name, db_id, &args[1..]),
        "incrblob" => {
            // (sqlite3_blob_open runs the test VFS's xAccess script: the interpreter is in scope)
            let _interp = enter_interp_scope(interp);
            db_incrblob_cmd(host, db_name, db_id, &args[1..], None)
        }
        "backup" => db_backup_or_restore_cmd(host, interp, db_name, db_id, false, &args[1..]),
        "restore" => db_backup_or_restore_cmd(host, interp, db_name, db_id, true, &args[1..]),
        "cache" => {
            let _interp = enter_interp_scope(interp);
            db_cache_cmd(host, db_id, &args[1..])
        }
        "erroroffset" => Ok(c_error_offset(host, db_name).to_string()),
        "collation_needed" => {
            // tclsqlite.c DB_COLLATION_NEEDED: SCRIPT runs with the name appended
            if args.len() != 2 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{db_name} collation_needed SCRIPT\""
                )));
            }
            let (conn, _) = checkout_db_conn(host, db_id)?;
            let script = args[1].clone();
            conn.set_collation_needed(Some(Arc::new(move |name: &str| {
                let mut words = crate::list::parse_list(&script).unwrap_or_else(|_| vec![script.clone()]);
                words.push(name.to_string());
                let _ = eval_global_in_active_interp(&format_list(&words));
            })));
            Ok(String::new())
        }
        "bind_fallback" => {
            // tclsqlite.c DB_BIND_FALLBACK: query, set, or (empty script) clear
            match args.get(1) {
                None => Ok(DB_BIND_FALLBACKS.with(|m| m.borrow().get(&db_id.0).cloned()).unwrap_or_default()),
                Some(script) if script.is_empty() => {
                    DB_BIND_FALLBACKS.with(|m| m.borrow_mut().remove(&db_id.0));
                    Ok(String::new())
                }
                Some(script) => {
                    DB_BIND_FALLBACKS.with(|m| m.borrow_mut().insert(db_id.0, script.clone()));
                    Ok(String::new())
                }
            }
        }
        // tclsqlite.c DB_PROFILE: ?CALLBACK?; DbProfileHandler appends the SQL and the time
        "profile" => {
            let (conn, cb_meta) = {
                let h = host.borrow();
                let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
                    return Err(TclControl::Error(format!("unknown db {db_name}")));
                };
                (Arc::clone(&db.conn), Rc::clone(&db.cb_meta))
            };
            if args.len() > 2 {
                return Err(TclControl::Error(format!("wrong # args: should be \"{db_name} profile ?CALLBACK?\"")));
            }
            let Some(script) = args.get(1) else {
                return Ok(cb_meta.borrow().profile.clone());
            };
            cb_meta.borrow_mut().profile = script.clone();
            if script.is_empty() {
                conn.profile_hook(None).map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
            } else {
                let proc_str = script.clone();
                conn.profile_hook_scoped(Some(std::sync::Arc::new(move |scope: &mut dyn ScopedScalarSql, sql: &str, ns: i64| {
                    let line = format!("{proc_str} {}", format_list(&[sql.to_owned(), ns.to_string()]));
                    let _ = eval_tcl_scalar(&line, db_id, Some(scope), None);
                })))
                .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
            }
            Ok(String::new())
        }
        "enable_load_extension" => {
            let on = parse_tcl_bool(&args[1]).map_err(TclControl::Error)?;
            let (conn, _) = checkout_db_conn(host, db_id)?;
            conn.enable_load_extension(on)
                .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
            Ok(String::new())
        }
        "rekey"
        | "key" => Ok(String::new()),
        other => Err(TclControl::Error(format!(
            "bad option \"{other}\" to db handle \"{db_name}\""
        ))),
    }
}

/// tclsqlite.c:4070 `DB_UNLOCK_NOTIFY`: `$db unlock_notify ?script?`.
#[allow(unused_variables)]
fn db_unlock_notify_cmd(
    host: &SharedHost,
    interp: &mut TclInterp,
    db_name: &str,
    db_id: DbId,
    args: &[String],
) -> TclResult<String> {
    #[cfg(not(feature = "unlock-notify"))]
    {
        Err(TclControl::Error(
            "unlock_notify not available in this build".to_owned(),
        ))
    }
    #[cfg(feature = "unlock-notify")]
    {
        if args.len() > 1 {
            return Err(TclControl::Error(format!(
                "wrong # args: should be \"{db_name} unlock_notify ?SCRIPT?\""
            )));
        }
        let (conn, _) = checkout_db_conn(host, db_id)?;
        let reg = args.first().map(|script| {
            let script_owned = script.clone();
            sqliters_core::UnlockNotifyRegistration {
                group_id: 1,
                notify_fn: Arc::new(|batch: &[Box<dyn std::any::Any + Send>]| {
                    let n_arg = batch.len();
                    for (i, item) in batch.iter().enumerate() {
                        if let Some(script) = item.downcast_ref::<String>() {
                            let _ = with_active_interp(|interp| {
                                let _ = interp.set_var("::sqlite_unlock_notify_arg", i.to_string());
                                let _ = interp
                                    .set_var("::sqlite_unlock_notify_argcount", n_arg.to_string());
                            });
                            let _ = eval_global_in_active_interp(script);
                        }
                    }
                }),
                arg: Box::new(script_owned),
            }
        });
        let _interp = enter_interp_scope(interp);
        if let Err(e) = conn.unlock_notify(reg) {
            let msg = sqlite_err_text(&e);
            host.borrow_mut()
                .set_db_error(db_id, e.code as i32, e.extended_code, msg.clone());
            return Err(TclControl::Error(msg));
        }
        Ok(String::new())
    }
}

/// test1.c:7751 `test_unlock_notify`: `sqlite3_unlock_notify DB`.
#[cfg(feature = "unlock-notify")]
fn cmd_sqlite3_unlock_notify(
    host: &SharedHost,
    interp: &mut TclInterp,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_unlock_notify DB\"".to_owned(),
        ));
    }
    let (db_id, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
    let reg = sqliters_core::UnlockNotifyRegistration {
        group_id: 2,
        notify_fn: Arc::new(|batch: &[Box<dyn std::any::Any + Send>]| {
            for _ in batch {
                let _ = eval_global_in_active_interp("unlock_notify");
            }
        }),
        arg: Box::new(()),
    };
    let _interp = enter_interp_scope(interp);
    match conn.unlock_notify(Some(reg)) {
        Ok(()) => Ok("SQLITE_OK".to_owned()),
        Err(e) => {
            let msg = sqlite_err_text(&e);
            let rc = host.borrow_mut().set_db_error(
                db_id,
                e.code as i32,
                e.extended_code,
                msg,
            );
            Ok(sqlite_err_name(rc).to_owned())
        }
    }
}

/// test_thread.c:462 `wait_for_unlock_notify`: blocks current thread until unlock-notify fires
/// or returns `SQLITE_LOCKED` on deadlock.
#[cfg(feature = "unlock-notify")]
fn wait_for_unlock_notify(conn: &Connection) -> sqliters_types::Result<()> {
    let pair = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let reg = sqliters_core::UnlockNotifyRegistration {
        group_id: 3,
        notify_fn: Arc::new(|batch: &[Box<dyn std::any::Any + Send>]| {
            for item in batch {
                if let Some(p) =
                    item.downcast_ref::<Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>>()
                {
                    let mut fired = p.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    *fired = true;
                    p.1.notify_one();
                }
            }
        }),
        arg: Box::new(Arc::clone(&pair)),
    };
    conn.unlock_notify(Some(reg))?;
    let mut fired = pair
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while !*fired {
        fired = pair
            .1
            .wait(fired)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
    Ok(())
}

/// test_thread.c:550 `blocking_step_proc`: `sqlite3_blocking_step STMT`.
#[cfg(feature = "unlock-notify")]
fn cmd_blocking_step(
    host: &SharedHost,
    interp: &mut TclInterp,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_blocking_step STMT\"".to_owned(),
        ));
    }
    let id = args[0].as_str();
    if id.is_empty() {
        return Ok("SQLITE_MISUSE".to_owned());
    }
    let mut rec = {
        let h = host.borrow();
        let mut st = h.lock_stmts();
        let Some(slot) = st.get_mut(id) else {
            return Ok("SQLITE_MISUSE".to_owned());
        };
        let StmtSlot::Present(ref mut cur) = *slot else {
            return Ok("SQLITE_MISUSE".to_owned());
        };
        let checked_out_names = std::mem::take(&mut cur.column_names);
        let prev = std::mem::replace(
            slot,
            StmtSlot::CheckedOut {
                column_names: checked_out_names,
            },
        );
        let StmtSlot::Present(owned) = prev else {
            unreachable!()
        };
        owned
    };
    let owner_db_id = rec.owner_db_id;
    let conn = {
        let h = host.borrow();
        match h.dbs.get(&owner_db_id) {
            Some(DbSlot::Present(db)) => Arc::clone(&db.conn),
            _ => {
                h.lock_stmts()
                    .insert(id.to_owned(), StmtSlot::Present(rec));
                return Ok("SQLITE_MISUSE".to_owned());
            }
        }
    };
    let extended = matches!(
        host.borrow().dbs.get(&owner_db_id),
        Some(DbSlot::Present(db)) if db.extended_result_codes
    );
    rec.stmt.set_c_nested_extended_codes(extended);
    let ret_code_name = loop {
        let step_res = step_in_interp(host, interp, owner_db_id, &mut rec.stmt, None);
        match step_res {
            Ok(StepResult::Row(row)) => {
                rec.current_row = Some(row);
                host.borrow_mut()
                    .set_db_step_status(owner_db_id, ErrorCode::Row as i32);
                break "SQLITE_ROW".to_owned();
            }
            Ok(StepResult::Done) => {
                rec.current_row = None;
                host.borrow_mut()
                    .set_db_step_status(owner_db_id, ErrorCode::Done as i32);
                break "SQLITE_DONE".to_owned();
            }
            Err(e) if e.code == ErrorCode::Locked => {
                rec.current_row = None;
                if let Err(dl) = wait_for_unlock_notify(&conn) {
                    let msg = sqlite_err_text(&dl);
                    let rc = host.borrow_mut().set_db_error(
                        owner_db_id,
                        dl.code as i32,
                        dl.extended_code,
                        msg,
                    );
                    break sqlite_err_name(rc).to_owned();
                }
                let _ = rec.stmt.reset();
            }
            Err(e) => {
                rec.current_row = None;
                let msg = sqlite_err_text(&e);
                let rc = host.borrow_mut().set_db_error(
                    owner_db_id,
                    e.code as i32,
                    e.extended_code,
                    msg,
                );
                break sqlite_err_name(rc).to_owned();
            }
        }
    };
    host.borrow()
        .lock_stmts()
        .insert(id.to_owned(), StmtSlot::Present(rec));
    Ok(ret_code_name)
}

/// test_thread.c:574 `blocking_prepare_v2_proc`:
/// `sqlite3_blocking_prepare_v2 DB sql bytes ?tailvar?` and
/// `sqlite3_nonblocking_prepare_v2 DB sql bytes ?tailvar?`.
#[cfg(feature = "unlock-notify")]
fn cmd_blocking_prepare_v2(
    host: &SharedHost,
    interp: &mut TclInterp,
    cmd_name: &str,
    is_blocking: bool,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 3 && args.len() != 4 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{cmd_name} DB sql bytes tailvar"
        )));
    }
    let (db_id, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
    let full_sql = &args[1];
    let n_bytes = parse_tcl_int(args[2].trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[2])))?;
    let tail_var = args.get(3);

    let (slice_sql, raw_limit) = if n_bytes < 0 {
        (full_sql.as_str(), full_sql.len())
    } else {
        let requested = (n_bytes as usize).min(full_sql.len());
        let valid_end = floor_utf8_boundary(full_sql, requested);
        (&full_sql[..valid_end], requested)
    };
    let parsed_preview = sqliters_syntax::parse_one(slice_sql);
    let prep_res = loop {
        let res = {
            let _interp_guard = enter_interp_scope(interp);
            conn.prepare_with_mode(slice_sql, PrepareMode::V2)
        };
        match res {
            Err(e) if is_blocking && e.code == ErrorCode::Locked => {
                if let Err(dl) = wait_for_unlock_notify(&conn) {
                    break Err(dl);
                }
            }
            other => break other,
        }
    };

    match prep_res {
        Ok(stmt) => {
            let unparsed_in_slice = stmt.tail().len();
            let consumed_len = slice_sql.len().saturating_sub(unparsed_in_slice);
            let computed_tail = if raw_limit == slice_sql.len() {
                slice_sql[consumed_len..].to_string()
            } else {
                String::from_utf8_lossy(&full_sql.as_bytes()[consumed_len..raw_limit]).into_owned()
            };
            if let Some(tv) = tail_var {
                interp.set_var(tv, computed_tail).map_err(TclControl::Error)?;
            }
            if matches!(parsed_preview, Ok((None, _))) {
                let _ = stmt.finalize();
                host.borrow_mut().clear_db_error(db_id);
                return Ok(String::new());
            }
            let col_names = stmt.column_names().to_vec();
            let stmt_id = {
                let mut h = host.borrow_mut();
                h.clear_db_error(db_id);
                let id = h.alloc_stmt_id();
                h.lock_stmts().insert(
                    id.clone(),
                    StmtSlot::Present(Box::new(PreparedStmtRecord {
                        stmt,
                        owner_db_id: db_id,
                        current_row: None,
                        column_names: col_names,
                    })),
                );
                id
            };
            Ok(stmt_id)
        }
        Err(e) => {
            let msg = sqlite_err_text(&e);
            let effective_rc = host.borrow_mut().set_db_error(
                db_id,
                e.code as i32,
                e.extended_code,
                msg.clone(),
            );
            Err(TclControl::Error(format!(
                "{} {}",
                sqlite_err_name(effective_rc),
                msg
            )))
        }
    }
}

fn flush_eval_cache(host: &SharedHost, db_id: DbId) {
    let statements = {
        let mut h = host.borrow_mut();
        match h.dbs.get_mut(&db_id) {
            Some(DbSlot::Present(db)) => std::mem::take(&mut db.eval_statements),
            _ => return,
        }
    };
    drop(statements);
}

fn db_cache_cmd(host: &SharedHost, db_id: DbId, args: &[String]) -> TclResult<String> {
    match args {
        [sub] if sub == "flush" => flush_eval_cache(host, db_id),
        [sub, size] if sub == "size" => {
            let limit = parse_tcl_int(size.trim())
                .and_then(|value| i32::try_from(value).ok())
                .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{size}\"")))?;
            if limit < 0 {
                flush_eval_cache(host, db_id);
            }
            let mut h = host.borrow_mut();
            if let Some(DbSlot::Present(db)) = h.dbs.get_mut(&db_id) {
                db.eval_cache_limit = (limit.max(0) as usize).min(MAX_EVAL_CACHE_LIMIT);
            }
        }
        [sub, ..] if sub != "flush" && sub != "size" => {
            return Err(TclControl::Error(format!("bad option \"{sub}\": must be flush or size")));
        }
        _ => return Err(TclControl::Error("wrong # args to db cache".to_owned())),
    }
    Ok(String::new())
}

fn db_close_cmd(host: &SharedHost, db_name: &str, db_id: DbId) -> TclResult<String> {
    close_db_handle(host, db_name, db_id, true)
}

/// `tcl_delete`: DB_CLOSE (Tcl_DeleteCommand + delDatabaseRef; never fails). Otherwise test1.c
/// sqlite3_close: a plain sqlite3_close() that fails with SQLITE_BUSY and leaves the command.
fn close_db_handle(host: &SharedHost, db_name: &str, db_id: DbId, tcl_delete: bool) -> TclResult<String> {
    // DB_CLOSE is Tcl_DeleteCommand(): while a "db eval" of this connection is running it
    // holds a reference (pDb->nRef), so delDatabaseRef() only closes the database when that
    // eval finishes; the command name is gone at once.
    let deferred = {
        let mut h = host.borrow_mut();
        let busy = match h.dbs.get(&db_id) {
            Some(DbSlot::Present(db)) => db.eval_refs > 0,
            Some(DbSlot::Closing { eval_refs, .. }) => *eval_refs > 0,
            None => false,
        };
        if busy && matches!(h.cmd_table.get(db_name), Some(&HostCmdTarget::Db(id)) if id == db_id) {
            h.cmd_table.remove(db_name);
        }
        busy
    };
    if deferred && !tcl_delete {
        let msg = "unable to close due to unfinalized statements or unfinished backups".to_string();
        host.borrow_mut().set_db_error(db_id, ErrorCode::Busy as i32, ErrorCode::Busy as i32, msg.clone());
        return Err(TclControl::Error(msg));
    }
    if deferred {
        invoke_db_delete_hook(host, db_id);
        return Ok(String::new());
    }
    close_db_incrblobs(host, db_id);
    // Only statements checked out of the internal cache should keep the handle busy.
    flush_eval_cache(host, db_id);
    let (ptr_token, conn) = {
        let mut h = host.borrow_mut();
        let shared_ptrs = Arc::clone(&h.shared_ptrs);
        let ptr_token = h
            .ptr_to_db
            .iter()
            .find_map(|(k, &v)| (v == db_id).then(|| k.clone()));
        // Release the registry's Arc copy before checking strong_count so we still detect
        // open backups/sessions/other threads holding this Connection.
        if let Some(ref tok) = ptr_token {
            let _ = shared_ptrs.lock().unwrap_or_else(|e| e.into_inner()).ptrs.remove(tok);
        }
        let Some(slot) = h.dbs.get_mut(&db_id) else {
            return Err(TclControl::Error(format!(
                "invalid command name \"{db_name}\""
            )));
        };
        let DbSlot::Present(ref db) = *slot else {
            return Err(TclControl::Error(
                "unable to close due to unfinalized statements or unfinished backups".to_string(),
            ));
        };
        if Arc::strong_count(&db.conn) > 1 {
            if let Some(ref tok) = ptr_token {
                shared_ptrs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .ptrs
                    .insert(tok.clone(), (db_id, Arc::clone(&db.conn)));
            }
            // delDatabaseRef(): sqlite3_close() fails with SQLITE_BUSY while statements or
            // backups are open and leaves the connection open; DB_CLOSE still deleted the
            // command and reports nothing.
            let msg =
                "unable to close due to unfinalized statements or unfinished backups".to_string();
            h.set_db_error(
                db_id,
                ErrorCode::Busy as i32,
                ErrorCode::Busy as i32,
                msg.clone(),
            );
            if !tcl_delete {
                return Err(TclControl::Error(msg));
            }
            if matches!(h.cmd_table.get(db_name), Some(&HostCmdTarget::Db(id)) if id == db_id) {
                h.cmd_table.remove(db_name);
            }
            if let Some(DbSlot::Present(db)) = h.dbs.get_mut(&db_id) {
                db.cmd_registered = false;
            }
            return Ok(String::new());
        }
        let prev = std::mem::replace(
            slot,
            DbSlot::Closing {
                nullvalue: db.nullvalue.clone(),
                eval_cache_limit: db.eval_cache_limit,
                last_sort: db.last_sort,
                last_step: db.last_step,
                last_autoindex: db.last_autoindex,
                last_vmstep: db.last_vmstep,
                extended_result_codes: db.extended_result_codes,
                cmd_registered: db.cmd_registered,
                eval_refs: db.eval_refs,
                tx_depth: db.tx_depth,
                cb_meta: Rc::clone(&db.cb_meta),
                interrupt: db.conn.interrupt_handle(),
            },
        );
        let DbSlot::Present(owned) = prev else {
            unreachable!()
        };
        (ptr_token, Arc::try_unwrap(owned.conn).expect("verified unique Arc<Connection>"))
    };

    match conn.try_close() {
        Ok(()) => {
            let mut h = host.borrow_mut();
            {
                let mut sp = h.shared_ptrs.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref tok) = ptr_token {
                    sp.mutexes.remove(tok);
                }
                sp.diags.remove(&db_id);
            }
            if matches!(h.cmd_table.get(db_name), Some(&HostCmdTarget::Db(id)) if id == db_id) {
                h.cmd_table.remove(db_name);
            }
            h.ptr_to_db.retain(|_, &mut id| id != db_id);
            h.dbs.remove(&db_id);
            Ok(String::new())
        }
        Err(CloseError { connection, error }) => {
            let errmsg = sqlite_err_text(&error);
            let restored_for_drop = {
                let mut h = host.borrow_mut();
                match h.dbs.remove(&db_id) {
                    Some(DbSlot::Closing {
                        nullvalue,
                        eval_cache_limit,
                        last_sort,
                        last_step,
                        last_autoindex,
                        last_vmstep,
                        extended_result_codes,
                        cmd_registered,
                        eval_refs,
                        tx_depth,
                        cb_meta,
                        ..
                    }) => {
                        // sqlite3_close() failed with SQLITE_BUSY and the connection stays
                        // open; DB_CLOSE (delDatabaseRef) deleted the command anyway.
                        let cmd_registered = cmd_registered && !tcl_delete;
                        if tcl_delete
                            && matches!(h.cmd_table.get(db_name), Some(&HostCmdTarget::Db(id)) if id == db_id)
                        {
                            h.cmd_table.remove(db_name);
                        }
                        let conn_arc = Arc::new(connection);
                        {
                            let mut sp = h.shared_ptrs.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(ref tok) = ptr_token {
                                sp.ptrs.insert(tok.clone(), (db_id, Arc::clone(&conn_arc)));
                            }
                            let d = sp.diags.entry(db_id).or_default();
                            d.last_errcode = error.extended_code & 0xff;
                            d.last_extended_errcode = error.extended_code;
                            d.last_errmsg = Some(errmsg.clone());
                            d.extended_result_codes = extended_result_codes;
                        }
                        h.dbs.insert(
                            db_id,
                            DbSlot::Present(DbHandle {
                                conn: conn_arc,
                                eval_statements: VecDeque::new(),
                                eval_cache_limit,
                                last_sort,
                                last_step,
                                last_autoindex,
                                last_vmstep,
                                nullvalue,
                                extended_result_codes,
                                last_errcode: error.code as i32,
                                last_extended_errcode: error.extended_code,
                                last_errmsg: Some(errmsg.clone()),
                                cmd_registered,
                                eval_refs,
                                tx_depth,
                                cb_meta,
                            }),
                        );
                        None
                    }
                    _ => {
                        h.ptr_to_db.retain(|_, &mut id| id != db_id);
                        Some(connection)
                    }
                }
            };
            drop(restored_for_drop);
            if tcl_delete { Ok(String::new()) } else { Err(TclControl::Error(errmsg)) }
        }
    }
}

fn db_transaction_cmd(
    host: &SharedHost,
    interp: &mut TclInterp,
    db_name: &str,
    db_id: DbId,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 2 && args.len() != 3 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{db_name} transaction [TYPE] SCRIPT\""
        )));
    }

    let cur_tx_depth = {
        let h = host.borrow();
        let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
            return Err(TclControl::Error(format!(
                "invalid command name \"{db_name}\""
            )));
        };
        db.tx_depth
    };

    let mut z_begin = "SAVEPOINT _tcl_transaction";
    if cur_tx_depth == 0 && args.len() == 3 {
        match args[1].to_ascii_lowercase().as_str() {
            "deferred" | "-deferred" => {}
            "exclusive" | "-exclusive" => z_begin = "BEGIN EXCLUSIVE",
            "immediate" | "-immediate" => z_begin = "BEGIN IMMEDIATE",
            _ => {
                return Err(TclControl::Error(format!(
                    "bad transaction type \"{}\": must be deferred, exclusive, or immediate",
                    args[1]
                )));
            }
        }
    }
    let script = &args[args.len() - 1];

    exec_db_internal_sql(host, interp, db_id, z_begin, true).map_err(TclControl::Error)?;

    {
        let mut h = host.borrow_mut();
        if let Some(DbSlot::Present(db)) = h.dbs.get_mut(&db_id) {
            db.tx_depth += 1;
        }
    }

    let _eval_guard = DbEvalScopeGuard::enter(host, db_id);
    let eval_res = interp.eval(script);

    let maybe_rem_depth = {
        let mut h = host.borrow_mut();
        match h.dbs.get_mut(&db_id) {
            Some(DbSlot::Present(db)) => {
                db.tx_depth = db.tx_depth.saturating_sub(1);
                Some(db.tx_depth)
            }
            Some(DbSlot::Closing { tx_depth, .. }) => {
                *tx_depth = tx_depth.saturating_sub(1);
                None
            }
            None => None,
        }
    };

    let Some(rem_depth) = maybe_rem_depth else {
        return eval_res;
    };

    let is_error = matches!(eval_res, Err(TclControl::Error(_) | TclControl::FinishTest));
    let z_end = match (is_error, rem_depth == 0) {
        (false, false) => "RELEASE _tcl_transaction",
        (false, true) => "COMMIT",
        (true, false) => "ROLLBACK TO _tcl_transaction ; RELEASE _tcl_transaction",
        (true, true) => "ROLLBACK",
    };

    // DbTransPostCmd(): both sqlite3_exec() calls leave their result in the connection's
    // error state (a successful ROLLBACK after a failed script leaves SQLITE_OK).
    if let Err(end_err_msg) = exec_db_internal_sql(host, interp, db_id, z_end, true) {
        let _ = exec_db_internal_sql(host, interp, db_id, "ROLLBACK", true);
        if !is_error {
            return Err(TclControl::Error(end_err_msg));
        }
    }

    eval_res
}

fn exec_db_internal_sql(
    host: &SharedHost,
    interp: &mut TclInterp,
    db_id: DbId,
    sql: &str,
    record_err_on_db: bool,
) -> Result<(), String> {
    let (conn, cb_meta) = {
        let h = host.borrow();
        match h.dbs.get(&db_id) {
            Some(DbSlot::Present(db)) => (Arc::clone(&db.conn), Rc::clone(&db.cb_meta)),
            _ => return Err("database connection is closed".to_string()),
        }
    };
    cb_meta.borrow_mut().disable_auth += 1;
    let res = {
        let _interp_guard = enter_interp_scope(interp);
        conn.execute_batch(sql)
    };
    {
        let mut m = cb_meta.borrow_mut();
        m.disable_auth = m.disable_auth.saturating_sub(1);
    }
    drop(conn);
    match res {
        Ok(()) => {
            if record_err_on_db {
                host.borrow_mut().clear_db_error(db_id);
            }
            Ok(())
        }
        Err(e) => {
            let msg = sqlite_err_text(&e);
            if record_err_on_db {
                host.borrow_mut()
                    .set_db_error(db_id, e.code as i32, e.extended_code, msg.clone());
            }
            Err(msg)
        }
    }
}

fn flush_xferopt_delta(host: &SharedHost, interp: &mut TclInterp, db_id: DbId) {
    let delta = {
        let h = host.borrow();
        match h.dbs.get(&db_id) {
            Some(DbSlot::Present(db)) => db.conn.take_xferopt_delta(),
            _ => 0,
        }
    };
    if delta > 0 {
        for var in ["sqlite3_xferopt_count", "sqlite_xferopt_count"] {
            let prev = interp
                .get_var(var)
                .ok()
                .and_then(|s| s.trim().parse::<i64>().ok())
                .unwrap_or(0);
            let _ = interp.set_var(var, (prev + delta as i64).to_string());
        }
    }
}

fn checkout_db_conn(host: &SharedHost, db_id: DbId) -> TclResult<(Arc<Connection>, String)> {
    let h = host.borrow();
    match h.dbs.get(&db_id) {
        Some(DbSlot::Present(db)) => Ok((Arc::clone(&db.conn), db.nullvalue.clone())),
        _ => Err(TclControl::Error(
            "database connection is closed".to_string(),
        )),
    }
}

fn current_db_nullvalue(host: &SharedHost, db_id: DbId, fallback: &str) -> String {
    let h = host.borrow();
    match h.dbs.get(&db_id) {
        Some(DbSlot::Present(db)) => db.nullvalue.clone(),
        Some(DbSlot::Closing { nullvalue, .. }) => nullvalue.clone(),
        None => fallback.to_string(),
    }
}

pub(crate) fn tcl_sql_parameter_value(interp: &TclInterp, name: &str) -> Option<Value> {
    let lookup = name.strip_prefix(['$', ':', '@'])?;
    Some(match interp.get_scalar(lookup).map(|mut v| { v.rep = interp.eff_rep(&v); v }) {
        Ok(value) if value.bytearray && !name.starts_with('@') && RAW_TEXT_REPS.with(|r| r.borrow().contains(&value.text)) => {
            Value::RawText(value.text.chars().map(|ch| ch as u8).collect())
        }
        Ok(value) if value.bytearray || name.starts_with('@') => {
            Value::Blob(value.text.chars().map(|ch| ch as u8).collect())
        }
        // dbPrepareAndBind (tclsqlite.c:1498-1545) binds by the object's typePtr: a pure
        // string object is TEXT even when it looks like a number; int/wideInt/boolean objects
        // bind as INTEGER (their value, not their text), double objects as REAL.
        Ok(value) if matches!(value.rep, crate::interp::Rep::Str | crate::interp::Rep::Lit | crate::interp::Rep::List | crate::interp::Rep::ByteArray) => Value::Text(value.text),
        Ok(value) if value.rep == crate::interp::Rep::Int => match parse_tcl_int(value.text.trim()) {
            Some(i) => Value::Integer(i),
            None => tcl_string_to_sqlite_value(&value.text),
        },
        Ok(value) if value.rep == crate::interp::Rep::Double => match parse_tcl_float(value.text.trim()) {
            Some(f) if f.is_finite() => Value::real(f),
            _ => tcl_string_to_sqlite_value(&value.text),
        },
        Ok(value) => tcl_string_to_sqlite_value(&value.text),
        Err(_) => Value::Null,
    })
}

fn bind_tcl_sql_parameters(stmt: &mut Statement, interp: &mut TclInterp, db_id: DbId) -> Result<(), SqliteError> {
    // (dbPrepareAndBind binds in parameter-number order: the fallback runs in that order)
    let mut named_list: Vec<(String, usize)> = stmt
        .named_parameters()
        .iter()
        .map(|(k, &v)| (k.clone(), v))
        .collect();
    named_list.sort_by_key(|(_, v)| *v);
    let fallback = DB_BIND_FALLBACKS.with(|m| m.borrow().get(&db_id.0).cloned());
    for (raw_param, pidx) in named_list {
        // dbPrepareAndBind(): a missing variable runs the bind_fallback script with the name
        // appended: TCL_OK binds its result, TCL_ERROR fails the statement, anything else
        // leaves the parameter NULL
        if let Some(script) = &fallback
            && let Some(lookup) = raw_param.strip_prefix(['$', ':', '@'])
            && interp.get_scalar(lookup).is_err()
        {
            let mut words = crate::list::parse_list(script).unwrap_or_else(|_| vec![script.clone()]);
            words.push(raw_param.clone());
            interp.last_result_is_bytearray = false;
            match interp.eval(&format_list(&words)) {
                Ok(r) => {
                    let value = if raw_param.starts_with('@') || interp.last_result_is_bytearray {
                        Value::Blob(r.chars().map(|ch| ch as u8).collect())
                    } else {
                        tcl_string_to_sqlite_value(&r)
                    };
                    if let Err(err) = stmt.bind(pidx, value)
                        && err.code != ErrorCode::TooBig
                    {
                        return Err(err);
                    }
                }
                Err(TclControl::Error(m)) => return Err(SqliteError::new(ErrorCode::Error, m)),
                Err(_) => {}
            }
            continue;
        }
        // dbPrepareAndBind continues with NULL after sqlite3_bind_* returns TOOBIG.
        if let Some(value) = tcl_sql_parameter_value(interp, &raw_param)
            && let Err(err) = stmt.bind(pidx, value)
            && err.code != ErrorCode::TooBig
        {
            return Err(err);
        }
    }
    Ok(())
}

fn cache_sql(sql: &str) -> &str {
    sql.trim_start_matches([' ', '\t', '\r', '\n'])
}

fn take_eval_statement(host: &SharedHost, db_id: DbId, sql: &str) -> Option<(Statement, usize)> {
    let sql = cache_sql(sql);
    let mut h = host.borrow_mut();
    let Some(DbSlot::Present(db)) = h.dbs.get_mut(&db_id) else { return None };
    let position = db.eval_statements.iter().position(|stmt| {
        let key = cache_sql(stmt.sql());
        !key.is_empty() && sql.starts_with(key) && (sql.len() == key.len() || key.ends_with(';'))
    })?;
    let stmt = db.eval_statements.remove(position)?;
    let tail_len = sql.len() - cache_sql(stmt.sql()).len();
    Some((stmt, tail_len))
}

/// `stmt_text` is the statement at the start of `sql`: it is what gets prepared, the rest of the
/// script is only counted (a statement keeps a copy of the text it was prepared from).
fn checkout_eval_statement(
    host: &SharedHost, interp: &mut TclInterp, db_id: DbId, conn: Arc<Connection>, sql: &str,
    stmt_text: &str,
) -> TclResult<(Statement, usize)> {
    let prepared = if let Some(cached) = take_eval_statement(host, db_id, sql) {
        Ok(cached)
    } else {
        let _interp_guard = enter_interp_scope(interp);
        conn.prepare(stmt_text).map(|stmt| {
            let tail_len = stmt.tail().len() + (sql.len() - stmt_text.len());
            (stmt, tail_len)
        })
    };
    // A row body can close the database. The live statement owns its execution,
    // and the temporary connection reference must be dropped before stepping.
    drop(conn);
    let (mut stmt, tail_len) = prepared.map_err(|error| {
        // (sqlite3_close_v2() made the connection a zombie while the statement was being
        // prepared, e.g. in a collation_needed callback: sqlite3LockAndPrepare gives MISUSE)
        let error = if api_handle_closed(&db_ptr_token(db_id.0)) {
            SqliteError::misuse("bad parameter or other API misuse")
        } else {
            error
        };
        eval_statement_error(host, db_id, &error)
    })?;
    if let Err(error) = bind_tcl_sql_parameters(&mut stmt, interp, db_id) {
        let _ = stmt.finalize();
        return Err(eval_statement_error(host, db_id, &error));
    }
    Ok((stmt, tail_len))
}

fn eval_statement_error(host: &SharedHost, db_id: DbId, error: &SqliteError) -> TclControl {
    // SQL functions can return an explicit empty diagnostic.
    let message = error.message.clone();
    host.borrow_mut().set_db_error(db_id, error.code as i32, error.extended_code, message.clone());
    TclControl::Error(message)
}

fn publish_eval_status(host: &SharedHost, db_id: DbId, stmt: &mut Statement) {
    // tclsqlite.c dbReleaseStmt(): FULLSCAN_STEP, SORT, AUTOINDEX and VM_STEP, each reset
    let sort_count = stmt.machine_stmt_status(SQLITE_STMTSTATUS_SORT, true);
    let step_count = stmt.machine_stmt_status(sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_FULLSCAN_STEP, true);
    let autoindex_count = stmt.machine_stmt_status(3, true);
    let vmstep_count = u64::from(stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, true));
    if let Some(DbSlot::Present(db)) = host.borrow_mut().dbs.get_mut(&db_id) {
        db.last_sort = sort_count;
        db.last_step = step_count;
        db.last_autoindex = autoindex_count;
        db.last_vmstep = vmstep_count;
    }
}

fn release_eval_statement(
    host: &SharedHost, interp: &mut TclInterp, db_id: DbId, mut stmt: Statement,
) -> Result<(), SqliteError> {
    let _interp_guard = enter_interp_scope(interp);
    let cache_enabled = matches!(host.borrow().dbs.get(&db_id), Some(DbSlot::Present(db))
        if db.cmd_registered && db.eval_cache_limit > 0);
    if !cache_enabled || cache_sql(stmt.sql()).is_empty() {
        return stmt.finalize();
    }

    // Rewind the real statement without clearing its counters on a Tcl body exit.
    stmt.reset()?;
    let evicted = {
        let mut h = host.borrow_mut();
        match h.dbs.get_mut(&db_id) {
            Some(DbSlot::Present(db)) if db.cmd_registered && db.eval_cache_limit > 0 => {
                db.eval_statements.push_front(stmt);
                let kept = db.eval_cache_limit.min(db.eval_statements.len());
                db.eval_statements.split_off(kept)
            }
            _ => VecDeque::from([stmt]),
        }
    };
    drop(evicted);
    Ok(())
}

/// Streaming `$db eval ?-withoutnulls? $sql ?varName? ?body?` matching `tclsqlite.c`
/// (`dbEvalInit` / `dbEvalStep` / `dbEvalFinalize`) with zero `RefCell` borrows held
/// across `interp.eval(body)` or core `prepare` / `step` / `finalize` calls.
fn db_eval(
    host: &SharedHost,
    interp: &mut TclInterp,
    db_id: DbId,
    args: &[String],
) -> TclResult<String> {
    let mut without_nulls = false;
    let mut as_dict = false;
    let mut idx = 0;
    while idx + 1 < args.len() && args[idx].starts_with('-') {
        match args[idx].as_str() {
            "-withoutnulls" => {
                without_nulls = true;
                idx += 1;
            }
            "-asdict" => {
                as_dict = true;
                idx += 1;
            }
            other => {
                return Err(TclControl::Error(format!("unknown option: \"{other}\"")));
            }
        }
    }

    let rest_args = &args[idx..];
    if rest_args.is_empty() || rest_args.len() > 3 {
        return Err(TclControl::Error(
            "wrong # args: should be \"db eval ?OPTIONS? SQL ?VAR-NAME? ?SCRIPT?\"".to_string(),
        ));
    }
    let sql = &rest_args[0];
    let body_spec = match rest_args.len() {
        1 => None,
        2 => Some((None, &rest_args[1])),
        3 => {
            let arr = if rest_args[1].is_empty() {
                None
            } else {
                Some(rest_args[1].as_str())
            };
            Some((arr, &rest_args[2]))
        }
        _ => unreachable!(),
    };

    let _eval_guard = DbEvalScopeGuard::enter(host, db_id);
    host.borrow_mut().clear_db_error(db_id);

    let mut rem: &str = sql;
    let mut flat_out: Vec<String> = Vec::new();
    let mut flat_types: Vec<crate::interp::Rep> = Vec::new();

    while !rem.is_empty() {
        let is_empty_stmt = match sqliters_syntax::parse_one(rem) {
            Ok((None, _)) => true,
            Ok((Some(_), _)) => false,
            Err(_) => false,
        };
        if is_empty_stmt {
            // Check connection usability on empty/comment SQL, then finish.
            let (conn, _) = checkout_db_conn(host, db_id)?;
            let prep_res = {
                let _interp_guard = enter_interp_scope(interp);
                conn.prepare(rem)
            };
            let stmt = match prep_res {
                Ok(s) => s,
                Err(e) => return Err(eval_statement_error(host, db_id, &e)),
            };
            drop(conn);
            let fin_res = {
                let _interp_guard = enter_interp_scope(interp);
                stmt.finalize()
            };
            if let Err(e) = fin_res {
                return Err(eval_statement_error(host, db_id, &e));
            }
            break;
        }

        // dbPrepareAndBind: "Trim spaces from the start of zSql"
        rem = rem.trim_start_matches([' ', '\t', '\r', '\n']);
        let (conn, initial_nullvalue) = checkout_db_conn(host, db_id)?;
        // (the statement's own text, not the rest of the script after it: a script of 100000
        // statements would otherwise key and scan 100000 ever longer strings)
        let stmt_text = match sqliters_syntax::parse_one(rem) {
            Ok((Some(_), tail)) if tail.len() < rem.len() => &rem[..rem.len() - tail.len()],
            _ => rem,
        };
        let (mut stmt, next_tail_len) = checkout_eval_statement(host, interp, db_id, conn, rem, stmt_text)?;
        let cur_rem_len = rem.len();
        let mut wrote_array_star = false;

        loop {
            let step_res = step_in_interp(host, interp, db_id, &mut stmt, None);
            // Tcl publishes statement status when stepping reaches a terminal result.
            if !matches!(&step_res, Ok(StepResult::Row(_))) {
                publish_eval_status(host, db_id, &mut stmt);
            }
            match step_res {
                Ok(StepResult::Row(row)) => {
                    let nv = current_db_nullvalue(host, db_id, &initial_nullvalue);
                    let cols = stmt.column_names();
                    if let Some((arr_opt, body)) = body_spec {
                        if let Some(arr) = arr_opt.filter(|_| as_dict) {
                            // SQLITE_EVAL_ASDICT: the variable is a dict ("*" = column list)
                            if !wrote_array_star {
                                tcl_dict_put(interp, arr, "*", &format_list(cols));
                                wrote_array_star = true;
                            }
                            for (c, v) in cols.iter().zip(row.values().iter()) {
                                if without_nulls && matches!(v, Value::Null) {
                                    tcl_dict_remove(interp, arr, c);
                                } else {
                                    tcl_dict_put(interp, arr, c, &value_to_tcl_scalar(v, &nv).text);
                                }
                            }
                        } else if let Some(arr) = arr_opt {
                            if !wrote_array_star {
                                interp.set_array_entry(arr, "*", format_list(cols));
                                wrote_array_star = true;
                            }
                            for (c, v) in cols.iter().zip(row.values().iter()) {
                                if without_nulls && matches!(v, Value::Null) {
                                    let _ = interp.unset_var(&format!("{arr}({c})"), true);
                                } else {
                                    interp.set_array_scalar(arr, c, value_to_tcl_scalar(v, &nv));
                                }
                            }
                        } else {
                            for (c, v) in cols.iter().zip(row.values().iter()) {
                                let _ = interp.set_scalar(c, value_to_tcl_scalar(v, &nv));
                            }
                        }

                        // Zero `RefCell` borrow on `host` and zero `ConnSession` guard held here
                        // while `stmt` remains alive in `Row` state keeping its reader/writer lease!
                        match interp.eval(body) {
                            Ok(_) | Err(TclControl::Continue) => {}
                            Err(TclControl::Break) => {
                                let fin_res = release_eval_statement(host, interp, db_id, stmt);
                                if let Err(fin_err) = fin_res {
                                    host.borrow_mut().set_db_error(
                                        db_id, fin_err.code as i32, fin_err.extended_code, fin_err.message,
                                    );
                                } else {
                                    host.borrow_mut().clear_db_error(db_id);
                                }
                                return Ok(String::new());
                            }
                            Err(ctrl) => {
                                // Release the statement while preserving Tcl body control/error priority.
                                let fin_res = release_eval_statement(host, interp, db_id, stmt);
                                if let Err(fin_err) = fin_res {
                                    host.borrow_mut().set_db_error(
                                        db_id, fin_err.code as i32, fin_err.extended_code, fin_err.message,
                                    );
                                } else if !matches!(ctrl, TclControl::Error(_)) {
                                    host.borrow_mut().clear_db_error(db_id);
                                }
                                return Err(ctrl);
                            }
                        }
                    } else if EXEC_PRINTF_MODE.with(std::cell::Cell::get) {
                        // test1.c exec_printf_cb(): the column names before the first row the
                        // whole sqlite3_exec() returns, and "NULL" for a NULL value
                        if !EXEC_PRINTF_HEADED.with(|h| h.replace(true)) {
                            flat_out.extend(cols.iter().cloned());
                        }
                        for v in row.values() {
                            flat_out.push(if v.is_null() { "NULL".to_string() } else { value_to_tcl_str(v, "") });
                        }
                    } else {
                        // (dbEvalColumnValue: a BLOB is a Tcl byte array, one character per byte)
                        for v in row.values() {
                            let scalar = value_to_tcl_scalar(v, &nv);
                            flat_types.push(if scalar.bytearray { crate::interp::Rep::PureByteArray } else { scalar.rep });
                            flat_out.push(scalar.text);
                        }
                    }
                }
                Ok(StepResult::Done) => {
                    flush_xferopt_delta(host, interp, db_id);
                    if let Some((Some(arr), _)) = body_spec
                        && !wrote_array_star
                    {
                        if as_dict {
                            tcl_dict_put(interp, arr, "*", &format_list(stmt.column_names()));
                        } else {
                            interp.set_array_entry(arr, "*", format_list(stmt.column_names()));
                        }
                    }
                    break;
                }
                Err(step_err) => {
                    {
                        let _interp_guard = enter_interp_scope(interp);
                        let _ = stmt.finalize();
                    }
                    flush_xferopt_delta(host, interp, db_id);
                    return Err(eval_statement_error(host, db_id, &step_err));
                }
            }
        }

        let fin_res = release_eval_statement(host, interp, db_id, stmt);
        if let Err(fin_err) = fin_res {
            return Err(eval_statement_error(host, db_id, &fin_err));
        }
        host.borrow_mut().clear_db_error(db_id);

        if next_tail_len >= cur_rem_len {
            break;
        }
        rem = &rem[cur_rem_len - next_tail_len..];
    }

    if body_spec.is_some() {
        Ok(String::new())
    } else {
        interp.last_result_rep = crate::interp::Rep::List;
        let out = format_list(&flat_out);
        if flat_types.len() == flat_out.len() {
            interp.note_list_types(&out, flat_types);
        }
        Ok(out)
    }
}

fn db_eval_first(
    host: &SharedHost,
    interp: &mut TclInterp,
    db_id: DbId,
    sql: &str,
    exists: bool,
) -> TclResult<String> {
    let _eval_guard = DbEvalScopeGuard::enter(host, db_id);
    host.borrow_mut().clear_db_error(db_id);
    let mut rem = sql;
    while !rem.is_empty() {
        if matches!(sqliters_syntax::parse_one(rem), Ok((None, _))) {
            break;
        }
        rem = rem.trim_start_matches([' ', '\t', '\r', '\n']);
        let (conn, nv) = checkout_db_conn(host, db_id)?;
        let (mut stmt, next_tail_len) = checkout_eval_statement(host, interp, db_id, conn, rem, rem)?;
        let step_res = step_in_interp(host, interp, db_id, &mut stmt, None);
        match step_res {
            Ok(StepResult::Row(row)) => {
                let result = if exists {
                    "1".to_owned().into()
                } else {
                    row.get(0).map_or_else(
                        || String::new().into(),
                        |value| value_to_tcl_scalar(value, &nv),
                    )
                };
                // Like an early break from eval, a row retains the real counters
                // on the reset statement for its next checkout.
                let _ = release_eval_statement(host, interp, db_id, stmt);
                host.borrow_mut().clear_db_error(db_id);
                interp.last_result_is_bytearray = result.bytearray;
                interp.last_result_rep = result.rep;
                return Ok(result.text);
            }
            Ok(StepResult::Done) => {
                publish_eval_status(host, db_id, &mut stmt);
                release_eval_statement(host, interp, db_id, stmt)
                    .map_err(|error| eval_statement_error(host, db_id, &error))?;
            }
            Err(error) => {
                publish_eval_status(host, db_id, &mut stmt);
                {
                    let _interp_guard = enter_interp_scope(interp);
                    let _ = stmt.finalize();
                }
                return Err(eval_statement_error(host, db_id, &error));
            }
        }
        if next_tail_len >= rem.len() {
            break;
        }
        rem = &rem[rem.len() - next_tail_len..];
    }
    Ok(if exists { "0".to_owned() } else { String::new() })
}

fn run_sql_headless(
    host: &SharedHost,
    interp: &mut TclInterp,
    db_id: DbId,
    sql: &str,
) -> TclResult<()> {
    let args = [sql.to_string()];
    let _ = db_eval(host, interp, db_id, &args)?;
    Ok(())
}

fn run_sql_flat(
    host: &SharedHost,
    interp: &mut TclInterp,
    db_id: DbId,
    sql: &str,
) -> TclResult<Vec<String>> {
    let list_str = db_eval(host, interp, db_id, &[sql.to_string()])?;
    parse_list(&list_str).map_err(TclControl::Error)
}

fn run_sql_exec_with_headers(
    host: &SharedHost,
    interp: &mut TclInterp,
    db_id: DbId,
    sql: &str,
) -> TclResult<Vec<String>> {
    let prev = EXEC_PRINTF_MODE.with(|m| m.replace(true));
    let prev_headed = EXEC_PRINTF_HEADED.with(|h| h.replace(false));
    let r = run_sql_flat(host, interp, db_id, sql);
    EXEC_PRINTF_MODE.with(|m| m.set(prev));
    EXEC_PRINTF_HEADED.with(|h| h.set(prev_headed));
    r
}

/// Raw-byte `sqlite3_exec` path for SQL containing invalid UTF-8 (e.g. `badutf.test`,
/// `badutf2.test`): preserves the exact SQL bytes through `Connection::prepare_bytes`.
fn run_sql_exec_bytes_with_headers(
    host: &SharedHost,
    interp: &mut TclInterp,
    db_id: DbId,
    sql: &[u8],
) -> TclResult<Vec<String>> {
    host.borrow_mut().clear_db_error(db_id);
    let mut rem = sql;
    let mut flat_out = Vec::new();
    let mut headed = false;
    while !rem.is_empty() {
        while let Some(&b) = rem.first() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                rem = &rem[1..];
            } else {
                break;
            }
        }
        if rem.is_empty() {
            break;
        }
        let (conn, _) = checkout_db_conn(host, db_id)?;
        let prep_res = {
            let _interp_guard = enter_interp_scope(interp);
            conn.prepare_bytes(rem)
        };
        drop(conn);
        let mut stmt = match prep_res {
            Ok(s) => s,
            Err(e) => return Err(eval_statement_error(host, db_id, &e)),
        };
        let tail_len = stmt.tail().len();
        let consumed = rem.len().saturating_sub(tail_len);
        let cols = stmt.column_names().to_vec();
        loop {
            match step_in_interp(host, interp, db_id, &mut stmt, None) {
                Ok(StepResult::Row(row)) => {
                    if !headed {
                        headed = true;
                        flat_out.extend(cols.iter().cloned());
                    }
                    for v in row.values() {
                        flat_out.push(if v.is_null() {
                            "NULL".to_string()
                        } else {
                            value_to_tcl_str(v, "")
                        });
                    }
                }
                Ok(StepResult::Done) => break,
                Err(e) => {
                    let _ = stmt.finalize();
                    return Err(eval_statement_error(host, db_id, &e));
                }
            }
        }
        if let Err(e) = stmt.finalize() {
            return Err(eval_statement_error(host, db_id, &e));
        }
        if consumed == 0 {
            break;
        }
        rem = &rem[consumed..];
    }
    Ok(flat_out)
}

thread_local! {
    /// db_eval runs on behalf of test1.c's sqlite3_exec (exec_printf_cb output).
    static EXEC_PRINTF_MODE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// exec_printf_cb() has written the column names (the DString is not empty).
    static EXEC_PRINTF_HEADED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn cmd_do_test(host: &SharedHost, interp: &mut TclInterp, args: &[String]) -> TclResult<String> {
    if args.len() != 3 {
        return Err(TclControl::Error(
            "wrong # args: should be \"do_test name cmd expected\"".to_string(),
        ));
    }
    let mut name = args[0].clone();
    if let Ok(pfx) = interp.get_var("::testprefix")
        && !pfx.is_empty()
        && name.chars().next().is_some_and(|c| c.is_ascii_digit())
    {
        name = format!("{pfx}-{name}");
    }
    let cmd = &args[1];
    let expected = &args[2];

    interp.eval("incr ::TC(count)")?;
    let script = format!("{cmd};\n");
    let saved_frame = interp.frame_idx_internal();
    interp.set_frame_idx_internal(0);
    let eval_res = interp.eval(&script);
    interp.set_frame_idx_internal(saved_frame);

    let actual = match eval_res {
        Err(TclControl::FinishTest) => return Err(TclControl::FinishTest),
        Err(e) => format!("TCL Error: {}", e.err_msg()),
        Ok(result) if check_expected(&result, expected) => {
            host.borrow_mut().report.passed += 1;
            // Opt-in: print "name... Ok" like tester.tcl so subtest names can be diffed against C.
            if std::env::var_os("SQLITERS_TEST_NAMES").is_some() {
                println!("{name}... Ok");
            }
            return Ok(String::new());
        }
        Ok(result) => result,
    };
    host.borrow_mut().report.failed.push(SubtestFailure {
        name: name.clone(),
        expected: expected.clone(),
        actual,
    });
    interp.eval("incr ::TC(errors)")?;
    interp.dispatch_command(&["lappend".to_owned(), "::TC(fail_list)".to_owned(), name])?;
    Ok(String::new())
}

fn cmd_set_test_counter(interp: &mut TclInterp, args: &[String]) -> TclResult<String> {
    let Some((counter, values)) = args.split_first() else {
        return Err(TclControl::Error(
            "wrong # args: should be \"set_test_counter counter ?arg ...?\"".to_owned(),
        ));
    };
    let name = format!("::TC({counter})");
    if let Some(value) = values.first() {
        interp.set_var(&name, value.clone()).map_err(TclControl::Error)?;
        return Ok(value.clone());
    }
    interp.get_var(&name).map_err(TclControl::Error)
}

fn cmd_source(host: &SharedHost, interp: &mut TclInterp, args: &[String]) -> TclResult<String> {
    let Some(target) = args.first() else {
        return Err(TclControl::Error("wrong # args to source".to_string()));
    };
    let file_tail = Path::new(target)
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();

    match file_tail.as_str() {
        "thread_common.tcl" => Ok(String::new()),
        "tester.tcl" => {
            // The prelude of this harness stands for tester.tcl, which ends with
            // "source $testdir/malloc_common.tcl" (tester.tcl:2624): the fault types of the
            // real do_faultsim_test (ioerr, shmerr, full, cantopen, ...) belong to every test
            // that sources tester.tcl, not only to those that source malloc_common.tcl too.
            if interp.var_exists("::sqliters_malloc_common_sourced") {
                return Ok(String::new());
            }
            interp.eval("set ::sqliters_malloc_common_sourced 1")?;
            let common = Path::new(target).with_file_name("malloc_common.tcl");
            cmd_source(host, interp, &[common.to_string_lossy().into_owned()])
        }
        _ => {
            let source_roots = host.borrow().source_roots.clone();
            let candidate = {
                let p = Path::new(target);
                if p.is_absolute() && p.exists() {
                    p.to_path_buf()
                } else {
                    let in_temp = interp.resolve_path(target);
                    let in_script_dir = Path::new(&interp.script_path)
                        .parent()
                        .map(|d| d.join(target));
                    if in_temp.exists() {
                        in_temp
                    } else if let Some(ref sd_candidate) = in_script_dir
                        && sd_candidate.exists()
                    {
                        sd_candidate.clone()
                    } else if p.exists() {
                        p.to_path_buf()
                    } else {
                        let mut found = None;
                        for root in &source_roots {
                            let rel_in_root = root.join(target);
                            if rel_in_root.exists() {
                                found = Some(rel_in_root);
                                break;
                            }
                            let tail_in_root = root.join(&file_tail);
                            if tail_in_root.exists() {
                                found = Some(tail_in_root);
                                break;
                            }
                        }
                        found.unwrap_or(in_temp)
                    }
                }
            };
            let script = fs::read_to_string(&candidate).map_err(|e| {
                TclControl::Error(format!("cannot source {}: {e}", candidate.display()))
            })?;
            let prev_script_path = std::mem::replace(
                &mut interp.script_path,
                candidate.to_string_lossy().into_owned(),
            );
            let eval_res = interp.eval_file(&script);
            interp.script_path = prev_script_path;
            match eval_res {
                Ok(v) => Ok(v),
                Err(TclControl::Return { value, .. }) => Ok(value),
                Err(other) => Err(other),
            }
        }
    }
}

fn cmd_wal_checkpoint(
    host: &SharedHost,
    interp: &mut TclInterp,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 1 && args.len() != 2 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_wal_checkpoint DB ?NAME?\"".to_string(),
        ));
    }
    let (db_id, conn) = {
        let h = host.borrow();
        let db_id = h
            .resolve_db_id(&args[0])
            .ok_or_else(|| TclControl::Error(format!("not a database: {}", args[0])))?;
        let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
            return Err(TclControl::Error(format!("not a database: {}", args[0])));
        };
        (db_id, Arc::clone(&db.conn))
    };
    let db_name = args.get(1).map(String::as_str);
    let cp_res = {
        let _interp_guard = enter_interp_scope(interp);
        conn.wal_checkpoint(db_name)
    };
    match cp_res {
        Ok(()) => {
            host.borrow_mut().clear_db_error(db_id);
            Ok("SQLITE_OK".to_string())
        }
        Err(e) => {
            let msg = sqlite_err_text(&e);
            let eff = host
                .borrow_mut()
                .set_db_error(db_id, e.code as i32, e.extended_code, msg);
            Ok(sqlite_err_name(eff).to_string())
        }
    }
}

fn cmd_wal_checkpoint_v2(
    host: &SharedHost,
    interp: &mut TclInterp,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 2 && args.len() != 3 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_wal_checkpoint_v2 DB MODE ?NAME?\"".to_string(),
        ));
    }
    let (db_id, conn) = {
        let h = host.borrow();
        let db_id = h
            .resolve_db_id(&args[0])
            .ok_or_else(|| TclControl::Error(format!("not a database: {}", args[0])))?;
        let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
            return Err(TclControl::Error(format!("not a database: {}", args[0])));
        };
        (db_id, Arc::clone(&db.conn))
    };

    let mode_arg = args[1].trim();
    let mode_res: std::result::Result<WalCheckpointMode, SqliteError> =
        if let Some(n) = parse_tcl_int(mode_arg) {
            match n {
                -1 => Ok(WalCheckpointMode::Noop),
                0 => Ok(WalCheckpointMode::Passive),
                1 => Ok(WalCheckpointMode::Full),
                2 => Ok(WalCheckpointMode::Restart),
                3 => Ok(WalCheckpointMode::Truncate),
                _ => Err(SqliteError::misuse("invalid checkpoint mode")),
            }
        } else {
            const MODES: &[(&str, WalCheckpointMode)] = &[
                ("noop", WalCheckpointMode::Noop),
                ("passive", WalCheckpointMode::Passive),
                ("full", WalCheckpointMode::Full),
                ("restart", WalCheckpointMode::Restart),
                ("truncate", WalCheckpointMode::Truncate),
            ];
            let lower = mode_arg.to_ascii_lowercase();
            let mut matched: Option<WalCheckpointMode> = None;
            if !lower.is_empty() {
                for &(name, m) in MODES {
                    if name == lower {
                        matched = Some(m);
                        break;
                    }
                    if name.starts_with(&lower) {
                        if matched.is_some() {
                            matched = None;
                            break;
                        }
                        matched = Some(m);
                    }
                }
            }
            match matched {
                Some(m) => Ok(m),
                None => {
                    return Err(TclControl::Error(format!(
                        "bad mode \"{mode_arg}\": must be noop, passive, full, restart, or truncate"
                    )));
                }
            }
        };

    let db_name = args.get(2).map(String::as_str);
    // sqlite3_wal_checkpoint_v2: an invalid mode is SQLITE_MISUSE_BKPT, returned before the
    // connection's error is touched; test1.c reports it with sqlite3_errmsg(db)
    if let Err(ref e) = mode_res
        && e.code == ErrorCode::Misuse
    {
        let current = host.borrow().db_error_message(db_id).to_owned();
        return Err(TclControl::Error(format!("SQLITE_MISUSE - {current}")));
    }
    let cp_res = mode_res.and_then(|m| {
        let _interp_guard = enter_interp_scope(interp);
        conn.wal_checkpoint_v2(db_name, m)
    });
    match cp_res {
        Ok(res) => {
            if res.busy {
                let _ = host.borrow_mut().set_db_error(
                    db_id,
                    ErrorCode::Busy as i32,
                    ErrorCode::Busy as i32,
                    "database is locked".to_string(),
                );
            } else {
                host.borrow_mut().clear_db_error(db_id);
            }
            Ok(format_list(&[
                if res.busy { "1" } else { "0" }.to_string(),
                res.n_log.to_string(),
                res.n_ckpt.to_string(),
            ]))
        }
        Err(e) => {
            let msg = sqlite_err_text(&e);
            let eff =
                host.borrow_mut()
                    .set_db_error(db_id, e.code as i32, e.extended_code, msg.clone());
            let z_err_code = sqlite_err_name(eff);
            Err(TclControl::Error(format!("{z_err_code} - {msg}")))
        }
    }
}

fn cmd_wal_autocheckpoint(host: &SharedHost, args: &[String]) -> TclResult<String> {
    if args.len() != 2 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_wal_autocheckpoint DB VALUE\"".to_string(),
        ));
    }
    let val = parse_tcl_int(args[1].trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[1])))?;
    let (db_id, conn) = {
        let h = host.borrow();
        let db_id = h
            .resolve_db_id(&args[0])
            .ok_or_else(|| TclControl::Error(format!("not a database: {}", args[0])))?;
        let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
            return Err(TclControl::Error(format!("not a database: {}", args[0])));
        };
        (db_id, Arc::clone(&db.conn))
    };
    match conn.wal_autocheckpoint(val as i32) {
        Ok(()) => {
            host.borrow_mut().clear_db_error(db_id);
            Ok("SQLITE_OK".to_string())
        }
        Err(e) => {
            let msg = sqlite_err_text(&e);
            let eff = host
                .borrow_mut()
                .set_db_error(db_id, e.code as i32, e.extended_code, msg);
            Ok(sqlite_err_name(eff).to_string())
        }
    }
}

/// test_quota.c Tcl commands (`sqlite3_quota_*`).
fn cmd_quota(_host: &SharedHost, cmd_name: &str, builtin: &str, args: &[String]) -> TclResult<String> {
    use crate::quota;
    let usage = |u: &str| {
        Err(TclControl::Error(format!("wrong # args: should be \"{cmd_name}{}{u}\"", if u.is_empty() { "" } else { " " })))
    };
    let int_arg = |s: &str| {
        parse_tcl_int(s.trim()).ok_or_else(|| TclControl::Error(format!("expected integer but got \"{s}\"")))
    };
    let handle_err = |e: String| TclControl::Error(e);
    let name = builtin.trim_start_matches("sqlite3_quota_");
    let want = |n: usize, u: &str| -> Option<TclResult<String>> { (args.len() != n).then(|| usage(u)) };
    let r = match name {
        "initialize" => {
            if let Some(e) = want(2, "NAME MAKEDEFAULT") {
                return e;
            }
            let make_default = parse_tcl_bool(&args[1])
                .map_err(|_| TclControl::Error(format!("expected boolean value but got \"{}\"", args[1])))?;
            let rc = if quota::current().is_some() {
                ErrorCode::Misuse as i32
            } else {
                let orig: Option<Arc<dyn Vfs>> = sqliters_vfs::vfs_find(Some(args[0].as_str()).filter(|n| !n.is_empty()));
                match orig {
                    None => ErrorCode::Error as i32,
                    Some(orig) => match quota::initialize(orig) {
                        Ok(_) => {
                            if let Some(vfs) = quota::current() {
                                sqliters_vfs::vfs_register(vfs, make_default);
                            }
                            0
                        }
                        Err(e) => e.extended_code,
                    },
                }
            };
            sqlite_err_name(rc).to_owned()
        }
        "shutdown" => {
            if let Some(e) = want(0, "") {
                return e;
            }
            let rc = quota::shutdown();
            if rc == 0 {
                sqliters_vfs::vfs_unregister("quota");
            }
            sqlite_err_name(rc).to_owned()
        }
        "set" => {
            if let Some(e) = want(3, "PATTERN LIMIT SCRIPT") {
                return e;
            }
            let limit = int_arg(&args[1])?;
            let script = (!args[2].is_empty()).then(|| args[2].clone());
            sqlite_err_name(quota::set(&args[0], limit, script)).to_owned()
        }
        "file" => {
            if let Some(e) = want(1, "FILENAME") {
                return e;
            }
            sqlite_err_name(quota::file(&args[0])).to_owned()
        }
        "dump" => {
            if let Some(e) = want(0, "") {
                return e;
            }
            quota::dump()
        }
        "fopen" => {
            if let Some(e) = want(2, "FILENAME MODE") {
                return e;
            }
            quota::fopen(&args[0], &args[1])
        }
        "fread" => {
            if let Some(e) = want(3, "HANDLE SIZE NELEM") {
                return e;
            }
            let (sz, n) = (int_arg(&args[1])?, int_arg(&args[2])?);
            let bytes = quota::fread(&args[0], sz, n).map_err(handle_err)?;
            String::from_utf8_lossy(&bytes).into_owned()
        }
        "fwrite" => {
            if let Some(e) = want(4, "HANDLE SIZE NELEM CONTENT") {
                return e;
            }
            let (sz, n) = (int_arg(&args[1])?, int_arg(&args[2])?);
            quota::fwrite(&args[0], sz, n, args[3].as_bytes()).map_err(handle_err)?.to_string()
        }
        "fclose" => {
            if let Some(e) = want(1, "HANDLE") {
                return e;
            }
            quota::fclose(&args[0]).map_err(handle_err)?.to_string()
        }
        "fflush" => {
            if args.is_empty() || args.len() > 2 {
                return usage("HANDLE ?HARDSYNC?");
            }
            let sync = match args.get(1) {
                Some(v) => parse_tcl_bool(v)
                    .map_err(|_| TclControl::Error(format!("expected boolean value but got \"{v}\"")))?,
                None => false,
            };
            quota::fflush(&args[0], sync).map_err(handle_err)?.to_string()
        }
        "fseek" => {
            if let Some(e) = want(3, "HANDLE OFFSET WHENCE") {
                return e;
            }
            let ofst = int_arg(&args[1])?;
            if !matches!(args[2].as_str(), "SEEK_SET" | "SEEK_CUR" | "SEEK_END") {
                return Err(TclControl::Error("WHENCE should be SEEK_SET, SEEK_CUR, or SEEK_END".to_owned()));
            }
            quota::fseek(&args[0], ofst, &args[2]).map_err(handle_err)?.to_string()
        }
        "rewind" => {
            if let Some(e) = want(1, "HANDLE") {
                return e;
            }
            quota::rewind(&args[0]).map_err(handle_err)?;
            String::new()
        }
        "ftell" => {
            if let Some(e) = want(1, "HANDLE") {
                return e;
            }
            quota::ftell(&args[0]).map_err(handle_err)?.to_string()
        }
        "ftruncate" => {
            if let Some(e) = want(2, "HANDLE SIZE") {
                return e;
            }
            let n = int_arg(&args[1])?;
            quota::ftruncate(&args[0], n).map_err(handle_err)?.to_string()
        }
        "file_size" | "file_truesize" | "file_mtime" | "file_available" | "ferror" => {
            if let Some(e) = want(1, "HANDLE") {
                return e;
            }
            match name {
                "file_size" => quota::file_size(&args[0]),
                "file_truesize" => quota::file_truesize(&args[0]),
                "file_mtime" => quota::file_mtime(&args[0]),
                "file_available" => quota::file_available(&args[0]),
                _ => quota::ferror(&args[0]).map(i64::from),
            }
            .map_err(handle_err)?
            .to_string()
        }
        "remove" => {
            if let Some(e) = want(1, "FILENAME") {
                return e;
            }
            quota::remove(&args[0]).to_string()
        }
        _ => return Err(TclControl::Error(format!("invalid command name \"{builtin}\""))),
    };
    Ok(r)
}

/// test_multiplex.c `sqlite3_multiplex_initialize NAME MAKEDEFAULT`.
fn cmd_multiplex_initialize(_host: &SharedHost, cmd_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 2 {
        return Err(TclControl::Error(format!("wrong # args: should be \"{cmd_name} NAME MAKEDEFAULT\"")));
    }
    let make_default = parse_tcl_bool(&args[1])
        .map_err(|_| TclControl::Error(format!("expected boolean value but got \"{}\"", args[1])))?;
    let rc = {
        if crate::multiplex::current().is_some() {
            ErrorCode::Misuse as i32
        } else {
            // sqlite3_vfs_find(zOrigVfsName): the default VFS for NULL
            let orig: Option<Arc<dyn Vfs>> = sqliters_vfs::vfs_find(Some(args[0].as_str()).filter(|n| !n.is_empty()));
            match orig {
                None => ErrorCode::Error as i32,
                Some(orig) => match crate::multiplex::initialize(orig) {
                    Ok(_) => {
                        if let Some(vfs) = crate::multiplex::current() {
                            sqliters_vfs::vfs_register(vfs, make_default);
                        }
                        0
                    }
                    Err(e) => e.extended_code,
                },
            }
        }
    };
    Ok(sqlite_err_name(rc).to_owned())
}

/// test_multiplex.c `sqlite3_multiplex_shutdown ?-force?`.
fn cmd_multiplex_shutdown(_host: &SharedHost, cmd_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() > 1 || (args.len() == 1 && args[0] != "-force") {
        return Err(TclControl::Error(format!("wrong # args: should be \"{cmd_name} ?-force?\"")));
    }
    let rc = match crate::multiplex::shutdown() {
        Ok(()) => {
            // sqlite3_vfs_unregister(&gMultiplex.sThisVfs)
            sqliters_vfs::vfs_unregister("multiplex");
            0
        }
        Err(e) => e.extended_code,
    };
    Ok(sqlite_err_name(rc).to_owned())
}

/// test_multiplex.c `sqlite3_multiplex_control HANDLE DBNAME SUB-COMMAND INT-VALUE`.
fn cmd_multiplex_control(host: &SharedHost, cmd_name: &str, args: &[String]) -> TclResult<String> {
    use crate::multiplex::{MULTIPLEX_CTRL_ENABLE, MULTIPLEX_CTRL_SET_CHUNK_SIZE, MULTIPLEX_CTRL_SET_MAX_CHUNKS};
    if args.len() != 4 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{cmd_name} HANDLE DBNAME SUB-COMMAND INT-VALUE\""
        )));
    }
    let conn = {
        let h = host.borrow();
        let Some(DbSlot::Present(db)) = h.resolve_db_id(&args[0]).and_then(|id| h.dbs.get(&id)) else {
            return Err(TclControl::Error(format!("expected database handle, got \"{}\"", args[0])));
        };
        Arc::clone(&db.conn)
    };
    let subs = [
        ("enable", MULTIPLEX_CTRL_ENABLE),
        ("chunk_size", MULTIPLEX_CTRL_SET_CHUNK_SIZE),
        ("max_chunks", MULTIPLEX_CTRL_SET_MAX_CHUNKS),
    ];
    let matches: Vec<_> = subs.iter().filter(|(n, _)| n.starts_with(args[2].as_str())).collect();
    let op = match matches.as_slice() {
        [(_, op)] => *op,
        _ => {
            return Err(TclControl::Error(format!(
                "bad sub-command \"{}\": must be enable, chunk_size, or max_chunks",
                args[2]
            )));
        }
    };
    let mut value = parse_tcl_int(args[3].trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[3])))? as i32;
    let rc = conn.file_control_int(Some(&args[1]), op, &mut value).map_err(|e| TclControl::Error(sqlite_err_name(e.extended_code).to_owned()))?;
    let name = sqlite_err_name(rc).to_owned();
    if rc == 0 { Ok(name) } else { Err(TclControl::Error(name)) }
}

fn cmd_file_control_persist_wal(
    host: &SharedHost,
    cmd_name: &str,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 2 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{cmd_name} DB FLAG\""
        )));
    }
    let flag = parse_tcl_int(args[1].trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[1])))?
        as i32;
    let conn = {
        let h = host.borrow();
        let db_id = h
            .resolve_db_id(&args[0])
            .ok_or_else(|| TclControl::Error(format!("not a database: {}", args[0])))?;
        let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
            return Err(TclControl::Error(format!("not a database: {}", args[0])));
        };
        Arc::clone(&db.conn)
    };
    match conn.file_control_persist_wal(None, flag) {
        Ok(persisted) => Ok(format!("0 {}", i32::from(persisted))),
        Err(e) => Ok(format!("{} {flag}", e.code as i32)),
    }
}

pub(crate) fn resolve_file_uri_in_cwd(raw_uri: &str, cwd: &Path) -> String {
    let rest = &raw_uri["file:".len()..];
    let q_idx = rest.find(['?', '#']).unwrap_or(rest.len());
    let path_part = &rest[..q_idx];
    let tail_part = &rest[q_idx..];
    let query_lower = tail_part.to_ascii_lowercase();
    if path_part.is_empty()
        || path_part.starts_with('/')
        || query_lower.contains("mode=memory")
        || Connection::uri_uses_memdb(raw_uri)
        || path_part == ":memory:"
    {
        return raw_uri.to_string();
    }
    let abs = cwd.join(path_part);
    format!("file:{}{tail_part}", abs.to_string_lossy())
}

fn cmd_db_filename(host: &SharedHost, cmd_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 2 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{cmd_name} DB SCHEMA\""
        )));
    }
    let conn = {
        let h = host.borrow();
        let db_id = h
            .resolve_db_id(&args[0])
            .ok_or_else(|| TclControl::Error(format!("not a database: {}", args[0])))?;
        let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
            return Err(TclControl::Error(format!("not a database: {}", args[0])));
        };
        Arc::clone(&db.conn)
    };
    Ok(conn
        .db_filename(&args[1])
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default())
}

/// test1.c test_db_readonly: `sqlite3_db_readonly DB DBNAME`.
fn cmd_db_readonly(host: &SharedHost, args: &[String]) -> TclResult<String> {
    let [db, name] = args else {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_db_readonly DB DBNAME\"".to_owned(),
        ));
    };
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)?;
    Ok(conn.db_readonly(name).to_string())
}

/// test_syscall.c: the state of the `ts_*` wrappers (`gSyscall`) and of their `aSyscall[]`.
#[cfg(unix)]
mod test_syscall_state {
    use std::sync::Mutex;

    /// `aSyscall[]` of test_syscall.c:119-146: name, default errno.
    pub(super) const CALLS: [(&str, i32); 18] = [
        ("open", 13),
        ("close", 0),
        ("access", 0),
        ("getcwd", 0),
        ("stat", 0),
        ("fstat", 0),
        ("ftruncate", 5),
        ("fcntl", 13),
        ("read", 0),
        ("pread", 0),
        ("pread64", 0),
        ("write", 0),
        ("pwrite", 0),
        ("pwrite64", 0),
        ("fchmod", 0),
        ("fallocate", 0),
        ("mmap", 0),
        ("mremap", 0),
    ];

    pub(super) struct Global {
        pub persist: bool,
        pub count: i32,
        pub fail: i32,
        pub pgsz: i32,
        /// `xOrig != 0`: the wrapper of this call is installed.
        pub installed: [bool; 18],
        pub custom_errno: [i32; 18],
    }

    pub(super) static G: Mutex<Global> = Mutex::new(Global {
        persist: false,
        count: 0,
        fail: 0,
        pgsz: 0,
        installed: [false; 18],
        custom_errno: [0; 18],
    });

    pub(super) fn lock() -> std::sync::MutexGuard<'static, Global> {
        G.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `tsIsFail()` + `tsErrno()`: `Some(errno)` when the call must fail.
    pub(super) fn is_fail(call: usize) -> Option<i32> {
        let mut g = lock();
        g.count = g.count.wrapping_sub(1);
        if g.count == 0 || (g.fail != 0 && g.persist) {
            g.fail = g.fail.saturating_add(1);
            return Some(g.custom_errno[call]);
        }
        None
    }
}

/// test_syscall.c `test_syscall`: `fault`, `install`, `uninstall`, `reset`, `errno`,
/// `exists`, `list`, `defaultvfs`, `pagesize`.
#[cfg(unix)]
fn cmd_test_syscall(_host: &SharedHost, args: &[String]) -> TclResult<String> {
    use test_syscall_state as ts;
    let wrong = |rest: &str| {
        TclControl::Error(format!(
            "wrong # args: should be \"test_syscall {rest}\""
        ))
    };
    let Some(sub) = args.first() else {
        return Err(TclControl::Error(
            "wrong # args: should be \"test_syscall SUB-COMMAND ...\"".to_owned(),
        ));
    };
    let subs = ["fault", "install", "uninstall", "reset", "errno", "exists", "list", "defaultvfs", "pagesize"];
    let names: Vec<&str> = ts::CALLS.iter().map(|c| c.0).collect();
    let call_index = |v: &str| tcl_index_of(v, &names, "system-call");
    let int = |v: &String| {
        parse_tcl_int(v.trim()).ok_or_else(|| TclControl::Error(format!("expected integer but got \"{v}\"")))
    };
    match tcl_index_of(sub, &subs, "sub-command")? {
        0 => {
            // test_syscall_fault
            if args.len() != 1 && args.len() != 3 {
                return Err(wrong("fault ?COUNT PERSIST?"));
            }
            let (mut count, mut persist) = (0i64, false);
            if args.len() == 3 {
                count = int(&args[1])?;
                persist = match args[2].trim().to_ascii_lowercase().as_str() {
                    "1" | "true" | "yes" | "on" => true,
                    "0" | "false" | "no" | "off" => false,
                    _ => {
                        return Err(TclControl::Error(format!(
                            "expected boolean value but got \"{}\"",
                            args[2]
                        )));
                    }
                };
            }
            let mut g = ts::lock();
            let before = g.fail;
            g.count = count as i32;
            g.persist = persist;
            g.fail = 0;
            Ok(before.to_string())
        }
        1 => {
            // test_syscall_install
            if args.len() != 2 {
                return Err(wrong("install SYSCALL-LIST"));
            }
            let list = parse_list(&args[1]).map_err(TclControl::Error)?;
            for item in &list {
                let i = call_index(item)?;
                let mut g = ts::lock();
                if !g.installed[i] {
                    g.installed[i] = true;
                    drop(g);
                    sqliters_vfs::set_system_call(
                        Some(ts::CALLS[i].0),
                        Some(std::sync::Arc::new(move || ts::is_fail(i))),
                    );
                    g = ts::lock();
                }
                g.custom_errno[i] = ts::CALLS[i].1;
            }
            Ok(String::new())
        }
        2 => {
            // test_syscall_uninstall
            if args.len() != 1 {
                return Err(wrong("uninstall "));
            }
            let installed = ts::lock().installed;
            for (i, on) in installed.iter().enumerate() {
                if *on {
                    sqliters_vfs::set_system_call(Some(ts::CALLS[i].0), None);
                    ts::lock().installed[i] = false;
                }
            }
            Ok(String::new())
        }
        3 => {
            // test_syscall_reset
            if args.len() != 1 && args.len() != 2 {
                return Err(wrong("reset "));
            }
            let found = if args.len() == 1 {
                sqliters_vfs::set_system_call(None, None);
                ts::lock().installed = [false; 18];
                true
            } else {
                let ok = sqliters_vfs::set_system_call(Some(&args[1]), None);
                if ok && let Some(i) = ts::CALLS.iter().position(|c| c.0 == args[1]) {
                    ts::lock().installed[i] = false;
                }
                ok
            };
            if found { Ok(String::new()) } else { Err(TclControl::Error("SQLITE_NOTFOUND".to_owned())) }
        }
        4 => {
            // test_syscall_errno
            if args.len() != 3 {
                return Err(wrong("errno SYSCALL ERRNO"));
            }
            let call = call_index(&args[1])?;
            let errnos = [
                ("EACCES", 13), ("EINTR", 4), ("EIO", 5), ("EOVERFLOW", 75), ("ENOMEM", 12),
                ("EAGAIN", 11), ("ETIMEDOUT", 110), ("EBUSY", 16), ("EPERM", 1), ("EDEADLK", 35),
                ("ENOLCK", 37),
            ];
            let enames: Vec<&str> = errnos.iter().map(|e| e.0).collect();
            let e = tcl_index_of(&args[2], &enames, "errno")?;
            ts::lock().custom_errno[call] = errnos[e].1;
            Ok(String::new())
        }
        5 => {
            if args.len() != 2 {
                return Err(wrong("exists "));
            }
            Ok(if sqliters_vfs::system_call_exists(&args[1]) { "1" } else { "0" }.to_owned())
        }
        6 => {
            if args.len() != 1 {
                return Err(wrong("list "));
            }
            let mut out = Vec::new();
            let mut cur = sqliters_vfs::next_system_call(None);
            while let Some(name) = cur {
                out.push(name.to_owned());
                cur = sqliters_vfs::next_system_call(Some(name));
            }
            Ok(format_list(&out))
        }
        7 => {
            if args.len() != 1 {
                return Err(wrong("defaultvfs "));
            }
            Ok(sqliters_vfs::vfs_find(None).map(|v| v.name().to_owned()).unwrap_or_default())
        }
        _ => {
            // test_syscall_pagesize
            if args.len() != 2 {
                return Err(wrong("pagesize PGSZ"));
            }
            let pgsz = int(&args[1])?;
            if pgsz < 0 {
                sqliters_vfs::set_system_call(Some("getpagesize"), None);
            } else {
                if pgsz < 512 || (pgsz & (pgsz - 1)) != 0 {
                    return Err(TclControl::Error("pgsz out of range".to_owned()));
                }
                ts::lock().pgsz = pgsz as i32;
                // ts_getpagesize(): the override reports the size instead of failing
                sqliters_vfs::set_system_call(
                    Some("getpagesize"),
                    Some(std::sync::Arc::new(|| Some(ts::lock().pgsz))),
                );
            }
            Ok(String::new())
        }
    }
}

#[cfg(not(unix))]
fn cmd_test_syscall(_host: &SharedHost, _args: &[String]) -> TclResult<String> {
    Err(TclControl::Error("invalid command name \"test_syscall\"".to_owned()))
}

/// Tcl_GetIndexFromObj(interp, obj, TABLE, MSG, 0, &i): an exact name or unique prefix.
fn tcl_index_of(value: &str, table: &[&str], msg: &str) -> TclResult<usize> {
    if let Some(i) = table.iter().position(|t| *t == value) {
        return Ok(i);
    }
    let m: Vec<usize> = (0..table.len()).filter(|&i| !value.is_empty() && table[i].starts_with(value)).collect();
    if m.len() == 1 {
        return Ok(m[0]);
    }
    let kind = if m.is_empty() { "bad" } else { "ambiguous" };
    let list = if table.len() == 1 {
        table[0].to_owned()
    } else {
        format!("{}, or {}", table[..table.len() - 1].join(", "), table[table.len() - 1])
    };
    Err(TclControl::Error(format!("{kind} {msg} \"{value}\": must be {list}")))
}

/// tclsqlite.c dbQrf: `DB format ?OPTIONS? SQL`.
fn db_format_cmd(host: &SharedHost, interp: &mut TclInterp, db_id: DbId, args: &[String]) -> TclResult<String> {
    use sqliters_core::qrf::*;
    const ALIGN: &[&str] = &["auto", "bottom", "c", "center", "e", "left", "middle", "n", "ne", "nw", "right", "s", "se", "sw", "top", "w"];
    const ALIGN_MAP: &[u8] = &[0, 12, 10, 2, 11, 1, 8, 6, 7, 5, 3, 14, 15, 13, 4, 9];
    const BOOL: &[&str] = &["auto", "yes", "no", "on", "off"];
    const BOOL_MAP: &[u8] = &[0, 2, 1, 2, 1];
    let mut qrf = QrfSpec::default();
    let mut version = 2i32;
    let mut sql: Option<String> = None;
    let mut i = 1;
    while i < args.len() {
        let z = args[i].as_str();
        if !z.starts_with('-') {
            if sql.is_some() {
                return Err(TclControl::Error(format!("unknown argument: {z}")));
            }
            sql = Some(z.to_owned());
            i += 1;
            continue;
        }
        if i == args.len() - 1 {
            return Err(TclControl::Error(format!("option has no argument: {z}")));
        }
        let v = args[i + 1].as_str();
        let int = |v: &str| parse_tcl_int(v.trim()).map(|n| n as i64)
            .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{v}\"")));
        match z {
            "-style" => {
                const S: &[&str] = &["auto", "box", "column", "count", "csv", "eqp", "explain", "html", "insert", "jobject", "json", "line", "list", "markdown", "quote", "stats", "stats-est", "stats-vm", "table"];
                const M: &[u8] = &[QRF_STYLE_AUTO, QRF_STYLE_BOX, QRF_STYLE_COLUMN, QRF_STYLE_COUNT, QRF_STYLE_CSV, QRF_STYLE_EQP, QRF_STYLE_EXPLAIN, QRF_STYLE_HTML, QRF_STYLE_INSERT, QRF_STYLE_JOBJECT, QRF_STYLE_JSON, QRF_STYLE_LINE, QRF_STYLE_LIST, QRF_STYLE_MARKDOWN, QRF_STYLE_QUOTE, QRF_STYLE_STATS, QRF_STYLE_STATSEST, QRF_STYLE_STATSVM, QRF_STYLE_TABLE];
                qrf.e_style = M[tcl_index_of(v, S, "format style (-style)")?];
            }
            "-esc" => {
                const S: &[&str] = &["ascii", "auto", "off", "symbol"];
                const M: &[u8] = &[QRF_ESC_ASCII, 0, QRF_ESC_OFF, QRF_ESC_SYMBOL];
                qrf.e_esc = M[tcl_index_of(v, S, "control character escape (-esc)")?];
            }
            "-text" | "-title" => {
                const T: &[&str] = &["off", "on", "always", "auto", "csv", "html", "json", "plain", "relaxed", "sql", "tcl"];
                const M: &[u8] = &[0, QRF_TEXT_CSV, QRF_TEXT_HTML, QRF_TEXT_JSON, QRF_TEXT_PLAIN, QRF_TEXT_RELAXED, QRF_TEXT_SQL, QRF_TEXT_TCL];
                if z == "-text" {
                    qrf.e_text = M[tcl_index_of(v, &T[3..], z)?];
                } else {
                    let t = tcl_index_of(v, T, z)?;
                    if t <= 2 {
                        qrf.b_titles = t as u8 + QRF_NO;
                        qrf.e_title = 0;
                    } else {
                        qrf.b_titles = QRF_YES;
                        qrf.e_title = M[t - 3];
                    }
                }
            }
            "-blob" => {
                const S: &[&str] = &["auto", "hex", "json", "tcl", "text", "sql", "size"];
                const M: &[u8] = &[QRF_BLOB_AUTO, QRF_BLOB_HEX, QRF_BLOB_JSON, QRF_BLOB_TCL, QRF_BLOB_TEXT, QRF_BLOB_SQL, QRF_BLOB_SIZE];
                qrf.e_blob = M[tcl_index_of(v, S, "BLOB encoding (-blob)")?];
            }
            "-wordwrap" => qrf.b_word_wrap = BOOL_MAP[tcl_index_of(v, BOOL, "-wordwrap")?],
            "-textjsonb" | "-splitcolumn" | "-border" | "-rowcount" => {
                let b = BOOL_MAP[tcl_index_of(v, BOOL, z)?];
                match z {
                    "-textjsonb" => qrf.b_text_jsonb = b,
                    "-border" => qrf.b_border = b,
                    "-rowcount" => qrf.b_row_count = b,
                    _ => qrf.b_split_column = b,
                }
            }
            "-defaultalign" | "-titlealign" => {
                let msg = if z == "-defaultalign" { "default alignment (-defaultalign)" } else { "title alignment (-titlealign)" };
                let a = ALIGN_MAP[tcl_index_of(v, ALIGN, msg)?];
                if z == "-defaultalign" { qrf.e_dflt_align = a } else { qrf.e_title_align = a }
            }
            "-wrap" | "-screenwidth" | "-linelimit" | "-titlelimit" => {
                let n = int(v)?.clamp(0, QRF_MAX_WIDTH) as i16;
                match z {
                    "-wrap" => qrf.n_wrap = n,
                    "-screenwidth" => qrf.n_screen_width = n,
                    "-titlelimit" => qrf.n_title_limit = n,
                    _ => qrf.n_line_limit = n,
                }
            }
            "-charlimit" => qrf.n_char_limit = int(v)?.max(0) as i32,
            "-multiinsert" => qrf.n_multi_insert = int(v)?.max(0) as u32,
            "-align" => {
                let items = parse_list(v).map_err(TclControl::Error)?;
                qrf.a_align = items.iter()
                    .map(|t| tcl_index_of(t, ALIGN, "column alignment (-align)").map(|x| ALIGN_MAP[x]))
                    .collect::<TclResult<Vec<u8>>>()?;
            }
            "-widths" => {
                let items = parse_list(v).map_err(TclControl::Error)?;
                qrf.a_width = items.iter()
                    .map(|t| int(t).map(|n| n.clamp(-QRF_MAX_WIDTH, QRF_MAX_WIDTH) as i16))
                    .collect::<TclResult<Vec<i16>>>()?;
            }
            "-columnsep" => qrf.z_column_sep = Some(v.to_owned()),
            "-rowsep" => qrf.z_row_sep = Some(v.to_owned()),
            "-tablename" => qrf.z_table_name = Some(v.to_owned()),
            "-null" => qrf.z_null = Some(v.to_owned()),
            "-ifmt" | "-fpfmt" => {
                let want = if z == "-ifmt" { 1 } else { 2 };
                let f = if v.is_empty() || v == "auto" {
                    None
                } else if qrf_ckformat(v) != want {
                    return Err(TclControl::Error(format!("bad format for {z}")));
                } else {
                    Some(v.to_owned())
                };
                if z == "-ifmt" { qrf.z_ifmt = f } else { qrf.z_fpfmt = f }
            }
            "-version" => version = v.trim().parse::<i32>().unwrap_or(0),
            _ => return Err(TclControl::Error(format!("unknown option: {z}"))),
        }
        i += 2;
    }
    // (qrfInitialize: an iVersion above 2 is unusable; versions 0 and 1 end before bRowCount)
    if version > 2 {
        return Err(TclControl::Error(format!("unusable sqlite3_qrf_spec.iVersion ({version})")));
    }
    if version < 2 {
        qrf.b_row_count = 0;
        qrf.z_ifmt = None;
        qrf.z_fpfmt = None;
    }
    let (conn, _) = checkout_db_conn(host, db_id)?;
    let mut out: Vec<u8> = Vec::new();
    let mut rest = sql.unwrap_or_default();
    while !rest.trim().is_empty() {
        let mut stmt = {
            let _interp = enter_interp_scope(interp);
            match conn.prepare(&rest) {
                Ok(s) => s,
                Err(e) => return Err(TclControl::Error(sqlite_err_text(&e))),
            }
        };
        let tail = stmt.tail().to_owned();
        if stmt.column_count() == 0 && stmt.sql().trim().is_empty() {
            rest = tail;
            continue;
        }
        bind_tcl_sql_parameters(&mut stmt, interp, db_id).map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
        let is_explain = stmt_isexplain(stmt.sql());
        let r = {
            let _interp = enter_interp_scope(interp);
            format_query_result(&mut stmt, is_explain, &qrf, &mut out)
        };
        if let Err(e) = r {
            return Err(TclControl::Error(sqlite_err_text(&e)));
        }
        rest = tail;
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// sqlite3demo_superunlock: give back the wal-index locks, then close the connection.
fn superunlock(conn: Connection, wal: bool) {
    if wal {
        let _ = conn.test_shm_lock("main", 2, 1, true, false);
        let _ = conn.test_shm_lock("main", 3, 8 - 3, true, false);
    }
    let _ = conn.try_close();
}

/// test_superlock.c superlock_cmd: CMDNAME PATH ?VFS? ?BUSY-HANDLER-SCRIPT?
fn cmd_superlock(host: &SharedHost, interp: &mut TclInterp, args: &[String]) -> TclResult<String> {
    if args.is_empty() || args.len() < 2 || args.len() > 4 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3demo_superlock CMDNAME PATH ?VFS? ?BUSY-HANDLER-SCRIPT?\"".to_owned(),
        ));
    }
    let cmd_name = args[0].clone();
    let vfs_name = args.get(2).filter(|v| !v.is_empty()).cloned();
    let busy_script = args.get(3).cloned();
    let (opts, vfs) = {
        let h = host.borrow();
        let vfs = match vfs_name.as_deref() {
            None => h.disk_vfs(),
            Some(n) => match sqliters_vfs::vfs_find(Some(n)) {
                Some(v) => v,
                None => return Err(TclControl::Error("unknown error".to_owned())),
            },
        };
        (h.open_options(), vfs)
    };
    let path = interp.resolve_path(&args[1]);
    // (superlockBusyHandler: the user's handler sees the busy invocations of the whole call)
    let n_busy = Arc::new(AtomicI64::new(0));
    let busy = |n_busy: &Arc<AtomicI64>| -> bool {
        let Some(script) = &busy_script else { return false };
        let n = n_busy.fetch_add(1, Ordering::Relaxed);
        let mut words = crate::list::parse_list(script).unwrap_or_else(|_| vec![script.clone()]);
        words.push(n.to_string());
        eval_global_in_active_interp(&format_list(&words))
            .and_then(|(r, _)| r.ok())
            .and_then(|r| parse_tcl_int(r.trim()))
            .is_some_and(|v| v != 0)
    };
    let fail = |rc: i32| TclControl::Error(sqlite_err_text(&SqliteError::with_extended(rc, String::new())).trim().to_owned());
    let _interp_guard = enter_interp_scope(interp);
    let conn = Connection::open_with_vfs_and_options(vfs, Some(&path), OpenFlags::READWRITE | OpenFlags::CREATE, opts)
        .map_err(|e| fail(e.extended_code))?;
    if busy_script.is_some() {
        let script = busy_script.clone().unwrap_or_default();
        let counter = Arc::clone(&n_busy);
        let _ = conn.busy_handler(Some(Box::new(move |_| {
            let n = counter.fetch_add(1, Ordering::Relaxed);
            let mut words = crate::list::parse_list(&script).unwrap_or_else(|_| vec![script.clone()]);
            words.push(n.to_string());
            eval_global_in_active_interp(&format_list(&words))
                .and_then(|(r, _)| r.ok())
                .and_then(|r| parse_tcl_int(r.trim()))
                .is_some_and(|v| v != 0)
        })));
    }
    if let Err(e) = conn.execute("BEGIN EXCLUSIVE") {
        let _ = conn.try_close();
        return Err(fail(e.extended_code));
    }
    let wal = conn
        .query("PRAGMA main.journal_mode", &[])
        .ok()
        .and_then(|r| r.rows.first().and_then(|row| row.get_str(0).map(str::to_owned)))
        .is_some_and(|m| m.eq_ignore_ascii_case("wal"));
    if wal {
        let mut rc = conn.execute("COMMIT").map(|_| 0).unwrap_or_else(|e| e.extended_code);
        // superlockShmLock: retry SQLITE_BUSY while the busy handler says so
        let shm_lock = |ofst: u8, n: u8| -> i32 {
            loop {
                let rc = conn.test_shm_lock("main", ofst, n, true, true).unwrap_or(1);
                if rc != 5 || !busy(&n_busy) {
                    return rc;
                }
            }
        };
        if rc == 0 {
            rc = shm_lock(2, 1);
        }
        if rc == 0 {
            rc = conn.test_shm_zero_prefix("main", 32).unwrap_or(1);
        }
        if rc == 0 {
            rc = shm_lock(3, 8 - 3);
        }
        if rc != 0 {
            superunlock(conn, true);
            return Err(fail(rc));
        }
    }
    let mut h = host.borrow_mut();
    let id = h.next_backup_id;
    h.next_backup_id += 1;
    h.superlocks.insert(id, (conn, wal));
    h.cmd_table.insert(cmd_name.strip_prefix("::").unwrap_or(&cmd_name).to_owned(), HostCmdTarget::Superlock(id));
    Ok(cmd_name)
}

/// test1.c sqlite3_pager_refcounts DB
fn cmd_pager_refcounts(host: &SharedHost, args: &[String]) -> TclResult<String> {
    let [db] = args else {
        return Err(TclControl::Error("wrong # args: should be \"sqlite3_pager_refcounts DB".to_owned()));
    };
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)?;
    let v = conn.test_pager_refcounts().map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    Ok(v.iter().map(i64::to_string).collect::<Vec<_>>().join(" "))
}

/// test_vfs.c vfs_shmlock DB DBNAME (shared|exclusive) (lock|unlock) OFFSET N
fn cmd_vfs_shmlock(host: &SharedHost, args: &[String]) -> TclResult<String> {
    let [db, dbname, kind, action, ofst, n] = args else {
        return Err(TclControl::Error(
            "wrong # args: should be \"vfs_shmlock DB DBNAME (shared|exclusive) (lock|unlock) OFFSET N\"".to_owned(),
        ));
    };
    // (Tcl_GetIndexFromObj: unique abbreviations are accepted)
    let exclusive = tcl_index_of(kind, &["shared", "exclusive"], "ARG")? == 1;
    let lock = tcl_index_of(action, &["lock", "unlock"], "ARG")? == 0;
    let int = |v: &String| parse_tcl_int(v.trim()).ok_or_else(|| TclControl::Error(format!("expected integer but got \"{v}\"")));
    let (ofst, n) = (int(ofst)?, int(n)?);
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)?;
    let rc = conn.test_shm_lock(dbname, ofst as u8, n as u8, exclusive, lock)
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    Ok(sqlite_err_name(rc).to_owned())
}

/// test_vfs.c vfs_set_readmark DB DBNAME SLOT ?VALUE?
fn cmd_vfs_set_readmark(host: &SharedHost, args: &[String]) -> TclResult<String> {
    let (db, dbname, slot, value) = match args {
        [db, dbname, slot] => (db, dbname, slot, None),
        [db, dbname, slot, value] => (db, dbname, slot, Some(value)),
        _ => return Err(TclControl::Error("wrong # args: should be \"vfs_set_readmark DB DBNAME SLOT ?VALUE?\"".to_owned())),
    };
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)?;
    let int = |v: &String| parse_tcl_int(v.trim()).ok_or_else(|| TclControl::Error(format!("expected integer but got \"{v}\"")));
    let slot = int(slot)?;
    let value = value.map(int).transpose()?;
    match conn.test_shm_readmark(dbname, slot as i32, value.map(|v| v as u32))
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?
    {
        Ok(Some(mark)) => Ok(mark.to_string()),
        Ok(None) => Err(TclControl::Error("*-shm is not yet mapped".to_owned())),
        Err(rc) => Err(TclControl::Error(sqlite_err_name(rc).to_owned())),
    }
}

/// test1.c file_control_external_reader DB ?AUXDB?
fn cmd_file_control_external_reader(host: &SharedHost, args: &[String]) -> TclResult<String> {
    if args.is_empty() || args.len() > 2 {
        return Err(TclControl::Error(
            "wrong # args: should be \"file_control_external_reader DB ?AUXDB?\"".to_owned(),
        ));
    }
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
    let name = args.get(1).map_or("main", String::as_str);
    match conn.file_control_external_reader(name) {
        Ok(v) => Ok(v.to_string()),
        Err(e) => Err(TclControl::Error(sqlite_err_name(e.extended_code).to_owned())),
    }
}

/// test_autoext.c's extensions: sqr_init and cube_init register sqr(X) / cube(X) (X*X, X*X*X
/// as reals), broken_init fails with "broken autoext!". One instance each, so that cancelling
/// finds the registered one.
fn test_auto_extension(which: &str) -> sqliters_core::AutoExtension {
    use std::sync::OnceLock;
    static SQR: OnceLock<sqliters_core::AutoExtension> = OnceLock::new();
    static CUBE: OnceLock<sqliters_core::AutoExtension> = OnceLock::new();
    static BROKEN: OnceLock<sqliters_core::AutoExtension> = OnceLock::new();
    fn power(name: &'static str, n: i32) -> sqliters_core::AutoExtension {
        Arc::new(move |db: &Connection| {
            let _ = db.create_scalar_function(name, 1, sqliters_types::FunctionFlags::NONE, move |args| {
                let r = args[0].value.to_real_lossy();
                Ok(RuntimeValue::plain(Value::Real(if n == 2 { r * r } else { r * r * r })))
            });
            Ok(())
        })
    }
    let cell = match which {
        "sqr" => &SQR,
        "cube" => &CUBE,
        _ => &BROKEN,
    };
    Arc::clone(cell.get_or_init(|| match which {
        "sqr" => power("sqr", 2),
        "cube" => power("cube", 3),
        _ => Arc::new(|_db: &Connection| Err((1, Some("broken autoext!".to_owned())))),
    }))
}

/// test_intck.c `sqlite3_intck DB DBNAME`: an object command intckN over an integrity check.
fn cmd_sqlite3_intck(host: &SharedHost, args: &[String]) -> TclResult<String> {
    let [db, z_db] = args else {
        return Err(TclControl::Error("wrong # args: should be \"sqlite3_intck DB DBNAME\"".to_owned()));
    };
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)?;
    let z_db = (!z_db.is_empty()).then_some(z_db.as_str());
    let ck = sqliters_core::misc_ext::intck::Intck::open(&conn, z_db)
        .map_err(|e| TclControl::Error(e.code.as_str().to_owned()))?;
    let mut h = host.borrow_mut();
    let mut i_name = 0;
    let name = loop {
        let n = format!("intck{i_name}");
        i_name += 1;
        if !h.cmd_table.contains_key(&n) {
            break n;
        }
    };
    let id = h.next_backup_id;
    h.next_backup_id += 1;
    h.intcks.insert(id, (ck, conn));
    h.cmd_table.insert(name.clone(), HostCmdTarget::Intck(id));
    Ok(name)
}

/// ext/expert/test_expert.c `test_sqlite3_expert_new`: `sqlite3_expert_new DB`.
fn cmd_sqlite3_expert_new(
    host: &SharedHost,
    interp: &mut TclInterp<'_>,
    args: &[String],
) -> TclResult<String> {
    let [db] = args else {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_expert_new DB\"".to_owned(),
        ));
    };
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)
        .map_err(|_| TclControl::Error(format!("no such handle: {db}")))?;
    let _interp_guard = enter_interp_scope(interp);
    let expert = sqliters_core::misc_ext::expert::SqliteExpert::new(&conn)
        .map_err(TclControl::Error)?;
    let mut h = host.borrow_mut();
    let mut i_cmd = 1u64;
    let name = loop {
        let n = format!("sqlite3expert{i_cmd}");
        i_cmd += 1;
        if !h.cmd_table.contains_key(&n) {
            break n;
        }
    };
    let id = h.next_backup_id;
    h.next_backup_id += 1;
    h.experts.insert(id, expert);
    h.cmd_table.insert(name.clone(), HostCmdTarget::Expert(id));
    Ok(name)
}

/// ext/expert/test_expert.c `testExpertCmd`: subcommands `sql`, `analyze`, `count`, `report`,
/// `destroy` (plus optional `config`).
fn dispatch_expert_method(
    host: &SharedHost,
    interp: &mut TclInterp<'_>,
    cmd: &str,
    id: u64,
    args: &[String],
) -> TclResult<String> {
    use sqliters_core::misc_ext::expert::{
        EXPERT_REPORT_CANDIDATES, EXPERT_REPORT_INDEXES, EXPERT_REPORT_PLAN, EXPERT_REPORT_SQL,
    };
    let Some(sub_raw) = args.first() else {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{cmd} SUBCOMMAND ...\""
        )));
    };
    const SUBS: &[(&str, usize, &str)] = &[
        ("sql", 1, "TABLE"),
        ("analyze", 0, ""),
        ("count", 0, ""),
        ("report", 2, "STMT EREPORT"),
        ("destroy", 0, ""),
        ("config", 2, "OP VAL"),
    ];
    let matches: Vec<usize> = SUBS
        .iter()
        .enumerate()
        .filter_map(|(i, (name, _, _))| name.starts_with(sub_raw.as_str()).then_some(i))
        .collect();
    let exact = SUBS.iter().position(|(name, _, _)| *name == sub_raw.as_str());
    let i_sub = match exact {
        Some(i) => i,
        None if matches.len() == 1 => matches[0],
        _ => {
            return Err(TclControl::Error(format!(
                "bad sub-command \"{sub_raw}\": must be sql, analyze, count, report, or destroy"
            )));
        }
    };
    let (sub_name, n_arg, usage) = SUBS[i_sub];
    if args.len() != 1 + n_arg {
        let tail = if usage.is_empty() {
            String::new()
        } else {
            format!(" {usage}")
        };
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{cmd} {sub_name}{tail}\""
        )));
    }
    if i_sub == 4 {
        // destroy
        let mut h = host.borrow_mut();
        h.cmd_table.remove(cmd);
        h.experts.remove(&id);
        return Ok(String::new());
    }
    let mut expert = host
        .borrow_mut()
        .experts
        .remove(&id)
        .ok_or_else(|| TclControl::Error(format!("invalid command name \"{cmd}\"")))?;
    let _interp_guard = enter_interp_scope(interp);
    let res = match i_sub {
        0 => match expert.add_sql(&args[1]) {
            Ok(()) => Ok(String::new()),
            Err((_, msg)) => Err(TclControl::Error(msg)),
        },
        1 => match expert.analyze() {
            Ok(()) => Ok(String::new()),
            Err((code, msg)) => Err(TclControl::Error(
                msg.unwrap_or_else(|| sqlite_err_name(code as i32).to_owned()),
            )),
        },
        2 => Ok(expert.count().to_string()),
        3 => {
            let i_stmt = parse_tcl_int(args[1].trim()).ok_or_else(|| {
                TclControl::Error(format!("expected integer but got \"{}\"", args[1]))
            })? as i32;
            const REPORTS: &[(&str, i32)] = &[
                ("sql", EXPERT_REPORT_SQL),
                ("indexes", EXPERT_REPORT_INDEXES),
                ("plan", EXPERT_REPORT_PLAN),
                ("candidates", EXPERT_REPORT_CANDIDATES),
            ];
            let r_raw = args[2].as_str();
            let r_exact = REPORTS.iter().position(|(n, _)| *n == r_raw);
            let r_pfx: Vec<usize> = REPORTS
                .iter()
                .enumerate()
                .filter_map(|(i, (n, _))| n.starts_with(r_raw).then_some(i))
                .collect();
            let e_rep = match r_exact {
                Some(i) => REPORTS[i].1,
                None if r_pfx.len() == 1 => REPORTS[r_pfx[0]].1,
                _ => {
                    host.borrow_mut().experts.insert(id, expert);
                    return Err(TclControl::Error(format!(
                        "bad report \"{r_raw}\": must be sql, indexes, plan, or candidates"
                    )));
                }
            };
            Ok(expert.report(i_stmt, e_rep).unwrap_or("").to_owned())
        }
        5 => {
            let val = parse_tcl_int(args[2].trim()).ok_or_else(|| {
                TclControl::Error(format!("expected integer but got \"{}\"", args[2]))
            })? as i32;
            expert.config_sample(val);
            Ok(String::new())
        }
        _ => unreachable!(),
    };
    host.borrow_mut().experts.insert(id, expert);
    res
}

/// test_recover.c `TestRecover`
struct TestRecover {
    p: sqliters_core::misc_ext::recover::Recover,
    /// The script of `sqlite3_recover_init_sql` (`pScript`); `None` for `sqlite3_recover_init`.
    script: Option<String>,
}

/// test_recover.c `getDbPointer()`: the connection of a database command.
fn recover_db_pointer(host: &SharedHost, name: &str) -> TclResult<Arc<Connection>> {
    match resolve_db_conn_and_cmd_name(host, name) {
        Ok((_, conn, _)) => Ok(conn),
        Err(_) => Err(TclControl::Error(format!("no such handle: {name}"))),
    }
}

/// test_recover.c `test_sqlite3_recover_init`: `sqlite3_recover_init DB DBNAME URI` and
/// `sqlite3_recover_init_sql DB DBNAME SCRIPT`.
fn cmd_sqlite3_recover_init(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    static I_TEST_RECOVER_CMD: AtomicU64 = AtomicU64::new(1);
    let b_sql = invoked_name == "sqlite3_recover_init_sql";
    let [db, z_db, arg3] = args else {
        let z_err = if b_sql { "DB DBNAME SCRIPT" } else { "DB DBNAME URI" };
        return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} {z_err}\"")));
    };
    let conn = recover_db_pointer(host, db)?;
    let z_db = (!z_db.is_empty()).then_some(z_db.as_str());
    let (p, script) = if b_sql {
        (sqliters_core::misc_ext::recover::Recover::init_sql(&conn, z_db), Some(arg3.clone()))
    } else {
        (sqliters_core::misc_ext::recover::Recover::init(&conn, z_db, arg3), None)
    };
    let n = I_TEST_RECOVER_CMD.fetch_add(1, Ordering::Relaxed);
    let name = format!("sqlite_recover{n}");
    let mut h = host.borrow_mut();
    let id = h.next_backup_id;
    h.next_backup_id += 1;
    h.recovers.insert(id, Some(TestRecover { p, script }));
    h.cmd_table.insert(name.clone(), HostCmdTarget::Recover(id));
    Ok(name)
}

/// test_recover.c `test_sqlite3_dbdata_init`: `sqlite3_dbdata_init DB`.
fn cmd_sqlite3_dbdata_init(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    let [db] = args else {
        return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} DB\"")));
    };
    let conn = recover_db_pointer(host, db)?;
    let _ = sqliters_core::misc_ext::dbdata::sqlite3_dbdata_init(&conn);
    Ok(String::new())
}

/// The sub-commands of a `sqlite_recoverN` object command (`testRecoverCmd`).
fn dispatch_recover_method(
    host: &SharedHost,
    interp: &mut TclInterp,
    cmd: &str,
    id: u64,
    args: &[String],
) -> TclResult<String> {
    use sqliters_core::misc_ext::recover::RecoverConfig;
    // (zSub, nArg, zMsg)
    const SUBS: [(&str, usize, &str); 6] = [
        ("config", 2, "ARG"),
        ("run", 0, ""),
        ("errmsg", 0, ""),
        ("errcode", 0, ""),
        ("finish", 0, ""),
        ("step", 0, ""),
    ];
    let Some(sub) = args.first() else {
        return Err(TclControl::Error(format!("wrong # args: should be \"{cmd} SUBCOMMAND ...\"")));
    };
    let matches: Vec<&(&str, usize, &str)> = SUBS.iter().filter(|(n, _, _)| n.starts_with(sub.as_str())).collect();
    let (name, n_arg, z_msg) = match SUBS.iter().find(|(n, _, _)| n == sub) {
        Some(x) => *x,
        None if matches.len() == 1 && !sub.is_empty() => *matches[0],
        _ => {
            return Err(TclControl::Error(format!(
                "bad sub-command \"{sub}\": must be config, run, errmsg, errcode, finish, or step"
            )));
        }
    };
    if args.len() - 1 != n_arg {
        let sep = if z_msg.is_empty() { "" } else { " " };
        return Err(TclControl::Error(format!("wrong # args: should be \"{cmd} {name}{sep}{z_msg}\"")));
    }
    // The handle is out of the table while its SQL callback runs (`p->bInSql`).
    let taken = host.borrow_mut().recovers.get_mut(&id).and_then(Option::take);
    let Some(mut t) = taken else {
        // Called from within the xSql callback (the callback runs only while errCode is OK)
        return match name {
            "config" => Ok("0".to_owned()),
            "run" | "step" => Ok("21".to_owned()),
            "errmsg" => Ok(String::new()),
            "errcode" => Ok("0".to_owned()),
            // The handle is still valid.
            _ => Ok("SQLITE_MISUSE".to_owned()),
        };
    };
    // The callback of `sqlite3_recover_init_sql`: `xSqlCallback()`
    let script = t.script.clone();
    let mut run_cb = |sql: &str| -> i32 {
        let Some(script) = &script else { return 0 };
        let mut words = parse_list(script).unwrap_or_else(|_| vec![script.clone()]);
        words.push(sql.to_owned());
        let res = interp.eval(&format_list(&words));
        match res {
            Err(_) => {
                let _ = interp.eval(&format_list(&["bgerror".to_owned(), "error".to_owned()]));
                1
            }
            Ok(v) => {
                if v.is_empty() {
                    0
                } else if let Some(n) = parse_tcl_int(v.trim()) {
                    n as i32
                } else {
                    let _ = interp.eval(&format_list(&["bgerror".to_owned(), "error".to_owned()]));
                    1
                }
            }
        }
    };
    let result: TclResult<String> = match name {
        "config" => {
            const OPS: [&str; 6] = ["testdb", "lostandfound", "freelistcorrupt", "rowids", "slowindexes", "invalid"];
            let i_op = match OPS.iter().position(|o| *o == args[1]) {
                Some(i) => i,
                None => {
                    let hits: Vec<usize> = OPS.iter().enumerate().filter(|(_, o)| o.starts_with(args[1].as_str())).map(|(i, _)| i).collect();
                    if hits.len() == 1 && !args[1].is_empty() {
                        hits[0]
                    } else {
                        host.borrow_mut().recovers.insert(id, Some(t));
                        return Err(TclControl::Error(format!(
                            "bad option \"{}\": must be testdb, lostandfound, freelistcorrupt, rowids, slowindexes, or invalid",
                            args[1]
                        )));
                    }
                }
            };
            let z = args[2].as_str();
            let op = match i_op {
                0 => Some(RecoverConfig::StateDb(z.to_owned())),
                1 => Some(RecoverConfig::LostAndFound((!z.is_empty()).then(|| z.to_owned()))),
                2 | 3 | 4 => match parse_tcl_bool(z) {
                    Ok(b) => Some(match i_op {
                        2 => RecoverConfig::FreelistCorrupt(b),
                        3 => RecoverConfig::Rowids(b),
                        _ => RecoverConfig::SlowIndexes(b),
                    }),
                    Err(e) => {
                        host.borrow_mut().recovers.insert(id, Some(t));
                        return Err(TclControl::Error(e));
                    }
                },
                _ => Some(RecoverConfig::Unknown(12345)),
            };
            Ok(t.p.config(&op.expect("op")).to_string())
        }
        "run" => Ok(t.p.run(&mut run_cb).to_string()),
        "errmsg" => Ok(t.p.errmsg().unwrap_or_default()),
        "errcode" => Ok(t.p.errcode().to_string()),
        "step" => Ok(t.p.step(&mut run_cb).to_string()),
        _ => {
            // "finish"
            let res = t.p.errcode();
            let z_err = if res != 0 { t.p.errmsg() } else { None };
            let _res2 = t.p.finish();
            host.borrow_mut().recovers.remove(&id);
            return if res != 0 { Err(TclControl::Error(z_err.unwrap_or_default())) } else { Ok(String::new()) };
        }
    };
    host.borrow_mut().recovers.insert(id, Some(t));
    result
}

/// The sub-commands of an intckN object command (testIntckCmd).
fn dispatch_intck_method(host: &SharedHost, cmd: &str, id: u64, args: &[String]) -> TclResult<String> {
    const SUBS: [(&str, usize); 6] =
        [("close", 0), ("step", 0), ("message", 0), ("error", 0), ("unlock", 0), ("test_sql", 1)];
    let Some(sub) = args.first() else {
        return Err(TclControl::Error(format!("wrong # args: should be \"{cmd} SUB-COMMAND ...\"")));
    };
    // (Tcl_GetIndexFromObjStruct: a unique prefix is accepted)
    let matches: Vec<&(&str, usize)> = SUBS.iter().filter(|(n, _)| n.starts_with(sub.as_str())).collect();
    let (name, n_arg) = match SUBS.iter().find(|(n, _)| *n == sub) {
        Some(x) => *x,
        None if matches.len() == 1 && !sub.is_empty() => *matches[0],
        _ => {
            return Err(TclControl::Error(format!(
                "bad SUB-COMMAND \"{sub}\": must be close, step, message, error, unlock, or test_sql"
            )));
        }
    };
    if args.len() != 1 + n_arg {
        return Err(TclControl::Error(format!("wrong # args: should be \"{cmd} {sub}{}\"", if n_arg == 1 { " " } else { "" })));
    }
    if name == "close" {
        let ck = {
            let mut h = host.borrow_mut();
            h.cmd_table.remove(cmd);
            h.intcks.remove(&id)
        };
        if let Some((ck, conn)) = ck {
            ck.close(&conn);
        }
        return Ok(String::new());
    }
    let (mut ck, conn) = host.borrow_mut().intcks.remove(&id).ok_or_else(|| TclControl::Error(format!("invalid command name \"{cmd}\"")))?;
    let result = match name {
        "step" => sqlite_err_name(ck.step(&conn)).to_owned(),
        "message" => ck.message().unwrap_or_default(),
        "error" => {
            let (rc, z_err) = ck.error();
            crate::list::format_list(&[sqlite_err_name(rc).to_owned(), z_err.unwrap_or_default()])
        }
        "unlock" => sqlite_err_name(ck.unlock(&conn)).to_owned(),
        _ => {
            let z_obj = (!args[1].is_empty()).then_some(args[1].as_str());
            ck.test_sql(&conn, z_obj).unwrap_or_default()
        }
    };
    host.borrow_mut().intcks.insert(id, (ck, conn));
    Ok(result)
}

/// test_intck.c `test_do_intck DB DBNAME`: the messages of a whole integrity check.
fn cmd_test_do_intck(host: &SharedHost, args: &[String]) -> TclResult<String> {
    let [db, z_db] = args else {
        return Err(TclControl::Error("wrong # args: should be \"test_do_intck DB DBNAME\"".to_owned()));
    };
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)?;
    let mut msgs: Vec<String> = Vec::new();
    let (rc, z_err) = match sqliters_core::misc_ext::intck::Intck::open(&conn, Some(z_db)) {
        Ok(mut ck) => {
            while ck.step(&conn) == 0 {
                if let Some(m) = ck.message() {
                    msgs.push(m);
                }
            }
            let r = ck.error();
            ck.close(&conn);
            r
        }
        Err(e) => (e.code as i32, None),
    };
    if rc != 0 {
        return Err(TclControl::Error(z_err.unwrap_or_else(|| sqlite_err_name(rc).to_owned())));
    }
    Ok(crate::list::format_list(&msgs))
}

/// test1.c `sorter_test_sort4_helper DB SQL1 NSTEP SQL2`: steps SQL1 NSTEP times checking
/// that its first and last columns are the same integer, then compares a checksum of those
/// with one of the first column of every row of SQL2.
fn cmd_sorter_test_sort4_helper(host: &SharedHost, args: &[String]) -> TclResult<String> {
    let [db, sql1, n_step, sql2] = args else {
        return Err(TclControl::Error(
            "wrong # args: should be \"sorter_test_sort4_helper DB SQL1 NSTEP SQL2\"".to_owned(),
        ));
    };
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)?;
    let n_step = parse_tcl_int(n_step.trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{n_step}\"")))?;
    let sql_error = |e: SqliteError| TclControl::Error(format!("sql error: {}", sqlite_err_text(&e)));
    // sqlite3_column_int(): the 64-bit integer value truncated to an int
    let col_int = |v: Option<&Value>| v.map_or(0, Value::to_integer_lossy) as i32;
    let mut cksum1: u32 = 0;
    {
        let mut stmt = conn.prepare(sql1).map_err(sql_error)?;
        let ib = stmt.column_count().saturating_sub(1);
        let mut i_step = 0;
        while i_step < n_step {
            match stmt.step().map_err(sql_error)? {
                StepResult::Row(row) => {
                    let values = row.into_values();
                    let a = col_int(values.first());
                    if a != col_int(values.get(ib)) {
                        return Err(TclControl::Error("data error: (a!=b)".to_owned()));
                    }
                    cksum1 = cksum1.wrapping_add(cksum1 << 3).wrapping_add(a as u32);
                }
                StepResult::Done => break,
            }
            i_step += 1;
        }
    }
    let mut cksum2: u32 = 0;
    {
        let mut stmt = conn.prepare(sql2).map_err(sql_error)?;
        while let StepResult::Row(row) = stmt.step().map_err(sql_error)? {
            let a = col_int(row.into_values().first());
            cksum2 = cksum2.wrapping_add(cksum2 << 3).wrapping_add(a as u32);
        }
    }
    if cksum1 != cksum2 {
        return Err(TclControl::Error("checksum mismatch".to_owned()));
    }
    Ok(String::new())
}

/// The text of `proc NAME ...` in tester.tcl: from its line to the next "}" line at column 0.
fn tester_tcl_proc(text: &str, name: &str) -> Option<String> {
    let start = text.find(&format!("\nproc {name} "))? + 1;
    let end = text[start..].find("\n}\n")? + start + 3;
    Some(text[start..end].to_owned())
}

/// test_delete.c `sqlite3Delete83Name()`: the 8.3 form of a name - at most three characters
/// after its last '.' (when that '.' comes after the last '/').
fn delete_83_name(z: &str) -> String {
    let b = z.as_bytes();
    let sz = b.len();
    let mut i = sz.saturating_sub(1);
    while i > 0 && b[i] != b'/' && b[i] != b'.' {
        i -= 1;
    }
    if sz > 0 && b[i] == b'.' && sz > i + 4 {
        let mut out = z[..=i].to_owned();
        out.push_str(&z[sz - 3..]);
        out
    } else {
        z.to_owned()
    }
}

/// test_delete.c `sqlite3DeleteUnlinkIfExists()` (unix): `Some(exists)`, `None` on an error.
fn delete_unlink_if_exists(path: &str) -> Option<bool> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
        Ok(_) => std::fs::remove_file(path).ok().map(|()| true),
    }
}

/// test_delete.c `sqlite3_delete_database()`: removes the database, its journal, wal and shm
/// files (and their 8.3 names) and any multiplexor chunks; `false` is SQLITE_ERROR.
fn test_delete_database(file: &str) -> bool {
    for (i, suffix) in ["", "-journal", "-wal", "-shm"].iter().enumerate() {
        let name = format!("{file}{suffix}");
        if delete_unlink_if_exists(&name).is_none() {
            return false;
        }
        if i != 0 && delete_unlink_if_exists(&delete_83_name(&name)).is_none() {
            return false;
        }
    }
    const MX_CHUNK_NUMBER: u32 = 299;
    for (suffix, offset, b83) in [("", 0, false), ("-journal", 0, false), ("-wal", 0, false),
        ("", 0, true), ("-journal", 400, true), ("-wal", 700, true)]
    {
        for chunk in 1..=MX_CHUNK_NUMBER {
            let mut name = format!("{file}{suffix}{:03}", chunk + offset);
            if b83 {
                name = delete_83_name(&name);
            }
            match delete_unlink_if_exists(&name) {
                None => return false,
                Some(false) => break,
                Some(true) => {}
            }
        }
    }
    true
}

/// test1.c file_control_powersafe_overwrite DB FLAG: "rc b".
fn cmd_file_control_powersafe_overwrite(host: &SharedHost, args: &[String]) -> TclResult<String> {
    let [db, flag] = args else {
        return Err(TclControl::Error(
            "wrong # args: should be \"file_control_powersafe_overwrite DB FLAG\"".to_owned(),
        ));
    };
    let mut b = parse_tcl_int(flag.trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{flag}\"")))? as i32;
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)?;
    let rc = match conn.file_control_powersafe_overwrite(&mut b) {
        Ok(()) => 0,
        Err(e) => e.extended_code,
    };
    Ok(format!("{rc} {b}"))
}

fn cmd_autovacuum_pages(host: &SharedHost, args: &[String]) -> TclResult<String> {
    if !(1..=2).contains(&args.len()) {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_autovacuum_pages DB ?SCRIPT?\"".to_owned(),
        ));
    }
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
    let callback: Option<AutoVacuumPagesCallback> = args.get(1).filter(|script| !script.is_empty())
        .map(|script| {
            let script = script.clone();
            let callback: AutoVacuumPagesCallback = Arc::new(move |schema, pages, free, size| {
                let mut words = parse_list(&script).unwrap_or_else(|_| vec![script.clone()]);
                words.extend([schema.to_owned(), pages.to_string(), free.to_string(), size.to_string()]);
                with_active_interp(|interp| interp.eval(&format_list(&words)))
                    .and_then(Result::ok)
                    .and_then(|value| parse_tcl_int(&value))
                    .and_then(|value| i32::try_from(value).ok())
                    .map_or(free, |value| value as u32)
            });
            callback
        });
    conn.autovacuum_pages(callback)
        .map_err(|error| TclControl::Error(sqlite_err_text(&error)))?;
    Ok(String::new())
}

fn cmd_btree_from_db(host: &SharedHost, args: &[String]) -> TclResult<String> {
    if !(1..=2).contains(&args.len()) {
        return Err(TclControl::Error(
            "wrong # args: should be \"btree_from_db DB-HANDLE ?N?\"".to_owned(),
        ));
    }
    let (db_id, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])
        .map_err(|_| TclControl::Error(format!("No such db-handle: \"{}\"", args[0])))?;
    let index = args.get(1).and_then(|value| parse_tcl_int(value)).unwrap_or(0);
    let instance = conn.test_btree_instance(DatabaseId(index as usize))
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    Ok(instance.map_or_else(|| "0".to_owned(), |id| format!("btree:{}:{}", db_id.0, id.0)))
}

/// Where the b-tree of a test3.c handle lives: a `btree_open` one the fixture owns, or the one
/// of a connection (`btree_from_db`).
#[derive(Clone, Copy)]
enum TestBtOwner {
    Own(u64),
    Db(DbId, SchemaInstanceId),
}

/// A `btree_cursor` cursor with the b-tree it was opened on.
struct TestBtCursor {
    owner: TestBtOwner,
    cursor: sqliters_btree::btcursor::BtCursor,
}

fn test3_wrong_args(cmd: &str, usage: &str) -> TclControl {
    TclControl::Error(format!("wrong # args: should be \"{cmd} {usage}\""))
}

fn test3_err(e: &SqliteError) -> TclControl {
    TclControl::Error(sqlite_err_name(e.extended_code).to_string())
}

/// `sqlite3TestTextToPtr` of a b-tree handle: `_btreeN` (btree_open) or `btree:DB:INSTANCE`
/// (btree_from_db).
fn test3_parse_btree(handle: &str) -> TclResult<TestBtOwner> {
    let invalid = || TclControl::Error("invalid B-tree handle".to_owned());
    if let Some(n) = handle.strip_prefix("_btree") {
        return Ok(TestBtOwner::Own(n.parse().map_err(|_| invalid())?));
    }
    let (db_id, instance) = handle.strip_prefix("btree:").and_then(|pair| pair.split_once(':')).ok_or_else(invalid)?;
    Ok(TestBtOwner::Db(
        DbId(db_id.parse().map_err(|_| invalid())?),
        SchemaInstanceId(instance.parse().map_err(|_| invalid())?),
    ))
}

/// Runs `f` on the b-tree of `owner`.
fn test3_with_btree<R>(
    host: &SharedHost,
    owner: TestBtOwner,
    f: impl FnOnce(&mut sqliters_btree::Btree) -> R,
) -> TclResult<R> {
    let invalid = || TclControl::Error("invalid B-tree handle".to_owned());
    match owner {
        TestBtOwner::Own(id) => {
            let mut bt = host.borrow_mut().test_btrees.remove(&id).ok_or_else(invalid)?;
            let r = f(&mut bt);
            host.borrow_mut().test_btrees.insert(id, bt);
            Ok(r)
        }
        TestBtOwner::Db(db_id, instance) => {
            let (conn, _) = checkout_db_conn(host, db_id).map_err(|_| invalid())?;
            conn.test_with_btree(instance, f)
                .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?
                .ok_or_else(invalid)
        }
    }
}

/// Runs `f` on a cursor and its b-tree.
fn test3_with_cursor<R>(
    host: &SharedHost,
    handle: &str,
    f: impl FnOnce(&mut sqliters_btree::Btree, &mut sqliters_btree::btcursor::BtCursor) -> R,
) -> TclResult<R> {
    let invalid = || TclControl::Error("invalid cursor handle".to_owned());
    let id: u64 = handle.strip_prefix("_btcursor").and_then(|n| n.parse().ok()).ok_or_else(invalid)?;
    let mut csr = host.borrow_mut().test_btree_cursors.remove(&id).ok_or_else(invalid)?;
    let r = test3_with_btree(host, csr.owner, |bt| f(bt, &mut csr.cursor));
    host.borrow_mut().test_btree_cursors.insert(id, csr);
    r
}

/// test3.c `btree_open`, `btree_close`, `btree_begin_transaction`, `btree_cursor`,
/// `btree_close_cursor`, `btree_first`, `btree_next`, `btree_payload_size` and `btree_insert`.
fn cmd_test3_btree(host: &SharedHost, cmd: &str, args: &[String]) -> TclResult<String> {
    match cmd {
        // btree_open FILENAME NCACHE FLAGS (test3.c:36; the usage text says FLAGS, argc is 3)
        "btree_open" => {
            let [name, n_cache] = args else {
                return Err(test3_wrong_args(cmd, "FILENAME NCACHE FLAGS\""));
            };
            let n_cache = parse_tcl_int(n_cache.trim())
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{n_cache}\"")))?;
            let (vfs, geometry, page_size) = {
                let h = host.borrow();
                (Arc::clone(&h.disk_vfs), h.lock_geometry, h.default_page_size)
            };
            let options = sqliters_pager::PagerOpenOptions {
                default_page_size: page_size,
                lock_geometry: Some(geometry),
                ..sqliters_pager::PagerOpenOptions::default()
            };
            let mut bt = sqliters_btree::Btree::open_with_options(
                vfs,
                Some(std::path::Path::new(name)),
                OpenFlags::READWRITE | OpenFlags::CREATE,
                options,
            )
            .map_err(|e| test3_err(&e))?;
            bt.pager_mut().set_cache_size(n_cache);
            let mut h = host.borrow_mut();
            let id = h.next_test_btree_id;
            h.next_test_btree_id += 1;
            h.test_btrees.insert(id, bt);
            Ok(format!("_btree{id}"))
        }
        "btree_close" | "btree_begin_transaction" => {
            let [handle] = args else {
                return Err(test3_wrong_args(cmd, "ID\""));
            };
            let owner = test3_parse_btree(handle)?;
            if cmd == "btree_begin_transaction" {
                return test3_with_btree(host, owner, |bt| bt.begin_write())?
                    .map(|()| String::new())
                    .map_err(|e| test3_err(&e));
            }
            let TestBtOwner::Own(id) = owner else {
                return Err(TclControl::Error("invalid B-tree handle".to_owned()));
            };
            let mut bt = host.borrow_mut().test_btrees.remove(&id)
                .ok_or_else(|| TclControl::Error("invalid B-tree handle".to_owned()))?;
            bt.close().map(|()| String::new()).map_err(|e| test3_err(&e))
        }
        // btree_cursor ID TABLENUM WRITEABLE
        "btree_cursor" => {
            let [handle, table, writable] = args else {
                return Err(test3_wrong_args(cmd, "ID TABLENUM WRITEABLE\""));
            };
            let owner = test3_parse_btree(handle)?;
            let table = parse_tcl_int(table.trim())
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{table}\"")))?;
            let writable = parse_tcl_bool(writable).map_err(TclControl::Error)?;
            let cursor = test3_with_btree(host, owner, |bt| bt.bc_cursor(table, writable, false))?
                .map_err(|e| test3_err(&e))?;
            let mut h = host.borrow_mut();
            let id = h.next_test_btree_id;
            h.next_test_btree_id += 1;
            h.test_btree_cursors.insert(id, TestBtCursor { owner, cursor });
            Ok(format!("_btcursor{id}"))
        }
        "btree_close_cursor" | "btree_first" | "btree_next" | "btree_payload_size" => {
            let [handle] = args else {
                return Err(test3_wrong_args(cmd, "ID\""));
            };
            if cmd == "btree_close_cursor" {
                let id: u64 = handle.strip_prefix("_btcursor").and_then(|n| n.parse().ok())
                    .ok_or_else(|| TclControl::Error("invalid cursor handle".to_owned()))?;
                let csr = host.borrow_mut().test_btree_cursors.remove(&id)
                    .ok_or_else(|| TclControl::Error("invalid cursor handle".to_owned()))?;
                let mut cursor = csr.cursor;
                test3_with_btree(host, csr.owner, |bt| bt.bc_close_cursor(&mut cursor))?;
                return Ok(String::new());
            }
            let r = test3_with_cursor(host, handle, |bt, cur| match cmd {
                // sqlite3BtreeFirst: *pRes is 1 when the table is empty
                "btree_first" => bt.bc_first(cur).map(|empty| u32::from(empty).to_string()),
                // sqlite3BtreeNext: SQLITE_DONE is 1
                "btree_next" => bt.bc_next(cur).map(|more| u32::from(!more).to_string()),
                _ => bt.bc_payload_size(cur).map(|n| n.to_string()),
            })?;
            r.map_err(|e| test3_err(&e))
        }
        // btree_insert ?-intkey? CSR KEY VALUE (test3.c:608)
        "btree_insert" => {
            let [handle, key, value] = args else {
                return Err(TclControl::Error("wrong # args: should be \"btree_insert ?-intkey? CSR KEY VALUE\"".to_owned()));
            };
            let key = parse_tcl_int(key.trim())
                .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{key}\"")))?;
            let data: Vec<u8> = value.chars().map(|c| (c as u32 & 0xff) as u8).collect();
            test3_with_cursor(host, handle, |bt, cur| bt.bc_insert(cur, key, &data, 0, 0, None))?
                .map(|()| String::new())
                .map_err(|e| test3_err(&e))
        }
        _ => unreachable!(),
    }
}

/// test3.c btree_set_cache_size ID NCACHE
fn cmd_btree_set_cache_size(host: &SharedHost, args: &[String]) -> TclResult<String> {
    let [handle, n_cache] = args else {
        return Err(TclControl::Error(
            "wrong # args: should be \"btree_set_cache_size BT NCACHE\"".to_owned(),
        ));
    };
    let invalid = || TclControl::Error("invalid B-tree handle".to_owned());
    let (db_id, instance) = handle.strip_prefix("btree:")
        .and_then(|pair| pair.split_once(':'))
        .ok_or_else(invalid)?;
    let db_id = DbId(db_id.parse().map_err(|_| invalid())?);
    let instance = SchemaInstanceId(instance.parse().map_err(|_| invalid())?);
    let n_cache = parse_tcl_int(n_cache)
        .and_then(|value| i32::try_from(value).ok())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{n_cache}\"")))?;
    let (conn, _) = checkout_db_conn(host, db_id).map_err(|_| invalid())?;
    conn.test_btree_set_cache_size(instance, n_cache)
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?
        .ok_or_else(invalid)?;
    Ok(String::new())
}

/// test3.c btree_pager_stats ID
fn cmd_btree_pager_stats(host: &SharedHost, args: &[String]) -> TclResult<String> {
    let [handle] = args else {
        return Err(TclControl::Error(
            "wrong # args: should be \"btree_pager_stats ID\"".to_owned(),
        ));
    };
    let invalid = || TclControl::Error("invalid B-tree handle".to_owned());
    let (db_id, instance) = handle.strip_prefix("btree:")
        .and_then(|pair| pair.split_once(':'))
        .ok_or_else(invalid)?;
    let db_id = DbId(db_id.parse().map_err(|_| invalid())?);
    let instance = SchemaInstanceId(instance.parse().map_err(|_| invalid())?);
    let (conn, _) = checkout_db_conn(host, db_id).map_err(|_| invalid())?;
    let stats = conn.test_btree_pager_stats(instance)
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?
        .ok_or_else(invalid)?;
    const NAMES: [&str; 11] =
        ["ref", "page", "max", "size", "state", "err", "hit", "miss", "ovfl", "read", "write"];
    Ok(NAMES.iter().zip(stats).map(|(n, v)| format!("{n} {v}")).collect::<Vec<_>>().join(" "))
}

fn cmd_btree_ismemdb(host: &SharedHost, args: &[String]) -> TclResult<String> {
    let [handle] = args else {
        return Err(TclControl::Error(
            "wrong # args: should be \"btree_ismemdb ID\"".to_owned(),
        ));
    };
    let invalid = || TclControl::Error("invalid B-tree handle".to_owned());
    let (db_id, instance) = handle.strip_prefix("btree:")
        .and_then(|pair| pair.split_once(':'))
        .ok_or_else(invalid)?;
    let db_id = DbId(db_id.parse().map_err(|_| invalid())?);
    let instance = SchemaInstanceId(instance.parse().map_err(|_| invalid())?);
    let (conn, _) = checkout_db_conn(host, db_id).map_err(|_| invalid())?;
    let in_memory = conn.test_btree_is_memory(instance)
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?
        .ok_or_else(invalid)?;
    Ok(i32::from(in_memory).to_string())
}

fn cmd_optimization_control(host: &SharedHost, args: &[String]) -> TclResult<String> {
    // test1.c optimization_control(): names separated by spaces or commas, '-' dropped, looked
    // up with sqlite3_optimization_mask() (ext/misc/optname.c); the mask is inverted for "on"
    use sqliters_core::misc_ext::optname::{optimization_mask, optimization_name};
    let [database, name, onoff] = args else {
        return Err(TclControl::Error(
            "wrong # args: should be \"optimization_control DB OPT BOOLEAN\"".to_owned(),
        ));
    };
    let (_, connection, _) = resolve_db_conn_and_cmd_name(host, database)?;
    let onoff = parse_tcl_bool(onoff).map_err(TclControl::Error)?;
    let z_opt = name.as_bytes();
    let mut mask: u64 = 0;
    let mut k = 0usize;
    while k < z_opt.len() {
        while k < z_opt.len() && (z_opt[k] == b' ' || z_opt[k] == b',') {
            k += 1;
        }
        let mut i = 0usize;
        while k + i < z_opt.len() && z_opt[k + i] != b',' && z_opt[k + i] != b' ' {
            i += 1;
        }
        if i == 0 {
            break;
        }
        if i < 50 - 1 {
            let z_buf: String = z_opt[k..k + i].iter().filter(|&&c| c != b'-').map(|&c| c as char).collect();
            match optimization_mask(&z_buf) {
                Some(m) => mask |= m,
                None => {
                    let mut msg = format!("unknown optimization \"{z_buf}\" - should be one of:");
                    for bit in 0..64 {
                        if let Some(z_name) = optimization_name(1u64 << bit) {
                            msg.push(' ');
                            msg.push_str(z_name);
                        }
                    }
                    return Err(TclControl::Error(msg));
                }
            }
        }
        k += i;
    }
    if onoff {
        mask = !mask;
    }
    connection
        .set_test_optimization_mask(mask)
        .map_err(|err| TclControl::Error(sqlite_err_text(&err)))?;
    // Tcl_NewWideIntObj(mask)
    Ok((mask as i64).to_string())
}

fn cmd_sqlite3_limit(host: &SharedHost, cmd_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 3 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{cmd_name} DB LIMIT-TYPE VALUE\""
        )));
    }
    let conn = {
        let h = host.borrow();
        let db_id = h
            .resolve_db_id(&args[0])
            .ok_or_else(|| TclControl::Error(format!("not a database: {}", args[0])))?;
        let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
            return Err(TclControl::Error(format!("not a database: {}", args[0])));
        };
        Arc::clone(&db.conn)
    };
    let val = parse_tcl_int(args[2].trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[2])))?;
    // test1.c test_limit(): the names of aId[], then sqlite3_limit()
    let limit_name = args[1].as_str();
    let id = match limit_name {
        "SQLITE_LIMIT_LENGTH" => 0,
        "SQLITE_LIMIT_SQL_LENGTH" => 1,
        "SQLITE_LIMIT_COLUMN" => 2,
        "SQLITE_LIMIT_EXPR_DEPTH" => 3,
        "SQLITE_LIMIT_PARSER_DEPTH" => 12,
        "SQLITE_LIMIT_COMPOUND_SELECT" => 4,
        "SQLITE_LIMIT_VDBE_OP" => 5,
        "SQLITE_LIMIT_FUNCTION_ARG" => 6,
        "SQLITE_LIMIT_ATTACHED" => 7,
        "SQLITE_LIMIT_LIKE_PATTERN_LENGTH" => 8,
        "SQLITE_LIMIT_VARIABLE_NUMBER" => 9,
        "SQLITE_LIMIT_TRIGGER_DEPTH" => 10,
        "SQLITE_LIMIT_WORKER_THREADS" => 11,
        "SQLITE_LIMIT_SCHEMA" => 13,
        "SQLITE_LIMIT_TRIGGER_STEPS" => 14,
        "SQLITE_LIMIT_TOOSMALL" => -1,
        "SQLITE_LIMIT_CTES" => 15,
        "SQLITE_LIMIT_RECURSION" => 16,
        "SQLITE_LIMIT_TOOBIG" => 17,
        _ => {
            return Err(TclControl::Error(format!("unknown limit type: {limit_name}")));
        }
    };
    Ok(conn.limit(id, val as i32).to_string())
}

fn db_config_subcmd(
    host: &SharedHost,
    db_name: &str,
    db_id: DbId,
    args: &[String],
) -> TclResult<String> {
    let conn = {
        let h = host.borrow();
        let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
            return Err(TclControl::Error(format!("unknown db {db_name}")));
        };
        Arc::clone(&db.conn)
    };
    if args.is_empty() {
        return Ok(format!(
            "enable_trigger {} enable_view {}",
            i32::from(conn.db_config_enable_trigger(None)),
            i32::from(conn.db_config_enable_view(None))
        ));
    }
    let opt = args[0].trim().trim_start_matches('-');
    if opt.eq_ignore_ascii_case("enable_view")
        || opt.eq_ignore_ascii_case("enable_trigger")
        || opt.eq_ignore_ascii_case("dqs_dml")
        || opt.eq_ignore_ascii_case("dqs_ddl")
        || opt.eq_ignore_ascii_case("defensive")
        || opt.eq_ignore_ascii_case("trusted_schema")
    {
        let set_opt = match args.get(1) {
            Some(v) => {
                let s = v.trim();
                if let Some(iv) = parse_tcl_int(s) {
                    if iv < 0 { None } else { Some(iv != 0) }
                } else {
                    Some(parse_tcl_bool(s).map_err(TclControl::Error)?)
                }
            }
            None => None,
        };
        let cur = if opt.eq_ignore_ascii_case("enable_view") {
            conn.db_config_enable_view(set_opt)
        } else if opt.eq_ignore_ascii_case("enable_trigger") {
            conn.db_config_enable_trigger(set_opt)
        } else if opt.eq_ignore_ascii_case("dqs_dml") {
            conn.db_config_dqs_dml(set_opt)
        } else if opt.eq_ignore_ascii_case("dqs_ddl") {
            conn.db_config_dqs_ddl(set_opt)
        } else if opt.eq_ignore_ascii_case("defensive") {
            conn.db_config_defensive(set_opt)
        } else {
            if let Some(b) = set_opt {
                let _ = conn.set_trusted_schema(b);
            }
            conn.trusted_schema().unwrap_or(true)
        };
        return Ok(i32::from(cur).to_string());
    }
    Ok("0".to_string())
}

#[cfg(feature = "stmt-scanstatus")]
fn resolve_scanstatus_program(
    host: &SharedHost,
    token: &str,
) -> Option<Arc<sqliters_vdbe::vdbeaux::Program>> {
    if token.is_empty() || is_null_ptr_text(token) {
        return None;
    }
    let h = host.borrow();
    let mut hid: Option<u64> = None;
    {
        let st = h.lock_stmts();
        if let Some(StmtSlot::Present(rec)) = st.get(token) {
            hid = rec.stmt.handle_id_raw();
        }
    }
    if hid.is_none() {
        let hex = token
            .strip_prefix("ptr:0x")
            .or_else(|| token.strip_prefix("ptr:0X"))
            .or_else(|| token.strip_prefix("0x"))
            .or_else(|| token.strip_prefix("0X"))
            .unwrap_or(token);
        hid = u64::from_str_radix(hex, 16).ok();
    }
    let hid = hid?;
    for slot in h.dbs.values() {
        if let DbSlot::Present(db) = slot
            && let Some(prog) = db.conn.stmt_scanstatus_program_by_id(hid)
        {
            return Some(prog);
        }
    }
    None
}

/// `test_stmt_scanstatus` (`test1.c:2417-2550`, `SQLITE_ENABLE_STMT_SCANSTATUS`):
/// `sqlite3_stmt_scanstatus ?-flags FLAGS? STMT IDX`
#[cfg(feature = "stmt-scanstatus")]
fn cmd_sqlite3_stmt_scanstatus(host: &SharedHost, args: &[String]) -> TclResult<String> {
    use sqliters_core::{
        ScanStatusValue, SQLITE_SCANSTAT_COMPLEX, SQLITE_SCANSTAT_EST, SQLITE_SCANSTAT_EXPLAIN,
        SQLITE_SCANSTAT_NAME, SQLITE_SCANSTAT_NCYCLE, SQLITE_SCANSTAT_NLOOP,
        SQLITE_SCANSTAT_NVISIT, SQLITE_SCANSTAT_PARENTID, SQLITE_SCANSTAT_SELECTID,
    };
    let mut flags = 0i32;
    let mut b_debug = false;
    if args.len() == 4 {
        let flag_words = parse_list(&args[1]).map_err(TclControl::Error)?;
        for w in flag_words {
            match w.as_str() {
                "complex" => flags |= SQLITE_SCANSTAT_COMPLEX,
                "debug" => b_debug = true,
                other => {
                    return Err(TclControl::Error(format!(
                        "bad flag \"{other}\": must be complex, or debug"
                    )));
                }
            }
        }
    } else if args.len() != 2 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_stmt_scanstatus -flags FLAGS STMT IDX\"".to_owned(),
        ));
    }
    let stmt_tok = &args[args.len() - 2];
    let idx_str = &args[args.len() - 1];
    let idx = parse_tcl_int(idx_str.trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{idx_str}\"")))?
        as i32;
    if b_debug && (flags & SQLITE_SCANSTAT_COMPLEX) == 0 {
        return Err(TclControl::Error(
            "may not specify debug without complex".to_owned(),
        ));
    }
    let Some(prog) = resolve_scanstatus_program(host, stmt_tok) else {
        return Ok(String::new());
    };
    if idx < 0 {
        let n_cycle = match prog.scanstatus_v2(-1, SQLITE_SCANSTAT_NCYCLE, flags) {
            Some(ScanStatusValue::Int64(v)) => v,
            _ => 0,
        };
        return Ok(format_list(&["nCycle".to_owned(), n_cycle.to_string()]));
    }
    let Some(ScanStatusValue::Int64(n_loop)) =
        prog.scanstatus_v2(idx, SQLITE_SCANSTAT_NLOOP, flags)
    else {
        return Ok(String::new());
    };
    let n_visit = match prog.scanstatus_v2(idx, SQLITE_SCANSTAT_NVISIT, flags) {
        Some(ScanStatusValue::Int64(v)) => v,
        _ => -1,
    };
    let r_est = match prog.scanstatus_v2(idx, SQLITE_SCANSTAT_EST, flags) {
        Some(ScanStatusValue::Float(v)) => v,
        _ => 0.0,
    };
    let z_name = match prog.scanstatus_v2(idx, SQLITE_SCANSTAT_NAME, flags) {
        Some(ScanStatusValue::Text(Some(s))) => s,
        _ => String::new(),
    };
    let z_explain = match prog.scanstatus_v2(idx, SQLITE_SCANSTAT_EXPLAIN, flags) {
        Some(ScanStatusValue::Text(Some(s))) => s,
        _ => String::new(),
    };
    let i_select_id = match prog.scanstatus_v2(idx, SQLITE_SCANSTAT_SELECTID, flags) {
        Some(ScanStatusValue::Int32(v)) => v,
        _ => -1,
    };
    let i_parent_id = match prog.scanstatus_v2(idx, SQLITE_SCANSTAT_PARENTID, flags) {
        Some(ScanStatusValue::Int32(v)) => v,
        _ => -1,
    };
    let n_cycle = match prog.scanstatus_v2(idx, SQLITE_SCANSTAT_NCYCLE, flags) {
        Some(ScanStatusValue::Int64(v)) => v,
        _ => -1,
    };
    let mut ret = vec![
        "nLoop".to_owned(),
        n_loop.to_string(),
        "nVisit".to_owned(),
        n_visit.to_string(),
        "nEst".to_owned(),
        format_tcl_double(r_est),
        "zName".to_owned(),
        z_name,
        "zExplain".to_owned(),
        z_explain,
        "iSelectId".to_owned(),
        i_select_id.to_string(),
        "iParentId".to_owned(),
        i_parent_id.to_string(),
        "nCycle".to_owned(),
        n_cycle.to_string(),
    ];
    if b_debug
        && let Some(p_scan) = prog.a_scan.get(idx as usize)
    {
        let mut range_list = Vec::new();
        let mut csr_list = Vec::new();
        for ii in 0..(p_scan.a_addr_range.len() / 2) {
            let i_start = p_scan.a_addr_range[ii * 2];
            let i_end = p_scan.a_addr_range[ii * 2 + 1];
            if i_start > 0 {
                range_list.push(i_start.to_string());
                range_list.push(i_end.to_string());
            } else if i_start < 0 {
                csr_list.push(i_end.to_string());
            }
        }
        ret.extend([
            "debug_loop".to_owned(),
            p_scan.addr_loop.to_string(),
            "debug_visit".to_owned(),
            p_scan.addr_visit.to_string(),
            "debug_explain".to_owned(),
            p_scan.addr_explain.to_string(),
            "debug_range".to_owned(),
            format_list(&range_list),
            "debug_csr".to_owned(),
            format_list(&csr_list),
        ]);
    }
    Ok(format_list(&ret))
}

/// `test_stmt_scanstatus_reset` (`test1.c:2555-2571`, `SQLITE_ENABLE_STMT_SCANSTATUS`):
/// `sqlite3_stmt_scanstatus_reset STMT`
#[cfg(feature = "stmt-scanstatus")]
fn cmd_sqlite3_stmt_scanstatus_reset(host: &SharedHost, args: &[String]) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_stmt_scanstatus_reset STMT\"".to_owned(),
        ));
    }
    if let Some(prog) = resolve_scanstatus_program(host, &args[0]) {
        prog.scanstatus_reset();
    }
    Ok(String::new())
}

fn cmd_sqlite3_db_config(host: &SharedHost, cmd_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() < 2 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{cmd_name} DB OPTION ?BOOLEAN?\""
        )));
    }
    let db_id = {
        let h = host.borrow();
        let Some(id) = h.resolve_db_id(&args[0]) else {
            return Ok("0".to_string());
        };
        id
    };
    let mut opt = args[1].trim();
    if let Some(rest) = opt.strip_prefix("SQLITE_") {
        opt = rest;
    }
    if let Some(rest) = opt.strip_prefix("DBCONFIG_") {
        opt = rest;
    }
    // test1.c also strips "ENABLE_"; QPSG is SQLITE_DBCONFIG_ENABLE_QPSG
    if opt == "QPSG" || opt == "ENABLE_QPSG" {
        let conn = {
            let h = host.borrow();
            let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
                return Ok("0".to_string());
            };
            Arc::clone(&db.conn)
        };
        let set = match args.get(2) {
            Some(v) => {
                let v = parse_tcl_int(v.trim()).ok_or_else(|| {
                    TclControl::Error(format!("expected integer but got \"{v}\""))
                })?;
                (v >= 0).then_some(v > 0)
            }
            None => None,
        };
        return Ok(i32::from(conn.db_config_enable_qpsg(set)).to_string());
    }
    if opt == "TRIGGER_EQP" {
        let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
        let set = match args.get(2) {
            Some(v) => {
                let v = parse_tcl_int(v.trim()).ok_or_else(|| {
                    TclControl::Error(format!("expected integer but got \"{v}\""))
                })?;
                (v >= 0).then_some(v > 0)
            }
            None => None,
        };
        return Ok(i32::from(conn.db_config_trigger_eqp(set)).to_string());
    }
    if opt == "STMT_SCANSTATUS" {
        let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
        let set = match args.get(2) {
            Some(v) => {
                let v = parse_tcl_int(v.trim()).ok_or_else(|| {
                    TclControl::Error(format!("expected integer but got \"{v}\""))
                })?;
                (v >= 0).then_some(v > 0)
            }
            None => None,
        };
        return Ok(i32::from(conn.db_config_stmt_scanstatus(set)).to_string());
    }
    if opt == "ENABLE_FTS3_TOKENIZER" || opt == "FTS3_TOKENIZER" {
        let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
        let set = match args.get(2) {
            Some(v) => {
                let v = parse_tcl_int(v.trim()).ok_or_else(|| {
                    TclControl::Error(format!("expected integer but got \"{v}\""))
                })?;
                (v >= 0).then_some(v > 0)
            }
            None => None,
        };
        return Ok(i32::from(conn.db_config_enable_fts3_tokenizer(set)).to_string());
    }
    if opt == "ENABLE_LOAD_EXTENSION" {
        let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
        let set = match args.get(2) {
            Some(v) => {
                let v = parse_tcl_int(v.trim()).ok_or_else(|| {
                    TclControl::Error(format!("expected integer but got \"{v}\""))
                })?;
                (v >= 0).then_some(v > 0)
            }
            None => None,
        };
        return Ok(i32::from(conn.db_config_enable_load_extension(set)).to_string());
    }
    if opt == "VDBE_TRACE" {
        let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
        let set = match args.get(2) {
            Some(v) => {
                let v = parse_tcl_int(v.trim()).ok_or_else(|| {
                    TclControl::Error(format!("expected integer but got \"{v}\""))
                })?;
                (v >= 0).then_some(v > 0)
            }
            None => None,
        };
        return Ok(i32::from(conn.db_config_vdbe_trace(set)).to_string());
    }
    if opt == "LEGACY_FILE_FORMAT" {
        let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
        let set = match args.get(2) {
            Some(v) => {
                let v = parse_tcl_int(v.trim()).ok_or_else(|| {
                    TclControl::Error(format!("expected integer but got \"{v}\""))
                })?;
                (v >= 0).then_some(v > 0)
            }
            None => None,
        };
        return Ok(i32::from(conn.db_config_legacy_file_format(set)).to_string());
    }
    if opt == "NO_CKPT_ON_CLOSE" {
        let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
        let set = match args.get(2) {
            Some(v) => {
                let v = parse_tcl_int(v.trim()).ok_or_else(|| {
                    TclControl::Error(format!("expected integer but got \"{v}\""))
                })?;
                (v >= 0).then_some(v > 0)
            }
            None => None,
        };
        return Ok(i32::from(conn.db_config_no_ckpt_on_close(set)).to_string());
    }
    if opt == "RESET_DB" {
        let conn = {
            let h = host.borrow();
            let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
                return Ok("0".to_string());
            };
            Arc::clone(&db.conn)
        };
        let set = match args.get(2) {
            Some(v) => {
                let v = parse_tcl_int(v.trim()).ok_or_else(|| {
                    TclControl::Error(format!("expected integer but got \"{v}\""))
                })?;
                (v >= 0).then_some(v > 0)
            }
            None => None,
        };
        return Ok(i32::from(conn.db_config_reset_database(set)).to_string());
    }
    let mapped = if opt.eq_ignore_ascii_case("ENABLE_VIEW") || opt.eq_ignore_ascii_case("VIEW") {
        Some("enable_view")
    } else if opt.eq_ignore_ascii_case("ENABLE_TRIGGER") || opt.eq_ignore_ascii_case("TRIGGER") {
        Some("enable_trigger")
    } else if opt.eq_ignore_ascii_case("DQS_DML") {
        Some("dqs_dml")
    } else if opt.eq_ignore_ascii_case("DQS_DDL") {
        Some("dqs_ddl")
    } else if opt.eq_ignore_ascii_case("DEFENSIVE") {
        Some("defensive")
    } else if opt.eq_ignore_ascii_case("TRUSTED_SCHEMA") {
        Some("trusted_schema")
    } else {
        None
    };
    if let Some(canonical) = mapped {
        let mut sub_args = vec![canonical.to_string()];
        if let Some(v) = args.get(2) {
            sub_args.push(v.clone());
        }
        return db_config_subcmd(host, &args[0], db_id, &sub_args);
    }
    Ok("0".to_string())
}

fn cmd_ifcapable(host: &SharedHost, interp: &mut TclInterp, args: &[String]) -> TclResult<String> {
    if args.len() < 2 {
        return Err(TclControl::Error("wrong # args to ifcapable".to_string()));
    }
    let ok = eval_capable_expr(host, interp, &args[0])?;
    if ok {
        interp.eval(&args[1])
    } else if args.len() >= 4 && args[2] == "else" {
        interp.eval(&args[3])
    } else if args.len() == 3 {
        interp.eval(&args[2])
    } else {
        Ok(String::new())
    }
}

fn eval_capable_expr(_host: &SharedHost, interp: &mut TclInterp, raw: &str) -> TclResult<bool> {
    let mut rewritten = String::new();
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        // (tester.tcl fix_ifcapable_expr: every run of alphanumerics and '_' is an option
        // name, "8_3_names" included)
        if chars[i].is_ascii_alphanumeric() || chars[i] == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            let key = format!("::sqlite_options({word})");
            // tester.tcl: `$::sqlite_options(name)`; a name test_config.c does not define is an
            // "no such element in array" error
            let v = interp.get_var(&key).map_err(TclControl::Error)?;
            rewritten.push_str(&v);
        } else {
            rewritten.push(chars[i]);
            i += 1;
        }
    }
    let val = eval_expr(interp, &rewritten)?;
    val.as_bool().map_err(TclControl::Error)
}

fn cmd_reset_db(host: &SharedHost, interp: &mut TclInterp) -> TclResult<String> {
    // 1. tester.tcl reset_db: `catch {db close}`. Statements still open keep their
    //    connection open (sqlite3_close() fails with SQLITE_BUSY) and keep working.
    let existing_db_id = host.borrow().resolve_db_id("db");
    if let Some(db_id) = existing_db_id {
        {
            let _interp = enter_interp_scope(interp);
            let _ = db_close_cmd(host, "db", db_id);
        }
        delete_host_cmd_if_exists(host, interp, "db");
    }

    // 2. Remove `test.db` and rollback/WAL sidecars now that handles are closed.
    for suffix in ["test.db", "test.db-journal", "test.db-wal", "test.db-shm"] {
        let p = interp.resolve_path(suffix);
        let _ = fs::remove_file(p);
    }

    // 3. Reopen `"db"` with the `testfixture` profile (`1024` page size + domain `LockGeometry`).
    let (opts, vfs) = {
        let h = host.borrow();
        (h.open_options(), h.disk_vfs())
    };
    let db_path = interp.resolve_path("test.db");
    let conn = {
        let _interp = enter_interp_scope(interp);
        Connection::open_with_vfs_and_options(
            vfs,
            Some(&db_path),
            OpenFlags::READWRITE | OpenFlags::CREATE,
            opts,
        )
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?
    };
    let _ = conn.set_working_dir(Some(interp.cwd.clone()));
    let _ = conn.set_enable_test_functions(true);
    // (testfixture is built with SQLITE_ENABLE_PERCENTILE)
    let _ = conn.register_percentile_functions();

    interp.remove_non_host_cmd("db");
    let (new_db_id, ptr_token) = host.borrow_mut().register_new_db("db".to_string(), conn);
    // (reset_db opens `db` through tester.tcl's sqlite3 proc: "db cache size 3")
    set_tester_eval_cache(host, "db");
    let _ = interp.set_var("::DB", ptr_token);

    if let Ok(setup) = interp.get_var("::SETUP_SQL")
        && !setup.trim().is_empty()
    {
        run_sql_headless(host, interp, new_db_id, &setup)?;
    }
    Ok(String::new())
}

fn floor_utf8_boundary(s: &str, max_bytes: usize) -> usize {
    let mut idx = max_bytes.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn cmd_prepare(
    host: &SharedHost,
    interp: &mut TclInterp,
    cmd_name: &str,
    mode: PrepareMode,
    args: &[String],
) -> TclResult<String> {
    cmd_prepare_flags(host, interp, cmd_name, mode, args, None, None)
}

/// `cmd_prepare`; `flags` is the `sqlite3_prepare_v3` flags argument (`None`: v1/v2).
fn cmd_prepare_flags(
    host: &SharedHost,
    interp: &mut TclInterp,
    cmd_name: &str,
    mode: PrepareMode,
    args: &[String],
    flags: Option<u32>,
    scope: Option<&mut dyn ScopedScalarSql>,
) -> TclResult<String> {
    if args.len() != 3 && args.len() != 4 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{cmd_name} DB sql bytes ?tailvar?\""
        )));
    }
    let dbn = &args[0];
    let full_sql = &args[1];
    let n_bytes = parse_tcl_int(args[2].trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[2])))?;
    let tail_var = args.get(3);
    if api_handle_closed(dbn) {
        // sqlite3_prepare on a zombie connection (sqlite3_close_v2 with statements open):
        // sqlite3SafetyCheckOk() fails with SQLITE_MISUSE
        return Err(TclControl::Error("(21) bad parameter or other API misuse".to_string()));
    }

    let (db_id, conn) = {
        let h = host.borrow();
        let Some(id) = h.resolve_db_id(dbn) else {
            return Err(TclControl::Error(format!("not a database: {dbn}")));
        };
        let Some(DbSlot::Present(db)) = h.dbs.get(&id) else {
            return Err(TclControl::Error(format!("not a database: {dbn}")));
        };
        (id, Arc::clone(&db.conn))
    };

    let (slice_sql, raw_limit) = if n_bytes < 0 {
        (full_sql.as_str(), full_sql.len())
    } else {
        let requested = (n_bytes as usize).min(full_sql.len());
        let valid_end = floor_utf8_boundary(full_sql, requested);
        (&full_sql[..valid_end], requested)
    };

    let parsed_preview = sqliters_syntax::parse_one(slice_sql);
    // sqlite3Prepare(): an SQL text given with its length (not ending at its terminator) is
    // checked against SQLITE_LIMIT_SQL_LENGTH before it is parsed
    let too_long = n_bytes >= 0
        && (n_bytes as usize) <= full_sql.len()
        && n_bytes > i64::from(conn.limit(1, -1));
    let prep_res = if too_long {
        Err(SqliteError::new(ErrorCode::TooBig, "statement too long"))
    } else {
        let _interp_guard = enter_interp_scope(interp);
        match (scope, flags) {
            // (a prepare from inside a callback: the connection is lent by the running statement)
            (Some(scope), flags) => scope.prepare_stmt(slice_sql, if flags.is_some() { PrepareMode::V2 } else { mode }, flags.unwrap_or(0)),
            (None, Some(flags)) => conn.prepare_v3(slice_sql, flags),
            (None, None) => conn.prepare_with_mode(slice_sql, mode),
        }
    };
    drop(conn);

    match prep_res {
        Ok(stmt) => {
            let unparsed_in_slice = stmt.tail().len();
            let consumed_len = slice_sql.len().saturating_sub(unparsed_in_slice);
            let computed_tail = if raw_limit == slice_sql.len() {
                slice_sql[consumed_len..].to_string()
            } else {
                String::from_utf8_lossy(&full_sql.as_bytes()[consumed_len..raw_limit]).into_owned()
            };

            let is_empty_stmt = matches!(parsed_preview, Ok((None, _)));
            if is_empty_stmt {
                // Empty/comment-only SQL returns `""` (`pStmt == NULL` in `test1.c:5155, 5229`)
                // and must NOT leave an open statement handle registered on `db`.
                let _ = stmt.finalize();
                host.borrow_mut().clear_db_error(db_id);
                if let Some(tv) = tail_var {
                    interp
                        .set_var(tv, computed_tail)
                        .map_err(TclControl::Error)?;
                }
                return Ok(String::new());
            }

            let col_names = stmt.column_names().to_vec();
            let stmt_id = {
                let mut h = host.borrow_mut();
                h.clear_db_error(db_id);
                let id = h.alloc_stmt_id();
                h.lock_stmts().insert(
                    id.clone(),
                    StmtSlot::Present(Box::new(PreparedStmtRecord {
                        stmt,
                        owner_db_id: db_id,
                        current_row: None,
                        column_names: col_names,
                    })),
                );
                id
            };

            if let Some(tv) = tail_var {
                interp
                    .set_var(tv, computed_tail)
                    .map_err(TclControl::Error)?;
            }
            Ok(stmt_id)
        }
        Err(e) => {
            let msg = sqlite_err_text(&e);
            let effective_rc =
                host.borrow_mut()
                    .set_db_error(db_id, e.code as i32, e.extended_code, msg.clone());
            // Per `test1.c:5139` (`sqlite3_prepare`), `zTail` is written even on semantic
            // compile failure (`no such table`/`column`), whereas `test1.c:5216`
            // (`sqlite3_prepare_v2`) writes `tailvar` only on `SQLITE_OK`.
            if mode == PrepareMode::V1
                && let Some(tv) = tail_var
            {
                let v1_tail = match parsed_preview {
                    // the failed prepare's own `*pzTail` (sqlite3RunParser: where the parser stopped)
                    _ if let Some(stopped) = e.tail => {
                        let consumed = stopped.min(slice_sql.len());
                        String::from_utf8_lossy(&full_sql.as_bytes()[consumed..raw_limit]).into_owned()
                    }
                    Ok((_, rem_tail)) => {
                        let consumed = slice_sql.len().saturating_sub(rem_tail.len());
                        String::from_utf8_lossy(&full_sql.as_bytes()[consumed..raw_limit])
                            .into_owned()
                    }
                    Err(_) => String::new(),
                };
                let _ = interp.set_var(tv, v1_tail);
            }
            Err(TclControl::Error(format!("({effective_rc}) {msg}")))
        }
    }
}

fn cmd_step(host: &SharedHost, interp: &mut TclInterp, args: &[String], scope: Option<&mut dyn ScopedScalarSql>) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_step STMT\"".to_string(),
        ));
    }
    let id = args[0].as_str();
    if id.is_empty() {
        return Ok("SQLITE_MISUSE".to_string());
    }

    let mut rec = {
        let h = host.borrow();
        let mut st = h.lock_stmts();
        let Some(slot) = st.get_mut(id) else {
            return Ok("SQLITE_MISUSE".to_string());
        };
        let StmtSlot::Present(ref mut cur) = *slot else {
            return Ok("SQLITE_MISUSE".to_string());
        };
        let checked_out_names = std::mem::take(&mut cur.column_names);
        let prev = std::mem::replace(
            slot,
            StmtSlot::CheckedOut {
                column_names: checked_out_names,
            },
        );
        let StmtSlot::Present(owned) = prev else {
            unreachable!()
        };
        owned
    };

    let owner_db_id = rec.owner_db_id;
    let mode = rec.stmt.prepare_mode();
    let extended = matches!(host.borrow().dbs.get(&owner_db_id),
        Some(DbSlot::Present(db)) if db.extended_result_codes);
    rec.stmt.set_c_nested_extended_codes(extended);
    let (reprepare_count, _) = rec.stmt.c_reprepare_status();
    if rec.stmt.c_step_autoreset_transfers_diagnostic() {
        let _interp_guard = enter_interp_scope(interp);
        let reset = rec.stmt.reset();
        cleanup_statement_result(host, owner_db_id, true, reset);
    }
    let step_res = step_in_interp(host, interp, owner_db_id, &mut rec.stmt, scope);

    let (new_reprepare_count, after_schema_check) = rec.stmt.c_reprepare_status();
    if mode == PrepareMode::V2 && step_res.is_ok() && new_reprepare_count != reprepare_count {
        let mut h = host.borrow_mut();
        if after_schema_check {
            // The executed OP_Transaction transferred its schema error before reprepare.
            let schema = ErrorCode::Schema;
            h.set_db_error(owner_db_id, schema as i32, schema as i32, schema.as_str().to_owned());
        } else {
            h.clear_db_error(owner_db_id);
        }
    }

    let ret_code_name = match step_res {
        Ok(StepResult::Row(row)) => {
            rec.current_row = Some(row);
            host.borrow_mut()
                .set_db_step_status(owner_db_id, ErrorCode::Row as i32);
            "SQLITE_ROW".to_string()
        }
        Ok(StepResult::Done) => {
            rec.current_row = None;
            host.borrow_mut()
                .set_db_step_status(owner_db_id, ErrorCode::Done as i32);
            "SQLITE_DONE".to_string()
        }
        Err(e) => {
            rec.current_row = None;
            if mode == PrepareMode::V1 && !matches!(e.code, ErrorCode::Busy | ErrorCode::Misuse) {
                // The expired V1 early return leaves the connection diagnostic
                // alone. An executed legacy error updates only db->errCode.
                if rec.stmt.c_nested_write_diagnostic() {
                    host.borrow_mut().set_db_error(
                        owner_db_id, e.code as i32, e.extended_code, e.message,
                    );
                } else if !rec.stmt.c_v1_expired_before_run() {
                    host.borrow_mut().set_db_step_status(owner_db_id, ErrorCode::Error as i32);
                }
                "SQLITE_ERROR".to_string()
            } else {
                let eff = host.borrow_mut().set_db_error(
                    owner_db_id,
                    e.code as i32,
                    e.extended_code,
                    e.message,
                );
                sqlite_err_name(eff).to_string()
            }
        }
    };

    let h = host.borrow();
    let mut st = h.lock_stmts();
    if let Some(slot) = st.get_mut(id) {
        if let StmtSlot::CheckedOut { column_names } = slot {
            if column_names.as_slice() == rec.stmt.column_names() {
                rec.column_names = std::mem::take(column_names);
            } else {
                rec.column_names = rec.stmt.column_names().to_vec();
            }
        } else {
            rec.column_names = rec.stmt.column_names().to_vec();
        }
        *slot = StmtSlot::Present(rec);
    }
    drop(st);
    drop(h);
    Ok(ret_code_name)
}

fn cleanup_statement_result(
    host: &SharedHost,
    db_id: DbId,
    transfer: bool,
    result: sqliters_types::Result<()>,
) -> &'static str {
    match result {
        Ok(()) => {
            if transfer {
                host.borrow_mut().clear_db_error(db_id);
            }
            "SQLITE_OK"
        }
        Err(e) => {
            let result = if transfer {
                host.borrow_mut().set_db_error(db_id, e.code as i32, e.extended_code, e.message)
            } else {
                host.borrow().db_result_code(db_id, e.code as i32, e.extended_code)
            };
            sqlite_err_name(result)
        }
    }
}

/// test1.c `testPointerToString()`: a handle is the text "ptr:%p" of its pointer. The harness
/// gives connection `id` and statement `serial` stable stand-in addresses.
const DB_PTR_BASE: u64 = 0x5600_0000_0000;
const STMT_PTR_BASE: u64 = 0x5610_0000_0000;
const STMT_PTR_STRIDE: u64 = 0x400;

fn db_ptr_token(id: u64) -> String {
    format!("ptr:0x{:x}", DB_PTR_BASE + id * 0x1_0000)
}

fn stmt_ptr_token(serial: u64) -> String {
    format!("ptr:0x{:x}", STMT_PTR_BASE + serial * STMT_PTR_STRIDE)
}

/// The serial number of a statement handle made by [`stmt_ptr_token`].
fn stmt_serial(token: &str) -> Option<u64> {
    let addr = u64::from_str_radix(token.strip_prefix("ptr:0x")?, 16).ok()?;
    let off = addr.checked_sub(STMT_PTR_BASE)?;
    (off % STMT_PTR_STRIDE == 0).then_some(off / STMT_PTR_STRIDE)
}

/// `sqlite3TestTextToPtr()` of a handle text that is the NULL pointer ("0", "0x0", ...).
fn is_null_ptr_text(text: &str) -> bool {
    let digits = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")).unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|b| b == b'0')
}

fn cmd_stmt_reset(host: &SharedHost, interp: &mut TclInterp, args: &[String], scope: Option<&mut dyn ScopedScalarSql>) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_reset <STMT>\"".to_string(),
        ));
    }
    let id = args[0].as_str();
    // (sqlite3TestTextToPtr: "0" is the NULL statement, which sqlite3_reset() and
    // sqlite3_finalize() accept)
    if id.is_empty() || is_null_ptr_text(id) {
        return Ok("SQLITE_OK".to_string());
    }

    let mut rec = {
        let h = host.borrow();
        let mut st = h.lock_stmts();
        let Some(slot) = st.get_mut(id) else {
            return Ok("SQLITE_MISUSE".to_string());
        };
        let StmtSlot::Present(ref cur) = *slot else {
            return Ok("SQLITE_MISUSE".to_string());
        };
        let prev = std::mem::replace(
            slot,
            StmtSlot::CheckedOut {
                column_names: cur.column_names.clone(),
            },
        );
        let StmtSlot::Present(owned) = prev else {
            unreachable!()
        };
        owned
    };

    rec.current_row = None;
    let owner_db_id = rec.owner_db_id;
    let transfer = rec.stmt.c_cleanup_transfers_diagnostic();
    let reset_res = {
        let _interp_guard = enter_interp_scope(interp);
        match scope {
            Some(scope) => scope.reset_stmt(&mut rec.stmt),
            None => rec.stmt.reset(),
        }
    };
    let ret_name = cleanup_statement_result(host, owner_db_id, transfer, reset_res);

    let h = host.borrow();
    let mut st = h.lock_stmts();
    if st.contains_key(id) {
        st.insert(id.to_string(), StmtSlot::Present(rec));
    }
    Ok(ret_name.to_owned())
}

fn cmd_stmt_finalize(
    host: &SharedHost,
    interp: &mut TclInterp,
    args: &[String],
    scope: Option<&mut dyn ScopedScalarSql>,
) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_finalize <STMT>\"".to_string(),
        ));
    }
    let id = args[0].as_str();
    // (sqlite3TestTextToPtr: "0" is the NULL statement, which sqlite3_reset() and
    // sqlite3_finalize() accept)
    if id.is_empty() || is_null_ptr_text(id) {
        return Ok("SQLITE_OK".to_string());
    }

    let rec = {
        let h = host.borrow();
        let mut st = h.lock_stmts();
        match st.remove(id) {
            Some(StmtSlot::Present(owned)) => owned,
            Some(other @ StmtSlot::CheckedOut { .. }) => {
                st.insert(id.to_string(), other);
                return Ok("SQLITE_MISUSE".to_string());
            }
            None => return Ok("SQLITE_MISUSE".to_string()),
        }
    };

    let owner_db_id = rec.owner_db_id;
    let transfer = rec.stmt.c_cleanup_transfers_diagnostic();
    let fin_res = {
        let _interp_guard = enter_interp_scope(interp);
        match scope {
            Some(scope) => scope.finalize_stmt(rec.stmt),
            None => rec.stmt.finalize(),
        }
    };
    Ok(cleanup_statement_result(host, owner_db_id, transfer, fin_res).to_owned())
}

fn cmd_col_count(host: &SharedHost, data_count_only: bool, args: &[String]) -> TclResult<String> {
    let id = args.first().map_or("", String::as_str);
    if id.is_empty() {
        return Ok("0".to_string());
    }
    let h = host.borrow();
    let st = h.lock_stmts();
    let cnt = match st.get(id) {
        Some(StmtSlot::Present(rec)) => {
            if data_count_only {
                rec.current_row.as_ref().map_or(0, Row::len)
            } else {
                rec.stmt.column_names().len()
            }
        }
        Some(StmtSlot::CheckedOut { column_names, .. }) => {
            if data_count_only {
                0
            } else {
                column_names.len()
            }
        }
        None => 0,
    };
    Ok(cnt.to_string())
}

fn cmd_col_name(host: &SharedHost, args: &[String]) -> TclResult<String> {
    if args.len() != 2 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_column_name STMT column\"".to_string(),
        ));
    }
    let id = args[0].as_str();
    let col = parse_tcl_int(args[1].trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[1])))?;
    if id.is_empty() || col < 0 {
        return Ok(String::new());
    }
    let col_idx = col as usize;
    let h = host.borrow();
    let st = h.lock_stmts();
    let name = match st.get(id) {
        Some(StmtSlot::Present(rec)) => rec.stmt.column_names().get(col_idx).cloned(),
        Some(StmtSlot::CheckedOut { column_names, .. }) => column_names.get(col_idx).cloned(),
        None => None,
    }
    .unwrap_or_default();
    Ok(name)
}

fn cmd_col_meta_str(
    host: &SharedHost,
    args: &[String],
    cmd: &str,
    getter: fn(&Statement, usize) -> Option<String>,
) -> TclResult<String> {
    if args.len() != 2 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{cmd} STMT column\""
        )));
    }
    let id = args[0].as_str();
    let col = parse_tcl_int(args[1].trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[1])))?;
    if id.is_empty() || col < 0 {
        return Ok(String::new());
    }
    let col_idx = col as usize;
    let h = host.borrow();
    let st = h.lock_stmts();
    let val = match st.get(id) {
        Some(StmtSlot::Present(rec)) => getter(&rec.stmt, col_idx),
        _ => None,
    }
    .unwrap_or_default();
    Ok(val)
}

fn with_current_col_value<F, R>(host: &SharedHost, args: &[String], cmd: &str, f: F) -> TclResult<R>
where
    F: FnOnce(Option<&Value>) -> R,
{
    if args.len() != 2 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{cmd} STMT column\""
        )));
    }
    let id = args[0].as_str();
    let col = parse_tcl_int(args[1].trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[1])))?;
    if id.is_empty() || col < 0 {
        return Ok(f(None));
    }
    let col_idx = col as usize;
    let h = host.borrow();
    let st = h.lock_stmts();
    let val_opt = match st.get(id) {
        Some(StmtSlot::Present(rec)) => rec.current_row.as_ref().and_then(|r| r.get(col_idx)),
        _ => None,
    };
    Ok(f(val_opt))
}

fn cmd_col_type(host: &SharedHost, args: &[String]) -> TclResult<String> {
    with_current_col_value(host, args, "sqlite3_column_type", |v| {
        match v {
            Some(Value::Integer(_)) => "INTEGER",
            Some(Value::Real(_)) => "FLOAT",
            Some(Value::Text(_) | Value::RawText(_)) => "TEXT",
            Some(Value::Blob(_)) => "BLOB",
            Some(Value::Null) | None => "NULL",
        }
        .to_string()
    })
}

fn cmd_col_text(host: &SharedHost, args: &[String]) -> TclResult<String> {
    with_current_col_value(host, args, "sqlite3_column_text", |v| match v {
        Some(val) => value_to_tcl_str(val, ""),
        None => String::new(),
    })
}

fn cmd_col_int(host: &SharedHost, wide: bool, args: &[String]) -> TclResult<String> {
    let cmd = if wide {
        "sqlite3_column_int64"
    } else {
        "sqlite3_column_int"
    };
    with_current_col_value(host, args, cmd, |v| {
        // sqlite3_column_int64(): sqlite3VdbeIntValue(), the leading integer of a text
        let i = v.map_or(0, Value::to_integer_lossy);
        if wide {
            i.to_string()
        } else {
            (i as i32).to_string()
        }
    })
}

fn cmd_col_double(host: &SharedHost, args: &[String]) -> TclResult<String> {
    with_current_col_value(host, args, "sqlite3_column_double", |v| {
        // sqlite3_column_double(): sqlite3VdbeRealValue()
        let r = v.map_or(0.0, Value::to_real_lossy);
        format_sqlite_real(r)
    })
}

fn cmd_col_bytes(host: &SharedHost, args: &[String]) -> TclResult<String> {
    with_current_col_value(host, args, "sqlite3_column_bytes", |v| {
        let len = match v {
            Some(Value::Null) | None => 0,
            Some(Value::Blob(b)) => b.len(),
            Some(other) => value_to_tcl_str(other, "").len(),
        };
        len.to_string()
    })
}

fn cmd_col_blob(host: &SharedHost, args: &[String]) -> TclResult<String> {
    with_current_col_value(host, args, "sqlite3_column_blob", |v| match v {
        Some(Value::Blob(b)) => b.iter().map(|&byte| byte as char).collect(),
        Some(Value::Text(s)) => s.clone(),
        Some(Value::RawText(b)) => b.iter().map(|&byte| byte as char).collect(),
        Some(Value::Integer(_) | Value::Real(_)) => value_to_tcl_str(v.unwrap(), ""),
        Some(Value::Null) | None => String::new(),
    })
}

fn cmd_stmt_sql(host: &SharedHost, args: &[String]) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_sql STMT\"".to_string(),
        ));
    }
    let id = args[0].as_str();
    if id.is_empty() {
        return Ok(String::new());
    }
    let h = host.borrow();
    let st = h.lock_stmts();
    let sql = match st.get(id) {
        Some(StmtSlot::Present(rec)) => rec.stmt.sql().to_string(),
        _ => String::new(),
    };
    Ok(sql)
}

fn cmd_stmt_busy(host: &SharedHost, args: &[String]) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_stmt_busy STMT\"".to_string(),
        ));
    }
    let id = args[0].as_str();
    if id.is_empty() {
        return Ok("0".to_string());
    }
    let h = host.borrow();
    let st = h.lock_stmts();
    let busy = match st.get(id) {
        Some(StmtSlot::Present(rec)) => rec.stmt.is_busy(),
        Some(StmtSlot::CheckedOut { .. }) => true,
        None => false,
    };
    Ok(if busy { "1" } else { "0" }.to_string())
}

/// test1.c test_stmt_readonly / test_stmt_isexplain: a NULL statement is read-only and
/// not an EXPLAIN.
fn cmd_stmt_readonly_isexplain(host: &SharedHost, name: &str, args: &[String]) -> TclResult<String> {
    let [id] = args else {
        return Err(TclControl::Error(format!("wrong # args: should be \"{name} STMT\"")));
    };
    let readonly = name == "sqlite3_stmt_readonly";
    if id.is_empty() || id == "0" {
        return Ok(if readonly { "1" } else { "0" }.to_string());
    }
    let h = host.borrow();
    let st = h.lock_stmts();
    let Some(StmtSlot::Present(rec)) = st.get(id.as_str()) else {
        return Err(TclControl::Error(format!("no such statement: {id}")));
    };
    Ok(if readonly {
        if rec.stmt.c_stmt_readonly() { "1" } else { "0" }.to_string()
    } else {
        rec.stmt.c_stmt_isexplain().to_string()
    })
}

/// test1.c test_stmt_explain: `sqlite3_stmt_explain STMT INT` returns the result code.
fn cmd_stmt_explain(host: &SharedHost, name: &str, args: &[String]) -> TclResult<String> {
    let [id, mode] = args else {
        return Err(TclControl::Error(format!("wrong # args: should be \"{name} STMT INT")));
    };
    let mode = parse_tcl_int(mode.trim())
        .and_then(|n| i32::try_from(n).ok())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{mode}\"")))?;
    let h = host.borrow();
    let mut st = h.lock_stmts();
    let Some(StmtSlot::Present(rec)) = st.get_mut(id.as_str()) else {
        return Err(TclControl::Error(format!("no such statement: {id}")));
    };
    Ok(rec.stmt.c_stmt_explain(mode).to_string())
}

fn cmd_uses_stmt_journal(host: &SharedHost, args: &[String]) -> TclResult<String> {
    let [id] = args else {
        return Err(TclControl::Error(
            "wrong # args: should be \"uses_stmt_journal STMT\"".to_string(),
        ));
    };
    let host = host.borrow();
    let st = host.lock_stmts();
    let Some(StmtSlot::Present(record)) = st.get(id) else {
        return Err(TclControl::Error("invalid statement handle".to_string()));
    };
    let uses = record.stmt.uses_stmt_journal_for_testing()
        .map_err(|err| TclControl::Error(err.message))?;
    Ok(if uses { "1" } else { "0" }.to_string())
}

fn cmd_bind_scalar(host: &SharedHost, kind: &str, args: &[String]) -> TclResult<String> {
    let args = if kind == "blob" && args.len() == 5 && args[0] == "-static" {
        &args[1..]
    } else {
        args
    };
    let min_args = if kind == "null" { 2 } else { 3 };
    if args.len() < min_args {
        return Err(TclControl::Error(format!(
            "wrong # args to sqlite3_bind_{kind}"
        )));
    }
    let id = args[0].as_str();
    if id.is_empty() || id == "0" {
        // (a NULL sqlite3_stmt*: sqlite3_bind_*() returns SQLITE_MISUSE, a Tcl error; only the
        // text binders name the code in the message, test1.c:4244-4247)
        return Err(TclControl::Error(if kind == "text" { "SQLITE_MISUSE" } else { "" }.to_string()));
    }
    let idx_raw = parse_tcl_int(args[1].trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[1])))?;

    let val = match kind {
        "null" => Value::Null,
        "int" => {
            let n = parse_tcl_int(args[2].trim()).ok_or_else(|| {
                TclControl::Error(format!("expected integer but got \"{}\"", args[2]))
            })?;
            Value::Integer(i64::from(n as i32))
        }
        "int64" => {
            let n = parse_tcl_int(args[2].trim()).ok_or_else(|| {
                TclControl::Error(format!("expected integer but got \"{}\"", args[2]))
            })?;
            Value::Integer(n)
        }
        "double" => {
            // test1.c test_bind_double(): aSpecialFp[] names give these exact bit patterns;
            // every other string goes through Tcl_GetDoubleFromObj()
            const SPECIAL_FP: [(&str, u64); 10] = [
                ("NaN", 0x7fff_ffff_ffff_ffff),
                ("SNaN", 0x7ff7_ffff_ffff_ffff),
                ("-NaN", 0xffff_ffff_ffff_ffff),
                ("-SNaN", 0xfff7_ffff_ffff_ffff),
                ("+Inf", 0x7ff0_0000_0000_0000),
                ("-Inf", 0xfff0_0000_0000_0000),
                ("Epsilon", 0x0000_0000_0000_0001),
                ("-Epsilon", 0x8000_0000_0000_0001),
                ("NaN0", 0x7ff8_0000_0000_0000),
                ("-NaN0", 0xfff8_0000_0000_0000),
            ];
            let r = match SPECIAL_FP.iter().find(|(name, _)| *name == args[2]) {
                Some((_, bits)) => f64::from_bits(*bits),
                None => parse_tcl_float(args[2].trim()).ok_or_else(|| {
                    TclControl::Error(format!(
                        "expected floating-point number but got \"{}\"",
                        args[2]
                    ))
                })?,
            };
            Value::real(r)
        }
        "text" => {
            // test1.c:4229 (`test_bind_text`): `Tcl_GetByteArrayFromObj(objv[3], &trueLength)`
            // maps Latin-1 code points U+0000..U+00FF to raw bytes (preserving invalid UTF-8
            // sequences like `\x80`, `\xFF`, `\xEF\xBF\xBD` in `badutf2-4.1.*`).
            let raw_bytes: Vec<u8> = if args[2].chars().all(|c| (c as u32) <= 0xff) {
                args[2].chars().map(|c| c as u8).collect()
            } else {
                args[2].as_bytes().to_vec()
            };
            let slice = if let Some(nbyte_str) = args.get(3) {
                let nb = parse_tcl_int(nbyte_str.trim()).ok_or_else(|| {
                    TclControl::Error(format!("expected integer but got \"{nbyte_str}\""))
                })?;
                if nb >= 0 {
                    let lim = (nb as usize).min(raw_bytes.len());
                    &raw_bytes[..lim]
                } else {
                    let end = raw_bytes.iter().position(|&b| b == 0).unwrap_or(raw_bytes.len());
                    &raw_bytes[..end]
                }
            } else {
                raw_bytes.as_slice()
            };
            match std::str::from_utf8(slice) {
                Ok(s) => Value::Text(s.to_owned()),
                Err(_) => Value::RawText(slice.to_vec()),
            }
        }
        "blob" => {
            let raw_bytes: Vec<u8> = args[2].chars().map(|c| (c as u32 & 0xff) as u8).collect();
            if let Some(nbyte_str) = args.get(3) {
                let nb = parse_tcl_int(nbyte_str.trim()).ok_or_else(|| {
                    TclControl::Error(format!("expected integer but got \"{nbyte_str}\""))
                })?;
                if nb >= 0 {
                    let lim = (nb as usize).min(raw_bytes.len());
                    Value::Blob(raw_bytes[..lim].to_vec())
                } else {
                    Value::Blob(raw_bytes)
                }
            } else {
                Value::Blob(raw_bytes)
            }
        }
        "zeroblob" => {
            let n = parse_tcl_int(args[2].trim()).ok_or_else(|| {
                TclControl::Error(format!("expected integer but got \"{}\"", args[2]))
            })?;
            let len = n.max(0) as usize;
            Value::Blob(vec![0u8; len])
        }
        "zeroblob64" => {
            // test1.c test_bind_zeroblob64(): Tcl_GetWideIntFromObj(), then
            // sqlite3_bind_zeroblob64() whose SQLITE_TOOBIG is the Tcl error message
            let n = parse_tcl_int(args[2].trim()).ok_or_else(|| {
                TclControl::Error(format!("expected integer but got \"{}\"", args[2]))
            })?;
            if n > sqliters_types::limits::SQLITE_MAX_LENGTH as i64 {
                return Err(TclControl::Error("SQLITE_TOOBIG".to_string()));
            }
            Value::Blob(vec![0u8; n.max(0) as usize])
        }
        _ => Value::Null,
    };

    let mut rec = {
        let h = host.borrow();
        let mut st = h.lock_stmts();
        let Some(slot) = st.get_mut(id) else {
            return Ok("SQLITE_MISUSE".to_string());
        };
        let StmtSlot::Present(ref cur) = *slot else {
            return Ok("SQLITE_MISUSE".to_string());
        };
        let prev = std::mem::replace(
            slot,
            StmtSlot::CheckedOut {
                column_names: cur.column_names.clone(),
            },
        );
        let StmtSlot::Present(owned) = prev else {
            unreachable!()
        };
        owned
    };

    let owner_db_id = rec.owner_db_id;
    let bind_res = if idx_raw <= 0 {
        Err(SqliteError::new(
            ErrorCode::Range,
            "column index out of range".to_string(),
        ))
    } else if kind == "zeroblob" || kind == "zeroblob64" {
        let n = val.as_bytes().map_or(0, <[u8]>::len);
        rec.stmt.bind_zeroblob(idx_raw as usize, n).map(|_| ())
    } else {
        rec.stmt.bind(idx_raw as usize, val).map(|_| ())
    };

    // test1.c test_bind_*(): an empty result on success, a Tcl error otherwise (named by
    // the error code for text, empty for the others)
    let ret = match bind_res {
        Ok(()) => {
            host.borrow_mut().clear_db_error(owner_db_id);
            Ok(String::new())
        }
        Err(e) => {
            let msg = sqlite_err_text(&e);
            let eff =
                host.borrow_mut()
                    .set_db_error(owner_db_id, e.code as i32, e.extended_code, msg);
            Err(TclControl::Error(if kind == "text" {
                sqlite_err_name(eff).to_string()
            } else {
                String::new()
            }))
        }
    };

    let h = host.borrow();
    let mut st = h.lock_stmts();
    if st.contains_key(id) {
        st.insert(id.to_string(), StmtSlot::Present(rec));
    }
    ret
}

/// Binds the pointer `ptr` to parameter `idx` of the statement `id` (`sqlite3_bind_pointer()`);
/// the result is the return code.
fn bind_pointer_to_stmt(
    host: &SharedHost,
    id: &str,
    idx: i64,
    ptr: sqliters_types::RuntimePointer,
) -> TclResult<Result<(), SqliteError>> {
    let mut rec = {
        let h = host.borrow();
        let mut st = h.lock_stmts();
        let Some(slot) = st.get_mut(id) else {
            return Err(TclControl::Error(format!("invalid statement handle: {id}")));
        };
        let StmtSlot::Present(ref cur) = *slot else {
            return Err(TclControl::Error(format!("invalid statement handle: {id}")));
        };
        let prev = std::mem::replace(slot, StmtSlot::CheckedOut { column_names: cur.column_names.clone() });
        let StmtSlot::Present(owned) = prev else { unreachable!() };
        owned
    };
    let res = if idx <= 0 {
        Err(SqliteError::new(ErrorCode::Range, "column index out of range"))
    } else {
        rec.stmt.bind_pointer(idx as usize, ptr).map(|_| ())
    };
    let owner = rec.owner_db_id;
    match &res {
        Ok(()) => host.borrow_mut().clear_db_error(owner),
        Err(e) => {
            let msg = sqlite_err_text(e);
            host.borrow_mut().set_db_error(owner, e.code as i32, e.extended_code, msg);
        }
    }
    host.borrow().lock_stmts().insert(id.to_string(), StmtSlot::Present(rec));
    Ok(res)
}

fn tcl_int_arg(a: &str) -> TclResult<i64> {
    parse_tcl_int(a.trim()).ok_or_else(|| TclControl::Error(format!("expected integer but got \"{a}\"")))
}

/// test1.c bind_carray_intptr(): `bind_carray_intptr STMT IPARAM INT-0 INT-1 ...`
fn cmd_bind_carray_intptr(host: &SharedHost, args: &[String]) -> TclResult<String> {
    if args.len() < 2 {
        return Err(TclControl::Error("wrong # args: should be \"bind_carray_intptr STMT\"".to_owned()));
    }
    let idx = tcl_int_arg(&args[1])?;
    let mut bytes = Vec::new();
    for a in &args[2..] {
        let v = tcl_int_arg(a)?;
        bytes.extend_from_slice(&(v as i32).to_le_bytes());
    }
    let ptr = sqliters_types::RuntimePointer::new("carray", sqliters_types::CarrayMemory::new(bytes));
    let res = bind_pointer_to_stmt(host, &args[0], idx, ptr)?;
    Ok(sqlite_err_name(res.err().map_or(0, |e| e.code as i32)).to_owned())
}

/// test1.c test_intarray_addr() and its relatives: the address of a new C array of the
/// values (`0` for none).
fn cmd_array_addr(name: &str, args: &[String]) -> TclResult<String> {
    use sqliters_types::{CarrayData, CarrayMemory};
    if args.is_empty() {
        return Ok(sqliters_types::test_pointer_to_string(None));
    }
    let data = match name {
        "intarray_addr" => {
            let mut b = Vec::new();
            for a in args {
                b.extend_from_slice(&(tcl_int_arg(a)? as i32).to_le_bytes());
            }
            CarrayData::Bytes(b)
        }
        "int64array_addr" => {
            let mut b = Vec::new();
            for a in args {
                b.extend_from_slice(&tcl_int_arg(a)?.to_le_bytes());
            }
            CarrayData::Bytes(b)
        }
        "doublearray_addr" => {
            let mut b = Vec::new();
            for a in args {
                let v = parse_tcl_float(a.trim()).ok_or_else(|| {
                    TclControl::Error(format!("expected floating-point number but got \"{a}\""))
                })?;
                b.extend_from_slice(&v.to_le_bytes());
            }
            CarrayData::Bytes(b)
        }
        _ => CarrayData::Text(args.iter().map(|a| Some(a.as_bytes().to_vec())).collect()),
    };
    Ok(sqliters_types::test_pointer_to_string(Some(CarrayMemory::from_data(data))))
}

/// test1.c test_carray_bind(): `sqlite3_carray_bind [options] STMT IDX VALUE ...`; the data
/// is copied (a block of the port cannot be shared with Tcl), so `-static`, `-transient` and
/// `-malloc` differ only in the checks made on the options.
fn cmd_carray_bind(host: &SharedHost, args: &[String]) -> TclResult<String> {
    use sqliters_types::{CarrayBind, CarrayData};
    if args.is_empty() {
        return Ok(String::new());
    }
    let (mut e_type, mut flags_override) = (0i32, 0i32);
    let (mut is_transient, mut is_static) = (false, false);
    // xDel==SQLITE_TRANSIENT (test1.c keeps it for no data even though isTransient is cleared)
    let mut transient_opt = false;
    let mut is_malloc = false;
    let mut i = 0;
    while i < args.len() && args[i].starts_with('-') {
        match args[i].as_str() {
            "-transient" => {
                is_transient = true;
                is_malloc = false;
                transient_opt = true;
                is_static = false;
            }
            "-static" => {
                is_static = true;
                is_malloc = false;
                transient_opt = false;
                is_transient = false;
            }
            "-malloc" => {
                is_malloc = true;
                is_static = false;
                transient_opt = false;
                is_transient = false;
            }
            "-v2" => {}
            "-int32" => e_type = 0,
            "-int64" => e_type = 1,
            "-double" => e_type = 2,
            "-text" => e_type = 3,
            "-blob" => e_type = 4,
            "-flags" if i + 1 < args.len() => {
                i += 1;
                flags_override = tcl_int_arg(&args[i])? as i32;
            }
            "--" => break,
            z => return Err(TclControl::Error(format!("unknown option: {z}"))),
        }
        i += 1;
    }
    if e_type == 3 && !is_static && !is_transient {
        return Err(TclControl::Error("text data must be either -static or -transient".to_owned()));
    }
    if e_type == 4 && !is_static && !is_transient {
        return Err(TclControl::Error("blob data must be either -static or -transient".to_owned()));
    }
    if args.len() - i < 2 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_carray_bind [OPTIONS] STMT IDX VALUE ...\"".to_owned(),
        ));
    }
    let id = args[i].clone();
    let idx = tcl_int_arg(&args[i + 1])?;
    let vals = &args[i + 2..];
    let n_data = vals.len();
    // Every sqlite3_malloc() of test_carray_bind() and sqlite3_carray_bind_v2() is a budgeted
    // buffer here, in C's order (test1.c:4620-4780, carray.c:462-492): the fault simulation
    // and the hard limit see the same allocation points. The buffers C frees before the call
    // returns (`tmp`) give their share back on drop.
    let nomem = || TclControl::Error(ErrorCode::NoMem.as_str().to_owned());
    let ch = |n: usize| sqliters_types::membudget::charge(n, sqliters_types::membudget::Kind::Heap).map_err(|_| nomem());
    let mut tmp: Vec<sqliters_types::membudget::MemGuard> = Vec::new();
    let data = if n_data == 0 {
        // (case 5: aData = "")
        CarrayData::Bytes(Vec::new())
    } else {
        match e_type {
            0..=2 => {
                // `a = sqlite3_malloc( sizeof(int)*nData )` (4 or 8 bytes each)
                tmp.push(ch(n_data * if e_type == 0 { 4 } else { 8 })?);
                let mut b = Vec::new();
                for a in vals {
                    match e_type {
                        0 => b.extend_from_slice(&(tcl_int_arg(a)? as i32).to_le_bytes()),
                        1 => b.extend_from_slice(&tcl_int_arg(a)?.to_le_bytes()),
                        _ => b.extend_from_slice(
                            &parse_tcl_float(a.trim())
                                .ok_or_else(|| {
                                    TclControl::Error(format!("expected floating-point number but got \"{a}\""))
                                })?
                                .to_le_bytes(),
                        ),
                    }
                }
                CarrayData::Bytes(b)
            }
            3 => {
                // `a = sqlite3_malloc( sizeof(char*)*nData )`, then one sqlite3_mprintf("%s")
                tmp.push(ch(n_data * 8)?);
                let mut t = Vec::with_capacity(n_data);
                for v in vals {
                    if v == "NULL" {
                        t.push(None);
                    } else {
                        tmp.push(ch(v.len() + 1)?);
                        t.push(Some(v.as_bytes().to_vec()));
                    }
                }
                CarrayData::Text(t)
            }
            _ => {
                // `a = sqlite3_malloc( sizeof(struct iovec)*nData )`, then sqlite3_malloc64(n)
                // for every element: a zero-length one is NULL, so SQLITE_NOMEM
                tmp.push(ch(n_data * 16)?);
                let mut t = Vec::with_capacity(n_data);
                for v in vals {
                    let bytes: Vec<u8> = v.chars().map(|c| (c as u32 & 0xff) as u8).collect();
                    if bytes.is_empty() {
                        return Err(nomem());
                    }
                    tmp.push(ch(bytes.len())?);
                    t.push(Some(bytes));
                }
                CarrayData::Blob(t)
            }
        }
    };
    // what the bind keeps
    let mut keep: Vec<sqliters_types::membudget::MemGuard> = Vec::new();
    if is_malloc && n_data > 0 && e_type <= 2 {
        // -malloc: `testCarrayAlloc(nByte)` is sqlite3_malloc(n+16); `a` is freed after the copy
        let n_byte = n_data * if e_type == 0 { 4 } else { 8 };
        keep.push(ch(n_byte + 16)?);
        tmp.clear();
    } else if !is_transient {
        // -static: aStaticData, kept by the test until its next call; no option: xDel is
        // sqlite3_free, the bind owns the array
        keep.append(&mut tmp);
    }
    // sqlite3_carray_bind_v2(): the flags must name a data type
    let flags = if flags_override == 0 { e_type } else { flags_override };
    if !(0..=4).contains(&flags) {
        return Err(TclControl::Error(ErrorCode::Error.as_str().to_owned()));
    }
    // `pNew = sqlite3_malloc64(sizeof(*pNew))` (carray.c:462)
    keep.push(ch(32)?);
    // SQLITE_TRANSIENT: `pNew->aData = sqlite3_malloc64( sz>0 ? sz : 1 )` (carray.c:490), also
    // for no data (the test keeps SQLITE_TRANSIENT then)
    if transient_opt {
        let mut sz = n_data * match flags {
            0 => 4,
            1 | 2 => 8,
            _ => 16,
        };
        match &data {
            CarrayData::Text(t) if flags == 3 => sz += t.iter().flatten().map(|z| z.len() + 1).sum::<usize>(),
            CarrayData::Blob(t) if flags == 4 => sz += t.iter().flatten().map(Vec::len).sum::<usize>(),
            _ => {}
        }
        keep.push(ch(sz.max(1))?);
    }
    drop(tmp);
    let bind = CarrayBind {
        data: std::sync::Arc::new(std::sync::Mutex::new(data)),
        n_data: n_data as i32,
        flags,
        guards: std::sync::Arc::new(keep),
    };
    let ptr = sqliters_types::RuntimePointer::new("carray-bind", bind);
    match bind_pointer_to_stmt(host, &id, idx, ptr)? {
        Ok(()) => Ok(String::new()),
        Err(e) => Err(TclControl::Error(e.code.as_str().to_owned())),
    }
}

/// test1.c test_bind_value_from_select(): `sqlite3_bind_value_from_select STMT N SELECT`
/// binds column 0 of the first row of SELECT (prepared on the statement's connection) to
/// parameter N with sqlite3_bind_value(), whose result is not checked.
fn cmd_bind_value_from_select(host: &SharedHost, args: &[String]) -> TclResult<String> {
    let [id, n, sql] = args else {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_bind_value_from_select STMT N SELECT\"".to_owned(),
        ));
    };
    let owner = match host.borrow().lock_stmts().get(id.as_str()) {
        Some(StmtSlot::Present(rec)) => rec.owner_db_id,
        _ => return Err(TclControl::Error(format!("invalid statement handle: {id}"))),
    };
    let idx = parse_tcl_int(n.trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{n}\"")))?;
    let (conn, _) = checkout_db_conn(host, owner)?;
    let mut stmt2 = match conn.prepare(sql) {
        Ok(stmt) => stmt,
        Err(e) => {
            let msg = sqlite_err_text(&e);
            host.borrow_mut().set_db_error(owner, e.code as i32, e.extended_code, msg.clone());
            return Err(TclControl::Error(format!("error in SQL: {msg}")));
        }
    };
    let value = match stmt2.step() {
        Ok(StepResult::Row(row)) => row.into_values().into_iter().next(),
        Ok(StepResult::Done) => None,
        Err(e) => {
            // (sqlite3_finalize() reports the step's error)
            let msg = sqlite_err_text(&e);
            host.borrow_mut().set_db_error(owner, e.code as i32, e.extended_code, msg.clone());
            return Err(TclControl::Error(format!("error runnning SQL: {msg}")));
        }
    };
    drop(stmt2);
    if let Some(value) = value
        && idx > 0
        && let Some(StmtSlot::Present(rec)) = host.borrow().lock_stmts().get_mut(id.as_str())
    {
        let _ = rec.stmt.bind(idx as usize, value);
    }
    Ok(String::new())
}

/// test1.c test_bind_value_from_preupdate(): `sqlite3_bind_value_from_preupdate STMT N NEW|OLD
/// IDX` binds the value sqlite3_preupdate_new()/_old() hands out to parameter N
/// (sqlite3_bind_value()).
fn cmd_bind_value_from_preupdate(host: &SharedHost, args: &[String]) -> TclResult<String> {
    let [id, n, which, bidx] = args else {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_bind_value_from_preupdate STMT N NEW|OLD IDX\"".to_owned(),
        ));
    };
    if !matches!(host.borrow().lock_stmts().get(id.as_str()), Some(StmtSlot::Present(_))) {
        return Err(TclControl::Error(format!("invalid statement handle: {id}")));
    }
    let idx = parse_tcl_int(n.trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{n}\"")))?;
    let bidx = parse_tcl_int(bidx.trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{bidx}\"")))?;
    let r = CURRENT_PREUPDATE.with(|c| {
        c.borrow().as_ref().map(|p| match which.as_bytes().first() {
            Some(b'n') => p.new_value(bidx as i32),
            _ => p.old(bidx as i32),
        })
    });
    if !matches!(which.as_bytes().first(), Some(b'n' | b'o')) {
        return Err(TclControl::Error(format!("expected new or old, got: {which}")));
    }
    let value = match r {
        Some(Ok(v)) => v,
        _ => Value::Null,
    };
    if idx > 0
        && let Some(StmtSlot::Present(rec)) = host.borrow().lock_stmts().get_mut(id.as_str())
    {
        let _ = rec.stmt.bind(idx as usize, value);
    }
    Ok(String::new())
}

fn cmd_bind_param_count(host: &SharedHost, args: &[String]) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_bind_parameter_count STMT\"".to_string(),
        ));
    }
    let id = args[0].as_str();
    let h = host.borrow();
    let st = h.lock_stmts();
    let cnt = match st.get(id) {
        Some(StmtSlot::Present(rec)) => rec.stmt.parameter_count(),
        _ => 0,
    };
    Ok(cnt.to_string())
}

fn cmd_bind_param_name(host: &SharedHost, args: &[String]) -> TclResult<String> {
    if args.len() != 2 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_bind_parameter_name STMT i\"".to_string(),
        ));
    }
    let id = args[0].as_str();
    let idx = parse_tcl_int(args[1].trim()).unwrap_or(0);
    if idx <= 0 {
        return Ok(String::new());
    }
    let target = idx as usize;
    let h = host.borrow();
    let st = h.lock_stmts();
    let found = match st.get(id) {
        Some(StmtSlot::Present(rec)) => c_param_vlist(rec.stmt.sql())
            .into_iter()
            .find(|(_, v)| *v == target)
            .map(|(k, _)| k),
        _ => None,
    }
    .unwrap_or_default();
    Ok(found)
}

/// `pParse->pVList` as `sqlite3ExprAssignVarNumber()` builds it from the host parameters of
/// the statement, in order: `?` takes the next number and no name; `?NNN` is named "?NNN"
/// unless its number already has a name; `:AAA` / `@AAA` / `$AAA` reuse the number of the
/// same name or take the next one.
fn c_param_vlist(sql: &str) -> Vec<(String, usize)> {
    let end = sqliters_syntax::first_statement_end_offset(sql).min(sql.len());
    let Ok(tokens) = sqliters_syntax::tokenize(&sql[..end]) else {
        return Vec::new();
    };
    let mut n_var = 0usize;
    let mut list: Vec<(String, usize)> = Vec::new();
    for t in tokens.iter().filter(|t| t.kind == sqliters_syntax::TokenKind::Variable) {
        let z = t.text;
        if z == "?" {
            n_var += 1;
        } else if let Some(num) = z.strip_prefix('?') {
            let Ok(x) = num.parse::<usize>() else { continue };
            let add = if x > n_var {
                n_var = x;
                true
            } else {
                !list.iter().any(|(_, v)| *v == x)
            };
            if add {
                list.push((z.to_string(), x));
            }
        } else if !list.iter().any(|(k, _)| k == z) {
            n_var += 1;
            list.push((z.to_string(), n_var));
        }
    }
    list
}

fn cmd_bind_param_index(host: &SharedHost, args: &[String]) -> TclResult<String> {
    if args.len() != 2 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_bind_parameter_index STMT name\"".to_string(),
        ));
    }
    let id = args[0].as_str();
    let name = args[1].as_str();
    let h = host.borrow();
    let st = h.lock_stmts();
    let idx = match st.get(id) {
        Some(StmtSlot::Present(rec)) => c_param_vlist(rec.stmt.sql())
            .into_iter()
            .find(|(k, _)| k == name)
            .map_or(0, |(_, v)| v),
        _ => 0,
    };
    Ok(idx.to_string())
}

/// test1.c test_transfer_bind: `sqlite3_transfer_bindings FROM-STMT TO-STMT`.
fn cmd_transfer_bindings(host: &SharedHost, args: &[String]) -> TclResult<String> {
    let [from_id, to_id] = args else {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_transfer_bindings FROM-STMT TO-STMT\"".to_string(),
        ));
    };
    let h = host.borrow();
    let mut st = h.lock_stmts();
    let present = |st: &HashMap<String, StmtSlot>, id: &str| matches!(st.get(id), Some(StmtSlot::Present(_)));
    if !present(&st, from_id) || !present(&st, to_id) || from_id == to_id {
        return Err(TclControl::Error("bad statement handle".to_string()));
    }
    let Some(StmtSlot::Present(mut from)) = st.remove(from_id) else { unreachable!() };
    let rc = match st.get_mut(to_id) {
        Some(StmtSlot::Present(to)) => sqliters_core::Statement::transfer_bindings(&mut from.stmt, &mut to.stmt),
        _ => unreachable!(),
    };
    st.insert(from_id.clone(), StmtSlot::Present(from));
    Ok(rc.to_string())
}

fn cmd_clear_bindings(host: &SharedHost, args: &[String]) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_clear_bindings STMT\"".to_string(),
        ));
    }
    let id = args[0].as_str();
    if id.is_empty() {
        return Ok("SQLITE_MISUSE".to_string());
    }

    let mut rec = {
        let h = host.borrow();
        let mut st = h.lock_stmts();
        let Some(slot) = st.get_mut(id) else {
            return Ok("SQLITE_MISUSE".to_string());
        };
        let StmtSlot::Present(ref cur) = *slot else {
            return Ok("SQLITE_MISUSE".to_string());
        };
        let prev = std::mem::replace(
            slot,
            StmtSlot::CheckedOut {
                column_names: cur.column_names.clone(),
            },
        );
        let StmtSlot::Present(owned) = prev else {
            unreachable!()
        };
        owned
    };

    let owner_db_id = rec.owner_db_id;
    let res = rec.stmt.clear_bindings();
    let ret_name = match res {
        Ok(()) => {
            host.borrow_mut().clear_db_error(owner_db_id);
            "SQLITE_OK".to_string()
        }
        Err(e) => {
            let msg = sqlite_err_text(&e);
            let eff =
                host.borrow_mut()
                    .set_db_error(owner_db_id, e.code as i32, e.extended_code, msg);
            sqlite_err_name(eff).to_string()
        }
    };

    let h = host.borrow();
    let mut st = h.lock_stmts();
    if st.contains_key(id) {
        st.insert(id.to_string(), StmtSlot::Present(rec));
    }
    Ok(ret_name)
}

fn cmd_hexio_read(interp: &TclInterp, args: &[String]) -> TclResult<String> {
    if args.len() != 3 {
        return Err(TclControl::Error("wrong # args to hexio_read".to_string()));
    }
    let p = interp.resolve_path(&args[0]);
    let off = parse_tcl_int(&args[1]).unwrap_or(0).max(0) as u64;
    let len = parse_tcl_int(&args[2]).unwrap_or(0).max(0) as usize;
    let mut f = fs::File::open(p).map_err(|e| TclControl::Error(e.to_string()))?;
    let _ = f.seek(SeekFrom::Start(off));
    let mut buf = vec![0u8; len];
    let n = f.read(&mut buf).unwrap_or(0);
    let mut out = String::with_capacity(n * 2);
    for &b in &buf[..n] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02X}");
    }
    Ok(out)
}

/// test2.c fake_big_file N FILENAME: writes "Hello, World!\0" (14 bytes) at the N megabyte
/// point of FILENAME, which makes a sparse file of N MB.
fn cmd_fake_big_file(interp: &TclInterp, args: &[String]) -> TclResult<String> {
    use std::os::unix::fs::FileExt;
    if args.len() != 2 {
        return Err(TclControl::Error(
            "wrong # args: should be \"fake_big_file N-MEGABYTES FILE\"".to_string(),
        ));
    }
    let Some(n) = parse_tcl_int(&args[0]) else {
        return Err(TclControl::Error(format!("expected integer but got \"{}\"", args[0])));
    };
    let path = interp.resolve_path(&args[1]);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|_| TclControl::Error("open failed: SQLITE_CANTOPEN".to_string()))?;
    let offset = (n.max(0) as u64) * 1024 * 1024;
    file.write_all_at(b"Hello, World!\0", offset)
        .map_err(|_| TclControl::Error("write failed: SQLITE_IOERR_WRITE".to_string()))?;
    Ok(String::new())
}

fn cmd_hexio_write(interp: &TclInterp, args: &[String]) -> TclResult<String> {
    if args.len() != 3 {
        return Err(TclControl::Error("wrong # args to hexio_write".to_string()));
    }
    let p = interp.resolve_path(&args[0]);
    let off = parse_tcl_int(&args[1]).unwrap_or(0).max(0) as u64;
    let hex: String = args[2].chars().filter(|c| c.is_ascii_hexdigit()).collect();
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    let mut i = 0;
    while i + 1 < hex.len() {
        if let Ok(b) = u8::from_str_radix(&hex[i..i + 2], 16) {
            bytes.push(b);
        }
        i += 2;
    }
    let mut f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(p)
        .map_err(|e| TclControl::Error(e.to_string()))?;
    f.seek(SeekFrom::Start(off))
        .map_err(|e| TclControl::Error(e.to_string()))?;
    f.write_all(&bytes)
        .map_err(|e| TclControl::Error(e.to_string()))?;
    Ok(bytes.len().to_string())
}

/// Implements `decode_hexdb HEXDB` (`sqlite/src/test1.c:9085-9149`), returning a 1-char-per-byte
/// Latin-1 string matching `cmd_binary`.
fn cmd_decode_hexdb(args: &[String]) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(
            "wrong # args: should be \"decode_hexdb HEXDB\"".to_string(),
        ));
    }
    let mut buf: Option<Vec<u8>> = None;
    let mut i_offset: i64 = 0;

    for raw_line in args[0].lines() {
        let line = raw_line.trim_start_matches([' ', '\t']);
        let Some(rest) = line.strip_prefix('|') else {
            continue;
        };
        if buf.is_none() {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() >= 4
                && parts[0] == "size"
                && parts[2] == "pagesize"
                && let (Ok(n_raw), Ok(pgsz)) = (parts[1].parse::<i64>(), parts[3].parse::<i64>())
            {
                if !(512..=65536).contains(&pgsz) || (pgsz & (pgsz - 1)) != 0 {
                    return Err(TclControl::Error("bad 'pagesize' field".to_string()));
                }
                let n = (n_raw + pgsz - 1) & !(pgsz - 1);
                if n < 512 {
                    return Err(TclControl::Error("bad 'size' field".to_string()));
                }
                buf = Some(vec![0u8; n as usize]);
            }
            continue;
        }

        let a = buf.as_mut().expect("allocated above");
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.len() >= 4
            && parts[0] == "page"
            && parts[2] == "offset"
            && parts[1].parse::<i64>().is_ok()
            && let Ok(k) = parts[3].parse::<i64>()
        {
            i_offset = k;
            continue;
        }

        if let Some((before_colon, after_colon)) = rest.split_once(':')
            && let Ok(j) = before_colon.trim().parse::<i64>()
        {
            let mut hex_vals = [0u8; 16];
            let mut parsed_count = 0usize;
            for tok in after_colon.split_whitespace() {
                if parsed_count == 16 {
                    break;
                }
                let clean = tok.strip_prefix("0x").unwrap_or(tok);
                if let Ok(v) = u32::from_str_radix(clean, 16) {
                    hex_vals[parsed_count] = (v & 0xff) as u8;
                    parsed_count += 1;
                } else {
                    break;
                }
            }
            if parsed_count == 16 {
                let k = i_offset + j;
                if k >= 0 && (k as usize) + 16 <= a.len() {
                    let start = k as usize;
                    a[start..start + 16].copy_from_slice(&hex_vals);
                }
            }
        }
    }

    let bytes = buf.unwrap_or_default();
    Ok(bytes.into_iter().map(char::from).collect())
}

/// Implements `$db deserialize ?-maxsize N? ?-readonly BOOL? ?DATABASE? VALUE`
/// (`sqlite/src/tclsqlite.c:3187-3260`).
fn db_deserialize_cmd(
    host: &SharedHost,
    db_name: &str,
    db_id: DbId,
    args: &[String],
) -> TclResult<String> {
    if args.is_empty() {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{db_name} deserialize ?DATABASE? VALUE\""
        )));
    }
    let mut schema: Option<&str> = None;
    let mut readonly = false;
    let mut max_size: Option<i64> = None;
    let mut i = 0usize;
    while i + 1 < args.len() {
        let z = args[i].as_str();
        if z == "-maxsize" && i + 2 < args.len() {
            let mx = parse_tcl_int(args[i + 1].trim()).ok_or_else(|| {
                TclControl::Error(format!("expected integer but got \"{}\"", args[i + 1]))
            })?;
            max_size = Some(mx);
            i += 2;
            continue;
        }
        if z == "-readonly" && i + 2 < args.len() {
            readonly = parse_tcl_bool(&args[i + 1]).map_err(TclControl::Error)?;
            i += 2;
            continue;
        }
        if schema.is_none() && i + 2 == args.len() && !z.starts_with('-') {
            schema = Some(z);
            i += 1;
            continue;
        }
        return Err(TclControl::Error(format!("unknown option: {z}")));
    }


    let val_str = &args[args.len() - 1];
    let data: Vec<u8> = val_str.chars().map(|ch| (ch as u32 & 0xff) as u8).collect();
    let (conn, _) = checkout_db_conn(host, db_id)?;
    // (tclsqlite: SQLITE_FCNTL_SIZE_LIMIT only for a positive -maxsize)
    let res = conn.deserialize_schema(
        schema.filter(|s| !s.is_empty()).unwrap_or("main"),
        &data,
        readonly,
        max_size.filter(|m| *m > 0),
    );
    drop(conn);
    match res {
        Ok(()) => {
            host.borrow_mut().clear_db_error(db_id);
            Ok(String::new())
        }
        Err(e) => {
            let msg = sqlite_err_text(&e);
            host.borrow_mut()
                .set_db_error(db_id, e.code as i32, e.extended_code, msg);
            Err(TclControl::Error("unable to set MEMDB content".to_string()))
        }
    }
}

fn cmd_randstr(host: &SharedHost, args: &[String]) -> TclResult<String> {
    let min_len = args
        .first()
        .and_then(|s| parse_tcl_int(s))
        .unwrap_or(10)
        .max(0) as usize;
    let max_len = args
        .get(1)
        .and_then(|s| parse_tcl_int(s))
        .map(|m| m.max(min_len as i64) as usize)
        .unwrap_or(min_len);
    let mut h = host.borrow_mut();
    let len = if max_len > min_len {
        min_len + (h.next_rand() as usize % (max_len - min_len + 1))
    } else {
        min_len
    };
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut s = String::with_capacity(len);
    for _ in 0..len {
        let idx = (h.next_rand() as usize) % ALPHABET.len();
        s.push(ALPHABET[idx] as char);
    }
    Ok(s)
}

pub(crate) fn value_to_tcl_arg_str(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => format_tcl_double(*r),
        Value::Text(s) => s.clone(),
        Value::Blob(b) | Value::RawText(b) => b.iter().map(|&byte| byte as char).collect(),
    }
}

pub(crate) fn tcl_return_to_sqlite_value(res_str: &str, ret_type: &str, is_bytearray: bool) -> Value {
    // tclSqlFunc(): SQLITE_INTEGER falls through to SQLITE_FLOAT and then to text when the
    // value is not a wide integer / double (Tcl_GetWideIntFromObj, Tcl_GetDoubleFromObj)
    match ret_type {
        "integer" => parse_tcl_int(res_str.trim())
            .map(Value::Integer)
            .or_else(|| parse_tcl_float(res_str.trim()).map(Value::real))
            .unwrap_or_else(|| Value::Text(res_str.to_string())),
        "real" => parse_tcl_float(res_str.trim())
            .map(Value::real)
            .unwrap_or_else(|| Value::Text(res_str.to_string())),
        "text" => Value::Text(res_str.to_string()),
        "blob" => Value::Blob(res_str.chars().map(|c| (c as u32 & 0xff) as u8).collect()),
        _ => {
            if is_bytearray {
                Value::Blob(res_str.chars().map(|c| (c as u32 & 0xff) as u8).collect())
            } else {
                tcl_string_to_sqlite_value(res_str)
            }
        }
    }
}

fn parse_tcl_function_arity(value: &str) -> TclResult<i32> {
    let count = parse_tcl_int128(value.trim()).ok_or_else(|| {
        TclControl::Error(format!("expected integer but got \"{value}\""))
    })?;
    if !(i128::from(i32::MIN)..=i128::from(u32::MAX)).contains(&count) {
        return Err(TclControl::Error("integer value too large to represent".to_owned()));
    }
    Ok(count as i32)
}

struct ScopedScalarDb<'a> {
    host: SharedHost,
    db_id: DbId,
    sql: &'a mut dyn ScopedScalarSql,
}

impl ScopedTclCommand for ScopedScalarDb<'_> {
    fn accepts(&self, name: &str) -> bool {
        // (the statements a callback prepares and finalizes on the connection it runs on)
        matches!(name, "sqlite3_prepare" | "sqlite3_prepare_v2" | "sqlite3_finalize" | "sqlite3_step" | "sqlite3_reset" | "close" | "sqlite3_blob_close")
            || self.host.borrow().cmd_table.get(name) == Some(&HostCmdTarget::Db(self.db_id))
    }

    fn shadows_script_command(&self) -> bool { false }

    fn invoke(
        &mut self,
        interp: &mut TclInterp<'_>,
        name: &str,
        args: &[String],
        _bytearrays: &[bool],
    ) -> TclResult<String> {
        let denied = || TclControl::Error(
            "reentrant call into active Connection on the same thread".to_owned(),
        );
        match name {
            "sqlite3_prepare" | "sqlite3_prepare_v2" => {
                let mode = if name == "sqlite3_prepare" { PrepareMode::V1 } else { PrepareMode::V2 };
                let mine = args.first().is_some_and(|db| self.host.borrow().resolve_db_id(db) == Some(self.db_id));
                return cmd_prepare_flags(&self.host, interp, name, mode, args, None, mine.then_some(&mut *self.sql));
            }
            "sqlite3_finalize" | "sqlite3_step" | "sqlite3_reset" => {
                let mine = args.first().is_some_and(|id| {
                    matches!(self.host.borrow().lock_stmts().get(id.as_str()),
                        Some(StmtSlot::Present(rec)) if rec.owner_db_id == self.db_id)
                });
                return match name {
                    "sqlite3_finalize" => cmd_stmt_finalize(&self.host, interp, args, mine.then_some(&mut *self.sql)),
                    "sqlite3_step" => cmd_step(&self.host, interp, args, mine.then_some(&mut *self.sql)),
                    _ => cmd_stmt_reset(&self.host, interp, args, mine.then_some(&mut *self.sql)),
                };
            }
            _ => {}
        }
        // (the preupdate hook script reads the row through `$db preupdate count|depth|new|old`)
        if args.first().is_some_and(|m| m == "preupdate")
            && args.get(1).is_some_and(|s| matches!(s.as_str(), "count" | "depth" | "new" | "old"))
        {
            return dispatch_db_method(&self.host, interp, name, self.db_id, args);
        }
        if name == "sqlite3_blob_close"
            && let Some(handle) = args.first()
            && (API_BLOBS.with(|m| m.borrow().get(handle.as_str()).is_some_and(|(_, db)| *db == self.db_id))
                || self.host.borrow().incrblobs.get(handle.as_str()).is_some_and(|ch| ch.owner_db_id == self.db_id))
        {
            return cmd_test_blob(&self.host, interp, name, args, Some(&mut *self.sql));
        }
        if name == "close"
            && let Some(id) = args.first()
            && self.host.borrow().incrblobs.get(id.as_str()).is_some_and(|ch| ch.owner_db_id == self.db_id)
        {
            let _interp = enter_interp_scope(interp);
            return incrblob_close_in(&self.host, id, Some(&mut *self.sql));
        }
        if name == "sqlite3_blob_close" {
            return cmd_test_blob(&self.host, interp, name, args, None);
        }
        if name == "close" {
            // (any other channel closes as it does outside the callback)
            return interp.cmd_close(args);
        }
        if args.first().is_some_and(|m| m == "function") && args.len() >= 3 {
            return db_function_cmd(&self.host, name, self.db_id, &args[1..], Some(&mut *self.sql));
        }
        if args.first().is_some_and(|m| m == "collate") && args.len() == 3 {
            return db_collate_cmd(&self.host, name, self.db_id, &args[1..], Some(&mut *self.sql));
        }
        if args.first().is_some_and(|m| m == "incrblob") {
            return db_incrblob_cmd(&self.host, name, self.db_id, &args[1..], Some(&mut *self.sql));
        }
        if args.first().is_some_and(|m| matches!(m.as_str(), "authorizer" | "auth")) {
            return db_authorizer_cmd(&self.host, name, self.db_id, &args[1..], Some(&mut *self.sql));
        }
        if args.first().is_some_and(|m| m == "progress") && args.len() != 2 {
            return db_progress_cmd(&self.host, name, self.db_id, &args[1..], Some(&mut *self.sql));
        }
        let [method, sql] = args else {
            if let [method] = args
                && matches!(method.as_str(), "changes" | "total_changes" | "last_insert_rowid" | "errorcode" | "nullvalue" | "close")
            {
                return dispatch_db_method(&self.host, interp, name, self.db_id, args);
            }
            return Err(denied());
        };
        let flat = method == "eval";
        let exists = method == "exists";
        if !flat && !exists && !matches!(method.as_str(), "one" | "onecolumn") {
            return Err(denied());
        }
        let nullvalue = {
            let host = self.host.borrow();
            let Some(DbSlot::Present(db)) = host.dbs.get(&self.db_id) else {
                return Err(denied());
            };
            db.nullvalue.clone()
        };
        let _eval_guard = DbEvalScopeGuard::enter(&self.host, self.db_id);
        self.host.borrow_mut().clear_db_error(self.db_id);
        let mut rest = sql.as_str();
        let mut flat_out = Vec::new();
        while !rest.is_empty() {
            let statement = {
                let _interp_guard = enter_interp_scope(interp);
                let mut bind = |name: &str| {
                    with_active_interp(|interp| tcl_sql_parameter_value(interp, name)).flatten()
                };
                self.sql.execute_one(rest, !flat, &mut bind)
            };
            let (consumed, result) = statement.map_err(|error| {
                eval_statement_error(&self.host, self.db_id, &error)
            })?;
            if !flat && let Some(row) = result.rows.first() {
                let value = if exists {
                    TclScalar::from("1".to_owned())
                } else {
                    row.get(0).map_or_else(
                        || TclScalar::from(String::new()),
                        |value| value_to_tcl_scalar(value, &nullvalue),
                    )
                };
                // (dbEvalColumnValue: an INTEGER or REAL column is a wide-int or double object,
                // whose representation a function returning it passes on to SQL)
                if !exists && let Some(reps) = interp.numeric_reps.as_mut() {
                    match row.get(0) {
                        Some(sqliters_types::Value::Integer(_)) => { reps.insert(value.text.clone(), false); }
                        Some(sqliters_types::Value::Real(_)) => { reps.insert(value.text.clone(), true); }
                        _ => {}
                    }
                }
                interp.last_result_is_bytearray = value.bytearray;
                return Ok(value.text);
            }
            if flat {
                flat_out.extend(result.rows.iter().flat_map(|row| {
                    row.values().iter().map(|value| value_to_tcl_scalar(value, &nullvalue).text)
                }));
            }
            if consumed == 0 {
                break;
            }
            rest = &rest[consumed..];
        }
        Ok(if exists { "0".to_owned() } else { format_list(&flat_out) })
    }
}

fn eval_tcl_scalar(
    script: &str,
    db_id: DbId,
    sql: Option<&mut dyn ScopedScalarSql>,
    words: Option<(&[String], &[bool])>,
) -> Option<(TclResult<String>, bool)> {
    // (tclSqlFunc: Tcl_EvalObjEx(pCmd, TCL_EVAL_DIRECT) of the command's words, a BLOB
    // argument being a byte-array object)
    let run = |interp: &mut TclInterp<'_>| match words {
        Some((words, types)) => interp.dispatch_command_with_types(words, types),
        None => interp.eval(script),
    };
    let Some(sql) = sql else {
        return with_active_interp(|interp| {
            let saved_frame = interp.frame_idx_internal();
            interp.set_frame_idx_internal(0);
            interp.last_result_is_bytearray = false;
            let res = run(interp);
            let is_bytearray = interp.last_result_is_bytearray;
            interp.set_frame_idx_internal(saved_frame);
            (res, is_bytearray)
        });
    };
    with_active_interp(|interp| {
        let host = interp.host.clone()?;
        let saved_frame = interp.frame_idx_internal();
        interp.set_frame_idx_internal(0);
        interp.last_result_is_bytearray = false;
        let mut command = ScopedScalarDb { host, db_id, sql };
        let _bind = sqliters_core::LentBindGuard::enter();
        let result = interp.with_scoped_command(&mut command, run);
        let is_bytearray = interp.last_result_is_bytearray;
        interp.set_frame_idx_internal(saved_frame);
        Some((result, is_bytearray))
    }).flatten()
}

/// A lent connection (see [`sqliters_types::LentSql`]) as the SQL access of a Tcl callback.
struct LentAsScoped<'a>(&'a mut dyn sqliters_types::LentSql);

impl ScopedScalarSql for LentAsScoped<'_> {
    fn execute_one(
        &mut self,
        sql: &str,
        first_row_only: bool,
        binding: &mut dyn FnMut(&str) -> Option<sqliters_types::Value>,
    ) -> sqliters_types::Result<(usize, sqliters_core::QueryResult)> {
        let (consumed, column_names, rows) = self.0.execute_one(sql, first_row_only, binding)?;
        Ok((consumed, sqliters_core::QueryResult {
            column_names,
            rows: rows.into_iter().map(sqliters_core::Row::new).collect(),
        }))
    }

    fn prepare_stmt(&mut self, sql: &str, mode: PrepareMode, flags: u32) -> sqliters_types::Result<Statement> {
        let stmt = self.0.prepare_stmt(sql, mode == PrepareMode::V2, flags)?;
        stmt.downcast::<Statement>()
            .map(|s| *s)
            .map_err(|_| SqliteError::misuse("not a statement"))
    }

    fn finalize_stmt(&mut self, stmt: Statement) -> sqliters_types::Result<()> {
        self.0.finalize_stmt(Box::new(stmt))
    }

    fn step_stmt(&mut self, stmt: &mut Statement) -> sqliters_types::Result<sqliters_core::StepResult> {
        Ok(match self.0.step_stmt(stmt)? {
            Some(row) => sqliters_core::StepResult::Row(sqliters_core::Row::new(row)),
            None => sqliters_core::StepResult::Done,
        })
    }

    fn reset_stmt(&mut self, stmt: &mut Statement) -> sqliters_types::Result<()> {
        self.0.reset_stmt(stmt)
    }
}

/// Runs `script` in the global frame with `sql` (the connection `db_id` the prepare lends to a
/// virtual-table callback) as the connection of its `db` commands.
pub(crate) fn eval_global_lent(
    script: &str,
    db_id: DbId,
    sql: &mut dyn sqliters_types::LentSql,
) -> Option<(TclResult<String>, bool)> {
    eval_tcl_scalar(script, db_id, Some(&mut LentAsScoped(sql)), None)
}

/// Runs `script` in the global frame with `lent` as the connection of its `db` commands: the
/// one of the Tcl database command whose connection is the lent one (a VFS script names `db`
/// by itself, a virtual table knows it, see [`eval_global_lent`]). A connection no command
/// names runs the script without SQL access.
fn eval_global_lent_connection(
    script: &str,
    lent: &mut dyn sqliters_types::LentSql,
) -> Option<(TclResult<String>, bool)> {
    let connection = lent.connection_id();
    let db_id = with_active_interp(|interp| {
        let host = interp.host.clone()?;
        let host = host.borrow();
        host.dbs.iter().find_map(|(id, slot)| match slot {
            DbSlot::Present(handle) if handle.conn.connection_id() == connection => Some(*id),
            _ => None,
        })
    })
    .flatten();
    match db_id {
        Some(db_id) => eval_global_lent(script, db_id, lent),
        None => eval_global_in_active_interp(script),
    }
}

/// [`eval_tcl_scalar`] that also tracks which result strings have a numeric Tcl
/// representation (`TclInterp::numeric_reps`), starting from `reps`.
#[allow(clippy::type_complexity)]
fn eval_tcl_scalar_typed(
    script: &str,
    db_id: DbId,
    sql: Option<&mut dyn ScopedScalarSql>,
    reps: std::collections::HashMap<String, bool>,
    words: Option<(&[String], &[bool])>,
) -> Option<(TclResult<String>, bool, std::collections::HashMap<String, bool>, Rep)> {
    let saved = with_active_interp(|interp| Some(interp.numeric_reps.replace(reps))).flatten();
    let res = eval_tcl_scalar(script, db_id, sql, words);
    // (the object the script returned: tclSqlFunc looks at its typePtr)
    let result_rep = with_active_interp(|interp| interp.last_result_rep).unwrap_or_default();
    let reps = with_active_interp(|interp| {
        let mine = interp.numeric_reps.take();
        interp.numeric_reps = saved.clone().flatten();
        mine
    }).flatten().unwrap_or_default();
    res.map(|(r, b)| (r, b, reps, result_rep))
}

fn db_function_cmd(
    host: &SharedHost,
    db_name: &str,
    db_id: DbId,
    args: &[String],
    scope: Option<&mut dyn ScopedScalarSql>,
) -> TclResult<String> {
    let [func_name, options @ .., script_cmd] = args else {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{db_name} function NAME ?SWITCHES? SCRIPT\""
        )));
    };
    let mut n_arg: i32 = -1;
    let mut flags = FunctionFlags::default();
    let mut ret_type = "any".to_string();
    let mut i = 0usize;
    while let Some(option) = options.get(i) {
        let value = || {
            options.get(i + 1).ok_or_else(|| {
                TclControl::Error(format!("option requires an argument: {option}"))
            })
        };
        // (tclsqlite.c DB_FUNCTION: an option is any prefix of two or more characters, tried
        // in this order)
        let opt = option.as_str();
        let canonical = ["-argcount", "-deterministic", "-directonly", "-innocuous", "-returntype"]
            .into_iter()
            .find(|full| opt.len() > 1 && full.starts_with(opt))
            .unwrap_or(opt);
        match canonical {
            "-argcount" => {
                n_arg = parse_tcl_function_arity(value()?)?;
                if n_arg < 0 {
                    return Err(TclControl::Error(
                        "number of arguments must be non-negative".to_string(),
                    ));
                }
                i += 1;
            }
            "-deterministic" => flags |= FunctionFlags::DETERMINISTIC,
            "-directonly" => flags |= FunctionFlags::DIRECTONLY,
            "-innocuous" => flags |= FunctionFlags::INNOCUOUS,
            "-returntype" => {
                let value = value()?;
                // Tcl_GetIndexFromObj(azType, "type"): an exact name or a unique prefix
                let types = ["integer", "real", "text", "blob", "any"];
                let found: Vec<&str> = types.iter().copied().filter(|t| !value.is_empty() && t.starts_with(value.as_str())).collect();
                match (types.iter().find(|t| **t == value.as_str()), found.as_slice()) {
                    (Some(t), _) => ret_type = (*t).to_string(),
                    (None, [t]) => ret_type = (*t).to_string(),
                    (None, many) => {
                        let kind = if many.is_empty() { "bad" } else { "ambiguous" };
                        return Err(TclControl::Error(format!(
                            "{kind} type \"{value}\": must be integer, real, text, blob, or any"
                        )));
                    }
                }
                i += 1;
            }
            other => {
                return Err(TclControl::Error(format!(
                    "bad option \"{other}\": must be -argcount, -deterministic, -directonly, -innocuous, or -returntype"
                )));
            }
        }
        i += 1;
    }
    let cmd_words = parse_list(script_cmd).unwrap_or_else(|_| vec![script_cmd.clone()]);
    let script_text = script_cmd.clone();
    let callback: sqliters_core::execution_context::ScopedScalarCallback = std::sync::Arc::new(move |vals: &[RuntimeValue], sql: Option<&mut dyn ScopedScalarSql>| {
        let mut call_words = cmd_words.clone();
        let mut word_types = vec![false; call_words.len()];
        // (tclSqlFunc: an INTEGER / FLOAT argument is a Tcl wide-int / double object)
        let mut reps = std::collections::HashMap::new();
        for v in vals {
            word_types.push(matches!(v.value, Value::Blob(_)));
            // tclSqlFunc(): a NULL argument is the connection's nullvalue
            if v.value.is_null() {
                call_words.push(db_nullvalue(db_id));
            } else {
                let text = value_to_tcl_arg_str(&v.value);
                match &v.value {
                    Value::Integer(_) => { reps.insert(text.clone(), false); }
                    Value::Real(_) => { reps.insert(text.clone(), true); }
                    _ => {}
                }
                call_words.push(text);
            }
        }
        // tclSqlFunc: a script that is not safeToUseEvalObjv() ('$', '[' or ';') and gets no
        // argument is Tcl_EvalObjEx()'d as the script string itself, with substitutions
        let unsafe_script = script_text.contains(['$', '[', ';']);
        let call_line = if vals.is_empty() && unsafe_script {
            script_text.clone()
        } else {
            format_list(&call_words)
        };
        let words = word_types.contains(&true).then_some((call_words.as_slice(), word_types.as_slice()));
        let Some((eval_res, is_bytearray, reps, result_rep)) = eval_tcl_scalar_typed(&call_line, db_id, sql, reps, words) else {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "no active Tcl interpreter for SQL function",
            ));
        };
        // (a shimmered literal shares its integer representation only when the result is
        // that literal object; a result that is the literal object itself has only the
        // literal's representation, whatever other objects with the same text have)
        let (literal_result, shimmered): (Option<String>, std::collections::HashSet<String>) =
            with_active_interp(|i| {
                let shimmered = i.result_literal
                    .as_ref()
                    .filter(|lit| i.shimmered_literals.contains(*lit))
                    .map(|lit| std::iter::once(lit.clone()).collect())
                    .unwrap_or_default();
                (i.result_literal.clone(), shimmered)
            })
            .unwrap_or_default();
        let typed = |s: &str| -> Value {
            if ret_type == "any" && !is_bytearray {
                if literal_result.as_deref() == Some(s) {
                    return if shimmered.contains(s) {
                        tcl_return_to_sqlite_value(s, "integer", false)
                    } else {
                        Value::Text(s.to_owned())
                    };
                }
                // (a string without a numeric representation is TEXT)
                return match reps.get(s) {
                    Some(false) => tcl_return_to_sqlite_value(s, "integer", false),
                    Some(true) => tcl_return_to_sqlite_value(s, "real", false),
                    None if shimmered.contains(s) => tcl_return_to_sqlite_value(s, "integer", false),
                    // (tclsqlite.c:1108-1127: the result object's typePtr is int/wideInt/double)
                    None if matches!(result_rep, Rep::Int | Rep::Infer) && parse_tcl_int(s.trim()).is_some() => {
                        tcl_return_to_sqlite_value(s, "integer", false)
                    }
                    None if result_rep == Rep::Double => tcl_return_to_sqlite_value(s, "real", false),
                    None => Value::Text(s.to_owned()),
                };
            }
            tcl_return_to_sqlite_value(s, &ret_type, is_bytearray)
        };
        match eval_res {
            Ok(s) => Ok(RuntimeValue::plain(typed(&s))),
            Err(TclControl::Return { code, value }) if code == 0 || code == 2 => {
                Ok(RuntimeValue::plain(typed(&value)))
            }
            // TCL_BREAK (`return -code break` included): the result is NULL
            Err(TclControl::Break | TclControl::Return { code: 3, .. }) => Ok(RuntimeValue::null()),
            Err(ctrl) => Err(SqliteError::new(ErrorCode::Error, ctrl.err_msg())),
        }
    });
    let registered = match scope {
        Some(scope) => scope.set_hook(sqliters_core::LentHook::ScalarFunction {
            name: func_name.clone(), num_args: n_arg, flags, callback,
        }),
        None => {
            let (conn, _) = checkout_db_conn(host, db_id)?;
            conn.register_scoped_scalar_function(func_name, n_arg, flags, move |vals, sql| callback(vals, sql))
        }
    };
    registered
    .map_err(|error| {
        let message = if error.code == ErrorCode::Misuse {
            // sqlite3CreateFunc leaves the connection error unchanged on invalid arguments.
            host.borrow().db_error_message(db_id).to_owned()
        } else {
            sqlite_err_text(&error)
        };
        TclControl::Error(message)
    })?;
    Ok(String::new())
}

fn db_collate_cmd(
    host: &SharedHost,
    db_name: &str,
    db_id: DbId,
    args: &[String],
    scope: Option<&mut dyn ScopedScalarSql>,
) -> TclResult<String> {
    if args.len() != 2 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{db_name} collate NAME SCRIPT\""
        )));
    }
    let col_name = &args[0];
    let proc_name = args[1].clone();
    // (tclsqlite.c DB_COLLATE: the collation is created with the script, even an empty one)
    match scope {
        Some(scope) => register_tcl_collation_with(db_id, col_name, &proc_name, None, |name, cmp, destroy| {
            scope.set_hook(sqliters_core::LentHook::Collation { name: name.to_owned(), cmp, destroy })
        }),
        None => {
            let (conn, _) = checkout_db_conn(host, db_id)?;
            register_tcl_collation(db_id, &conn, col_name, &proc_name, None)
        }
    }
}

fn register_tcl_collation(
    db_id: DbId,
    conn: &Connection,
    col_name: &str,
    proc_name: &str,
    destructor: Option<&str>,
) -> TclResult<String> {
    register_tcl_collation_with(db_id, col_name, proc_name, destructor, |name, cmp, destroy| {
        conn.register_scoped_collation_v2(name, cmp, destroy)
    })
}

fn register_tcl_collation_with(
    db_id: DbId,
    col_name: &str,
    proc_name: &str,
    destructor: Option<&str>,
    register: impl FnOnce(
        &str,
        sqliters_core::execution_context::ScopedCollationCallback,
        Option<std::sync::Arc<sqliters_core::execution_context::CollationDestroy>>,
    ) -> Result<(), SqliteError>,
) -> TclResult<String> {
    let cmd_words = parse_list(proc_name).unwrap_or_else(|_| vec![proc_name.to_owned()]);
    // test1.c sqlite3_create_collation_v2: xDel evaluates the DEL-PROC script; the connection
    // runs it when the function is replaced or deleted, or when it closes (it stays with the
    // caller if the registration fails)
    let destructor = destructor.filter(|script| !script.is_empty()).map(|script| {
        let script = script.to_owned();
        sqliters_core::execution_context::CollationDestroy::new(move || {
            let _ = eval_global_in_active_interp(&script);
        })
    });
    // (tclsqlite.c tclSqlCollate: the script runs with the connection the comparison is made
    // on, so it can run SQL, as C's xCmp can under the recursive db->mutex)
    register(col_name, std::sync::Arc::new(move |sql: Option<&mut dyn ScopedScalarSql>, lhs: &str, rhs: &str| {
        let mut call_words = cmd_words.clone();
        call_words.push(lhs.to_string());
        call_words.push(rhs.to_string());
        let call_line = format_list(&call_words);
        let evaluated = match sql {
            Some(sql) => eval_tcl_scalar(&call_line, db_id, Some(sql), None).map(|(r, _)| r),
            None => eval_global_in_active_interp(&call_line).map(|(r, _)| r),
        };
        let Some(eval_res) = evaluated else {
            return Ok(lhs.cmp(rhs));
        };
        match eval_res {
            Ok(s) => {
                let n = parse_tcl_int(s.trim()).ok_or_else(|| {
                    SqliteError::new(
                        ErrorCode::Error,
                        format!("expected integer but got \"{s}\""),
                    )
                })?;
                Ok(if n < 0 {
                    std::cmp::Ordering::Less
                } else if n > 0 {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Equal
                })
            }
            Err(ctrl) => Err(SqliteError::new(ErrorCode::Error, ctrl.err_msg())),
        }
    }), destructor)
    .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    Ok(String::new())
}

fn db_busy_cmd(
    host: &SharedHost,
    db_name: &str,
    db_id: DbId,
    args: &[String],
) -> TclResult<String> {
    if args.len() > 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{db_name} busy ?CALLBACK?\""
        )));
    }
    let (conn, cb_meta) = {
        let h = host.borrow();
        let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
            return Err(TclControl::Error(format!("unknown db {db_name}")));
        };
        (Arc::clone(&db.conn), Rc::clone(&db.cb_meta))
    };
    let Some(proc_arg) = args.first() else {
        return Ok(cb_meta.borrow().busy.clone());
    };
    if proc_arg.is_empty() {
        cb_meta.borrow_mut().busy.clear();
        conn.busy_handler(None)
            .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    } else {
        cb_meta.borrow_mut().busy = proc_arg.clone();
        let proc_str = proc_arg.clone();
        conn.busy_handler(Some(Box::new(move |n_tries| {
            let script = format!("{proc_str} {n_tries}");
            let Some((eval_res, _)) = eval_global_in_active_interp(&script) else {
                return false;
            };
            match eval_res {
                Ok(s) => {
                    let val = parse_tcl_int(s.trim()).unwrap_or(0);
                    val == 0
                }
                Err(_) => false,
            }
        })))
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    }
    Ok(String::new())
}

fn db_progress_cmd(
    host: &SharedHost,
    db_name: &str,
    db_id: DbId,
    args: &[String],
    mut scope: Option<&mut dyn ScopedScalarSql>,
) -> TclResult<String> {
    // tclsqlite.c DB_PROGRESS: "db progress" (objc==2) or "db progress N CALLBACK" (objc==4)
    if args.len() == 1 || args.len() > 2 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{db_name} progress N CALLBACK\""
        )));
    }
    let (conn, cb_meta) = {
        let h = host.borrow();
        let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
            return Err(TclControl::Error(format!("unknown db {db_name}")));
        };
        (Arc::clone(&db.conn), Rc::clone(&db.cb_meta))
    };
    if args.is_empty() {
        // (returns the callback, then "sqlite3_progress_handler(pDb->db, 0, 0, 0)")
        let cur = cb_meta.borrow().progress.clone();
        match scope.as_mut() {
            Some(scope) => scope.set_hook(sqliters_core::LentHook::Progress(0, None)),
            None => conn.progress_handler(0, None),
        }
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
        return Ok(cur);
    }
    let n_ops = parse_tcl_int(args[0].trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[0])))?
        as i32;
    let proc_str = args[1].clone();
    if proc_str.is_empty() || n_ops <= 0 {
        cb_meta.borrow_mut().progress.clear();
        match scope.as_mut() {
            Some(scope) => scope.set_hook(sqliters_core::LentHook::Progress(0, None)),
            None => conn.progress_handler(0, None),
        }
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    } else {
        cb_meta.borrow_mut().progress = proc_str.clone();
        let callback: std::sync::Arc<dyn Fn(&mut dyn ScopedScalarSql) -> bool + Send + Sync> = std::sync::Arc::new(move |sql: &mut dyn ScopedScalarSql| {
                let Some((eval_res, _)) = eval_tcl_scalar(&proc_str, db_id, Some(sql), None) else {
                    return false;
                };
                match eval_res {
                    Ok(s) => parse_tcl_int(s.trim()).unwrap_or(0) != 0,
                    Err(_) => true,
                }
            });
        match scope.as_mut() {
            Some(scope) => scope.set_hook(sqliters_core::LentHook::Progress(n_ops, Some(callback))),
            None => conn.progress_handler_scoped(n_ops, Some(callback)),
        }
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    }
    Ok(String::new())
}

fn db_authorizer_cmd(
    host: &SharedHost,
    db_name: &str,
    db_id: DbId,
    args: &[String],
    mut scope: Option<&mut dyn ScopedScalarSql>,
) -> TclResult<String> {
    if args.len() > 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{db_name} authorizer ?CALLBACK?\""
        )));
    }
    let (conn, cb_meta) = {
        let h = host.borrow();
        let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
            return Err(TclControl::Error(format!("unknown db {db_name}")));
        };
        (Arc::clone(&db.conn), Rc::clone(&db.cb_meta))
    };
    let Some(proc_arg) = args.first() else {
        return Ok(cb_meta.borrow().auth.clone());
    };
    if proc_arg.is_empty() {
        cb_meta.borrow_mut().auth.clear();
        match scope.as_mut() {
            Some(scope) => scope.set_hook(sqliters_core::LentHook::Authorizer(None)),
            None => conn.clear_authorizer(),
        }
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    } else {
        cb_meta.borrow_mut().auth = proc_arg.clone();
        let proc_str = proc_arg.clone();
        // (tclsqlite.c auth_callback: the script runs on the connection the prepare lends)
        let callback: sqliters_core::ScopedAuthorizerCallback = std::sync::Arc::new(
            move |sql: &mut dyn ScopedScalarSql, action: sqliters_core::AuthorizerAction, a1: Option<&str>, a2: Option<&str>, a3: Option<&str>, a4: Option<&str>| {
                let code_str = action.as_tcl_str();
                let mut words = parse_list(&proc_str).unwrap_or_else(|_| vec![proc_str.clone()]);
                words.push(code_str.to_string());
                words.push(a1.unwrap_or("").to_string());
                words.push(a2.unwrap_or("").to_string());
                words.push(a3.unwrap_or("").to_string());
                words.push(a4.unwrap_or("").to_string());
                let call_line = format_list(&words);
                let Some((eval_res, _)) = eval_tcl_scalar(&call_line, db_id, Some(sql), None) else {
                    return AuthorizerResult::Ok;
                };
                let ret = match eval_res {
                    Ok(s) => s,
                    Err(TclControl::Return { code, value }) if code == 0 || code == 2 => value,
                    Err(_) => return AuthorizerResult::Deny,
                };
                match ret.trim() {
                    "SQLITE_OK" | "0" | "" => AuthorizerResult::Ok,
                    "SQLITE_DENY" | "1" => AuthorizerResult::Deny,
                    "SQLITE_IGNORE" | "2" => AuthorizerResult::Ignore,
                    _ => panic!("authorizer malfunction"),
                }
            },
        );
        match scope.as_mut() {
            Some(scope) => scope.set_hook(sqliters_core::LentHook::Authorizer(Some(callback))),
            None => conn.set_authorizer_scoped(Some(callback)),
        }
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    }
    Ok(String::new())
}

fn db_update_hook_cmd(
    host: &SharedHost,
    db_name: &str,
    db_id: DbId,
    args: &[String],
) -> TclResult<String> {
    if args.len() > 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{db_name} update_hook ?CALLBACK?\""
        )));
    }
    let (conn, cb_meta) = {
        let h = host.borrow();
        let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
            return Err(TclControl::Error(format!("unknown db {db_name}")));
        };
        (Arc::clone(&db.conn), Rc::clone(&db.cb_meta))
    };
    let prev = cb_meta.borrow().update_hook.clone();
    let Some(proc_arg) = args.first() else {
        return Ok(prev);
    };
    if proc_arg.is_empty() {
        cb_meta.borrow_mut().update_hook.clear();
        conn.update_hook(None)
            .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    } else {
        cb_meta.borrow_mut().update_hook = proc_arg.clone();
        let proc_str = proc_arg.clone();
        conn.update_hook_scoped(Some(std::sync::Arc::new(move |sql: &mut dyn ScopedScalarSql, op, db_schema: &str, tbl: &str, rowid| {
            let op_str = match op {
                RowMutationOp::Insert => "INSERT",
                RowMutationOp::Delete => "DELETE",
                RowMutationOp::Update => "UPDATE",
            };
            let mut words = parse_list(&proc_str).unwrap_or_else(|_| vec![proc_str.clone()]);
            words.push(op_str.to_string());
            words.push(db_schema.to_string());
            words.push(tbl.to_string());
            words.push(rowid.to_string());
            let call_line = format_list(&words);
            let _ = eval_tcl_scalar(&call_line, db_id, Some(sql), None);
        })))
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    }
    Ok(prev)
}

thread_local! {
    /// `db->pPreUpdate`: the context of the pre-update callback being run (tclsqlite.c
    /// `preupdate old|new|count|depth` call `sqlite3_preupdate_*()` on it).
    static CURRENT_PREUPDATE: RefCell<Option<sqliters_types::PreUpdate>> = const { RefCell::new(None) };
}

/// tclsqlite.c `$db preupdate hook|count|depth|new|old`
fn db_preupdate_cmd(host: &SharedHost, db_name: &str, db_id: DbId, args: &[String]) -> TclResult<String> {
    use sqliters_types::preupdate::{PREUPDATE_DELETE, PREUPDATE_INSERT};
    let Some(sub) = args.first() else {
        return Err(TclControl::Error(format!("wrong # args: should be \"{db_name} preupdate SUB-COMMAND ?ARGS?\"")));
    };
    let wrong = |m: &str| TclControl::Error(format!("wrong # args: should be \"{m}\""));
    match sub.as_str() {
        "count" => Ok(CURRENT_PREUPDATE.with(|c| c.borrow().as_ref().map_or(0, |p| p.count())).to_string()),
        "depth" => {
            if args.len() != 1 {
                return Err(wrong(&format!("{db_name} preupdate depth")));
            }
            Ok(CURRENT_PREUPDATE.with(|c| c.borrow().as_ref().map_or(0, |p| p.depth())).to_string())
        }
        "hook" => {
            if args.len() > 2 {
                return Err(wrong(&format!("{db_name} preupdate hook ?SCRIPT?")));
            }
            let (conn, cb_meta) = {
                let h = host.borrow();
                let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
                    return Err(TclControl::Error(format!("unknown db {db_name}")));
                };
                (Arc::clone(&db.conn), Rc::clone(&db.cb_meta))
            };
            let prev = cb_meta.borrow().preupdate_hook.clone();
            let Some(proc_arg) = args.get(1) else {
                return Ok(prev);
            };
            if proc_arg.is_empty() {
                cb_meta.borrow_mut().preupdate_hook.clear();
                conn.preupdate_hook(None).map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
            } else {
                cb_meta.borrow_mut().preupdate_hook = proc_arg.clone();
                let proc_str = proc_arg.clone();
                conn.preupdate_hook_scoped(Some(std::sync::Arc::new(move |sql: &mut dyn ScopedScalarSql, pu: &sqliters_types::PreUpdate, op, db_schema: &str, tbl: &str, key1, key2| {
                    // DbPreUpdateHandler: azStr[(op-1)/9] = {"DELETE", "INSERT", "UPDATE"}
                    let op_str = match op {
                        PREUPDATE_DELETE => "DELETE",
                        PREUPDATE_INSERT => "INSERT",
                        _ => "UPDATE",
                    };
                    let mut words = parse_list(&proc_str).unwrap_or_else(|_| vec![proc_str.clone()]);
                    words.push(op_str.to_string());
                    words.push(db_schema.to_string());
                    words.push(tbl.to_string());
                    words.push(key1.to_string());
                    words.push(key2.to_string());
                    let call_line = format_list(&words);
                    let prev = CURRENT_PREUPDATE.with(|c| c.borrow_mut().replace(pu.clone()));
                    let _ = eval_tcl_scalar(&call_line, db_id, Some(sql), None);
                    CURRENT_PREUPDATE.with(|c| *c.borrow_mut() = prev);
                })))
                .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
            }
            Ok(prev)
        }
        "new" | "old" => {
            if args.len() != 2 {
                return Err(wrong(&format!("{db_name} preupdate {} INDEX", sub)));
            }
            let Ok(idx) = args[1].trim().parse::<i32>() else {
                return Err(TclControl::Error(format!("expected integer but got \"{}\"", args[1])));
            };
            let r = CURRENT_PREUPDATE.with(|c| match c.borrow().as_ref() {
                None => Err(sqliters_types::SqliteError::new(
                    sqliters_types::ErrorCode::Misuse,
                    "bad parameter or other API misuse",
                )),
                Some(p) if sub == "old" => p.old(idx),
                Some(p) => p.new_value(idx),
            });
            match r {
                Ok(v) => Ok(value_to_tcl_str(&v, "")),
                Err(e) => Err(TclControl::Error(e.message)),
            }
        }
        _ => Err(TclControl::Error(format!(
            "bad sub-command \"{sub}\": must be count, depth, hook, new, or old"
        ))),
    }
}

fn db_commit_hook_cmd(
    host: &SharedHost,
    db_name: &str,
    db_id: DbId,
    args: &[String],
) -> TclResult<String> {
    if args.len() > 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{db_name} commit_hook ?CALLBACK?\""
        )));
    }
    let (conn, cb_meta) = {
        let h = host.borrow();
        let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
            return Err(TclControl::Error(format!("unknown db {db_name}")));
        };
        (Arc::clone(&db.conn), Rc::clone(&db.cb_meta))
    };
    let prev = cb_meta.borrow().commit_hook.clone();
    let Some(proc_arg) = args.first() else {
        return Ok(prev);
    };
    if proc_arg.is_empty() {
        cb_meta.borrow_mut().commit_hook.clear();
        conn.commit_hook(None)
            .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    } else {
        cb_meta.borrow_mut().commit_hook = proc_arg.clone();
        let proc_str = proc_arg.clone();
        conn.commit_hook_scoped(Some(std::sync::Arc::new(move |sql: &mut dyn ScopedScalarSql| {
            let Some((eval_res, _)) = eval_tcl_scalar(&proc_str, db_id, Some(sql), None) else {
                return false;
            };
            match eval_res {
                Ok(s) => parse_tcl_int(s.trim()).unwrap_or(0) != 0,
                Err(_) => true,
            }
        })))
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    }
    Ok(prev)
}

fn db_rollback_hook_cmd(
    host: &SharedHost,
    db_name: &str,
    db_id: DbId,
    args: &[String],
) -> TclResult<String> {
    if args.len() > 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{db_name} rollback_hook ?CALLBACK?\""
        )));
    }
    let (conn, cb_meta) = {
        let h = host.borrow();
        let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
            return Err(TclControl::Error(format!("unknown db {db_name}")));
        };
        (Arc::clone(&db.conn), Rc::clone(&db.cb_meta))
    };
    let prev = cb_meta.borrow().rollback_hook.clone();
    let Some(proc_arg) = args.first() else {
        return Ok(prev);
    };
    if proc_arg.is_empty() {
        cb_meta.borrow_mut().rollback_hook.clear();
        conn.rollback_hook(None)
            .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    } else {
        cb_meta.borrow_mut().rollback_hook = proc_arg.clone();
        let proc_str = proc_arg.clone();
        conn.rollback_hook_scoped(Some(std::sync::Arc::new(move |sql: &mut dyn ScopedScalarSql| {
            let _ = eval_tcl_scalar(&proc_str, db_id, Some(sql), None);
        })))
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    }
    Ok(prev)
}

fn db_trace_cmd(
    host: &SharedHost,
    db_name: &str,
    db_id: DbId,
    args: &[String],
) -> TclResult<String> {
    if args.len() > 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{db_name} trace ?CALLBACK?\""
        )));
    }
    let (conn, cb_meta) = {
        let h = host.borrow();
        let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
            return Err(TclControl::Error(format!("unknown db {db_name}")));
        };
        (Arc::clone(&db.conn), Rc::clone(&db.cb_meta))
    };
    let prev = cb_meta.borrow().trace.clone();
    let Some(proc_arg) = args.first() else {
        return Ok(prev);
    };
    if proc_arg.is_empty() {
        cb_meta.borrow_mut().trace.clear();
        conn.trace_hook(None)
            .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    } else {
        cb_meta.borrow_mut().trace = proc_arg.clone();
        let proc_str = proc_arg.clone();
        // (DB_TRACE installs sqlite3_trace: the callback gets the expanded statement text)
        conn.trace_hook_scoped(true, Some(std::sync::Arc::new(move |scope: &mut dyn ScopedScalarSql, sql: &str| {
            let mut words = parse_list(&proc_str).unwrap_or_else(|_| vec![proc_str.clone()]);
            words.push(sql.to_string());
            let call_line = format_list(&words);
            let _ = eval_tcl_scalar(&call_line, db_id, Some(scope), None);
        })))
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    }
    Ok(String::new())
}

fn db_trace_v2_cmd(
    host: &SharedHost,
    db_name: &str,
    db_id: DbId,
    args: &[String],
) -> TclResult<String> {
    if args.len() > 2 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{db_name} trace_v2 ?CALLBACK? ?MASK?\""
        )));
    }
    let (conn, cb_meta) = {
        let h = host.borrow();
        let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
            return Err(TclControl::Error(format!("unknown db {db_name}")));
        };
        (Arc::clone(&db.conn), Rc::clone(&db.cb_meta))
    };
    let prev = cb_meta.borrow().trace_v2.clone();
    let Some(proc_arg) = args.first() else {
        return Ok(prev);
    };
    // tclsqlite.c DB_TRACE_V2: MASK is a list of trace types (Tcl_GetIndexFromObj, unique
    // prefixes) or integers; without it, SQLITE_TRACE_STMT
    let mask: u32 = match args.get(1) {
        None => sqliters_core::TRACE_STMT,
        Some(list) => {
            const TYPES: [(&str, u32); 4] = [
                ("statement", sqliters_core::TRACE_STMT),
                ("profile", sqliters_core::TRACE_PROFILE),
                ("row", sqliters_core::TRACE_ROW),
                ("close", sqliters_core::TRACE_CLOSE),
            ];
            let mut m = 0u32;
            for word in parse_list(list).map_err(TclControl::Error)? {
                let exact = TYPES.iter().find(|(n, _)| *n == word);
                let prefixed: Vec<_> = TYPES.iter().filter(|(n, _)| !word.is_empty() && n.starts_with(word.as_str())).collect();
                if let Some(&(_, b)) = exact.or(if prefixed.len() == 1 { prefixed.first().copied() } else { None }) {
                    m |= b;
                } else if let Some(v) = parse_tcl_int(word.trim()) {
                    m |= v as u32;
                } else {
                    return Err(TclControl::Error(format!(
                        "bad trace type \"{word}\": must be statement, profile, row, or close"
                    )));
                }
            }
            m
        }
    };
    if proc_arg.is_empty() {
        cb_meta.borrow_mut().trace_v2.clear();
        conn.trace_v2(0, None)
            .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    } else {
        cb_meta.borrow_mut().trace_v2 = proc_arg.clone();
        let proc_str = proc_arg.clone();
        conn.trace_v2_scoped(
            mask,
            Some(std::sync::Arc::new(move |scope: &mut dyn ScopedScalarSql, ev: sqliters_core::TraceV2Event<'_>| {
                let mut words = parse_list(&proc_str).unwrap_or_else(|_| vec![proc_str.clone()]);
                match ev {
                    sqliters_core::TraceV2Event::Stmt { stmt, sql, .. } => {
                        words.push(stmt.to_string());
                        words.push(sql.to_string());
                    }
                    sqliters_core::TraceV2Event::Profile { stmt, nanos, .. } => {
                        words.push(stmt.to_string());
                        words.push(nanos.to_string());
                    }
                    sqliters_core::TraceV2Event::Row { stmt, .. } => words.push(stmt.to_string()),
                    sqliters_core::TraceV2Event::Close { db } => words.push(db.to_string()),
                }
                let _ = eval_tcl_scalar(&format_list(&words), db_id, Some(scope), None);
            })),
        )
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    }
    Ok(String::new())
}

fn db_wal_hook_cmd(
    host: &SharedHost,
    db_name: &str,
    db_id: DbId,
    args: &[String],
) -> TclResult<String> {
    if args.len() > 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{db_name} wal_hook ?SCRIPT?\""
        )));
    }
    let (conn, cb_meta) = {
        let h = host.borrow();
        let Some(DbSlot::Present(db)) = h.dbs.get(&db_id) else {
            return Err(TclControl::Error(format!("unknown db {db_name}")));
        };
        (Arc::clone(&db.conn), Rc::clone(&db.cb_meta))
    };
    let prev = cb_meta.borrow().wal_hook.clone();
    let Some(proc_arg) = args.first() else {
        return Ok(prev);
    };
    // tclsqlite.c DbWalHandler: sqlite3_wal_hook(db, DbWalHandler, pDb) with the script
    // evaluated as "$script $zDb $nEntry"; a result that is an integer is the return code
    // and a failing script reports through bgerror.
    if proc_arg.is_empty() {
        cb_meta.borrow_mut().wal_hook.clear();
        conn.wal_hook_scoped(None).map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    } else {
        cb_meta.borrow_mut().wal_hook = proc_arg.clone();
        let script = proc_arg.clone();
        conn.wal_hook_scoped(Some(std::sync::Arc::new(move |sql: &mut dyn ScopedScalarSql, schema: &str, frames: i32| {
            let mut words = parse_list(&script).unwrap_or_else(|_| vec![script.clone()]);
            words.extend([schema.to_owned(), frames.to_string()]);
            let Some((res, _)) = eval_tcl_scalar(&format_list(&words), db_id, Some(sql), None) else {
                return 0;
            };
            match res {
                Ok(text) => parse_tcl_int(text.trim()).map_or(0, |c| c as i32),
                Err(e) => {
                    let _ = eval_tcl_scalar(&format_list(&["bgerror".to_owned(), e.err_msg()]), db_id, None, None);
                    0
                }
            }
        })))
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    }
    Ok(prev)
}

fn step_in_interp(
    _host: &SharedHost,
    interp: &mut TclInterp,
    _db_id: DbId,
    stmt: &mut Statement,
    scope: Option<&mut dyn ScopedScalarSql>,
) -> sqliters_types::Result<StepResult> {
    // vdbe.c sqlite3_interrupt_count (Tcl_LinkVar sqlite_interrupt_count)
    let linked = interp
        .get_var("::sqlite_interrupt_count")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok());
    if let Some(n) = linked {
        sqliters_vdbe::functions::set_test_interrupt_count(n);
    }
    let result = {
        let _interp_guard = enter_interp_scope(interp);
        match scope {
            Some(scope) => scope.step_stmt(stmt),
            None => stmt.step(),
        }
    };
    if linked.is_some() {
        let n = sqliters_vdbe::functions::test_interrupt_count();
        let _ = interp.set_var("::sqlite_interrupt_count", n.to_string());
        sqliters_vdbe::functions::set_test_interrupt_count(0);
    }
    flush_like_count(interp);
    result
}

fn db_incrblob_cmd(
    host: &SharedHost,
    db_name: &str,
    db_id: DbId,
    args: &[String],
    scope: Option<&mut dyn ScopedScalarSql>,
) -> TclResult<String> {
    let mut readonly = false;
    let mut idx = 0usize;
    if args.first().map(String::as_str) == Some("-readonly") {
        readonly = true;
        idx += 1;
    }
    let rem = &args[idx..];
    if rem.len() != 3 && rem.len() != 4 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{db_name} incrblob ?-readonly? ?DB? TABLE COLUMN ROWID\""
        )));
    }
    let (schema, table, col, rowid_str) = if rem.len() == 4 {
        (
            rem[0].as_str(),
            rem[1].as_str(),
            rem[2].as_str(),
            rem[3].as_str(),
        )
    } else {
        ("main", rem[0].as_str(), rem[1].as_str(), rem[2].as_str())
    };
    let rowid = parse_tcl_int(rowid_str.trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{rowid_str}\"")))?;
    let opened = match scope {
        Some(scope) => scope.blob_open(schema, table, col, rowid, !readonly),
        None => {
            let (conn, _) = checkout_db_conn(host, db_id)?;
            conn.blob_open(schema, table, col, rowid, !readonly)
        }
    };
    let blob = match opened {
        Ok(b) => b,
        Err(e) => {
            let msg = sqlite_err_text(&e);
            host.borrow_mut()
                .set_db_error(db_id, e.code as i32, e.extended_code, msg.clone());
            return Err(TclControl::Error(msg));
        }
    };
    let mut h = host.borrow_mut();
    h.clear_db_error(db_id);
    let chan_id = format!("incrblob_{}", h.next_incrblob_id);
    h.next_incrblob_id += 1;
    h.incrblobs.insert(
        chan_id.clone(),
        TclIncrblobChannel {
            blob,
            owner_db_id: db_id,
            pos: 0,
            eof: false,
            rbuf: Vec::new(),
            wbuf: Vec::new(),
            wstart: 0,
            buffering: 0,
            writable: !readonly,
        },
    );
    Ok(chan_id)
}

fn db_backup_or_restore_cmd(
    host: &SharedHost,
    interp: &mut TclInterp,
    db_name: &str,
    db_id: DbId,
    is_restore: bool,
    args: &[String],
) -> TclResult<String> {
    if args.is_empty() || args.len() > 2 {
        let sub = if is_restore { "restore" } else { "backup" };
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{db_name} {sub} ?DATABASE? FILENAME\""
        )));
    }
    let (schema, filename) = if args.len() == 2 {
        (args[0].as_str(), args[1].as_str())
    } else {
        ("main", args[0].as_str())
    };
    let resolved_path = interp.resolve_path(filename);
    let (opts, vfs) = {
        let h = host.borrow();
        (h.open_options(), h.disk_vfs())
    };
    let sub = if is_restore { "restore" } else { "backup" };
    // tclsqlite.c DB_RESTORE / DB_BACKUP: sqlite3_open_v2(zFile, &pOther, SQLITE_OPEN_READONLY |
    // pDb->openFlags) / (SQLITE_OPEN_READWRITE|SQLITE_OPEN_CREATE|pDb->openFlags); a failure is
    // "cannot open source database: " / "cannot open target database: " + sqlite3_errmsg()
    let flags = if is_restore {
        OpenFlags::READONLY
    } else {
        OpenFlags::READWRITE | OpenFlags::CREATE
    };
    let file_conn =
        match Connection::open_with_vfs_and_options(vfs, Some(&resolved_path), flags, opts) {
            Ok(c) => c,
            Err(e) => {
                let which = if is_restore { "source" } else { "target" };
                return Err(TclControl::Error(format!(
                    "cannot open {which} database: {}",
                    e.code.as_str()
                )));
            }
        };
    let (db_conn, _) = checkout_db_conn(host, db_id)?;
    let init = if is_restore {
        Backup::init(&file_conn, "main", &db_conn, schema)
    } else {
        Backup::init(&db_conn, schema, &file_conn, "main")
    };
    let mut backup = match init {
        Ok(b) => b,
        Err(e) => {
            // "restore failed: " / "backup failed: " + sqlite3_errmsg(destination)
            drop(db_conn);
            let _ = file_conn.try_close();
            let msg = sqlite_err_text(&e);
            if is_restore {
                host.borrow_mut().set_db_error(db_id, e.code as i32, e.extended_code, msg.clone());
            }
            return Err(TclControl::Error(format!("{sub} failed: {msg}")));
        }
    };
    // restore: "while( (rc = sqlite3_backup_step(pBackup,100))==SQLITE_OK || rc==SQLITE_BUSY ){
    // if( rc==SQLITE_BUSY ){ if( nTimeout++ >= 3 ) break; sqlite3_sleep(100); } }"; backup:
    // "while( (rc = sqlite3_backup_step(pBackup,100))==SQLITE_OK ){}"
    let mut n_timeout = 0;
    let rc: Result<(), SqliteError> = loop {
        match backup.step(100) {
            Ok(sqliters_core::backup::BackupStepResult::More) => {}
            Ok(sqliters_core::backup::BackupStepResult::Done) => break Ok(()),
            Err(e) if is_restore && e.code == ErrorCode::Busy => {
                let timed_out = n_timeout >= 3;
                n_timeout += 1;
                if timed_out {
                    break Err(e);
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => break Err(e),
        }
    };
    let _ = backup.finish();
    drop(db_conn);
    let _ = file_conn.try_close();
    match rc {
        Ok(()) => {
            if is_restore {
                host.borrow_mut().clear_db_error(db_id);
            }
            Ok(String::new())
        }
        Err(e) => {
            // sqlite3_backup_finish: "sqlite3Error(p->pDestDb, rc)" - the message of the code
            if is_restore {
                host.borrow_mut()
                    .set_db_error(db_id, e.code as i32, e.extended_code, e.code.as_str().to_owned());
            }
            if is_restore && matches!(e.code, ErrorCode::Busy | ErrorCode::Locked) {
                return Err(TclControl::Error("restore failed: source database busy".to_owned()));
            }
            Err(TclControl::Error(format!("{sub} failed: {}", e.code.as_str())))
        }
    }
}

fn cmd_sqlite3_backup(
    host: &SharedHost,
    interp: &mut TclInterp,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 5 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} CMDNAME DESTHANDLE DESTNAME SRCHANDLE SRCNAME\""
        )));
    }
    let cmd_name = args[0].strip_prefix("::").unwrap_or(&args[0]).to_string();
    let dest_handle = &args[1];
    let dest_name = &args[2];
    let src_handle = &args[3];
    let src_name = &args[4];

    let (dest_db_id, dest_conn, src_conn) = {
        let h = host.borrow();
        let Some(d_id) = h.resolve_db_id(dest_handle) else {
            return Err(TclControl::Error(format!("not a database: {dest_handle}")));
        };
        let Some(s_id) = h.resolve_db_id(src_handle) else {
            return Err(TclControl::Error(format!("not a database: {src_handle}")));
        };
        let Some(DbSlot::Present(d_db)) = h.dbs.get(&d_id) else {
            return Err(TclControl::Error(format!("not a database: {dest_handle}")));
        };
        let Some(DbSlot::Present(s_db)) = h.dbs.get(&s_id) else {
            return Err(TclControl::Error(format!("not a database: {src_handle}")));
        };
        (d_id, Arc::clone(&d_db.conn), Arc::clone(&s_db.conn))
    };

    let init_res = {
        let _interp_guard = enter_interp_scope(interp);
        Backup::init(&src_conn, src_name, &dest_conn, dest_name)
    };
    let backup = match init_res {
        Ok(b) => {
            host.borrow_mut().clear_db_error(dest_db_id);
            b
        }
        Err(e) => {
            let msg = sqlite_err_text(&e);
            host.borrow_mut()
                .set_db_error(dest_db_id, e.code as i32, e.extended_code, msg);
            return Err(TclControl::Error(
                "sqlite3_backup_init() failed".to_string(),
            ));
        }
    };

    interp.remove_non_host_cmd(&cmd_name);
    delete_host_cmd_if_exists(host, interp, &cmd_name);

    let mut h = host.borrow_mut();
    let backup_id = h.next_backup_id;
    h.next_backup_id += 1;
    h.backups.insert(
        backup_id,
        TclBackupHandle {
            backup: Some(backup),
            dest_conn,
            src_conn,
            dest_db_id,
        },
    );
    h.cmd_table
        .insert(cmd_name.clone(), HostCmdTarget::Backup(backup_id));
    Ok(cmd_name)
}

fn dispatch_backup_method(
    host: &SharedHost,
    interp: &mut TclInterp,
    cmd_name: &str,
    backup_id: u64,
    args: &[String],
) -> TclResult<String> {
    if args.is_empty() {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{cmd_name} SUBCOMMAND ...\""
        )));
    }
    let sub = args[0].as_str();
    match sub {
        "step" => {
            if args.len() != 2 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{cmd_name} step NPAGE\""
                )));
            }
            let n_page = parse_tcl_int(args[1].trim()).ok_or_else(|| {
                TclControl::Error(format!("expected integer but got \"{}\"", args[1]))
            })? as i32;
            let mut bh = {
                let mut h = host.borrow_mut();
                let Some(bh) = h.backups.remove(&backup_id) else {
                    return Ok("SQLITE_MISUSE".to_string());
                };
                bh
            };
            let dest_db_id = bh.dest_db_id;
            let res = if let Some(ref mut b) = bh.backup {
                let _interp_guard = enter_interp_scope(interp);
                b.step(n_page)
            } else {
                Err(SqliteError::misuse("backup already finished"))
            };
            // test_backup.c backupTestCmd "step": the return code of sqlite3_backup_step() is
            // reported as is (errorName(rc), not masked by the destination's errMask) and the
            // destination handle's error state is not touched: only sqlite3_backup_finish()
            // does that (backup.c:641 "sqlite3Error(p->pDestDb, rc)").
            // The one error step records on the destination itself is findBtree's "unknown
            // database" (backup.c:104, sqlite3ErrorWithMsg(pErrorDb, ..)).
            if let Some(ref mut b) = bh.backup
                && let Some(e) = b.take_dest_error()
            {
                let msg = sqlite_err_text(&e);
                host.borrow_mut().set_db_error(dest_db_id, e.code as i32, e.extended_code, msg);
            }
            let ret_str = match res {
                Ok(BackupStepResult::Done) => "SQLITE_DONE".to_string(),
                Ok(BackupStepResult::More) => "SQLITE_OK".to_string(),
                Err(e) => sqlite_err_name(e.extended_code.max(e.code as i32)).to_string(),
            };
            let _ = (&bh.dest_conn, &bh.src_conn);
            host.borrow_mut().backups.insert(backup_id, bh);
            Ok(ret_str)
        }
        "finish" => {
            if args.len() != 1 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{cmd_name} finish\""
                )));
            }
            let removed = {
                let mut h = host.borrow_mut();
                if matches!(h.cmd_table.get(cmd_name), Some(&HostCmdTarget::Backup(id)) if id == backup_id)
                {
                    h.cmd_table.remove(cmd_name);
                }
                h.backups.remove(&backup_id)
            };
            let Some(mut bh) = removed else {
                return Ok("SQLITE_OK".to_string());
            };
            let dest_db_id = bh.dest_db_id;
            let res = if let Some(b) = bh.backup.take() {
                let _interp_guard = enter_interp_scope(interp);
                b.finish()
            } else {
                Ok(())
            };
            drop(bh);
            match res {
                Ok(()) => {
                    host.borrow_mut().clear_db_error(dest_db_id);
                    Ok("SQLITE_OK".to_string())
                }
                Err(e) => {
                    let msg = sqlite_err_text(&e);
                    // sqlite3_backup_finish returns p->rc as is (not masked by errMask)
                    host.borrow_mut().set_db_error(dest_db_id, e.code as i32, e.extended_code, msg);
                    Ok(sqlite_err_name(e.extended_code.max(e.code as i32)).to_string())
                }
            }
        }
        "remaining" => {
            if args.len() != 1 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{cmd_name} remaining\""
                )));
            }
            let h = host.borrow();
            let rem = h
                .backups
                .get(&backup_id)
                .and_then(|bh| bh.backup.as_ref())
                .map_or(0, Backup::remaining);
            Ok(rem.to_string())
        }
        "pagecount" => {
            if args.len() != 1 {
                return Err(TclControl::Error(format!(
                    "wrong # args: should be \"{cmd_name} pagecount\""
                )));
            }
            let h = host.borrow();
            let pc = h
                .backups
                .get(&backup_id)
                .and_then(|bh| bh.backup.as_ref())
                .map_or(0, Backup::pagecount);
            Ok(pc.to_string())
        }
        other => Err(TclControl::Error(format!(
            "bad option \"{other}\": must be finish, pagecount, remaining, or step"
        ))),
    }
}

struct TclWindowAcc {
    state: String,
    step_words: Vec<String>,
    final_words: Vec<String>,
    value_words: Vec<String>,
    inv_words: Vec<String>,
    has_window_hooks: bool,
}

impl WindowAggregateInstance for TclWindowAcc {
    fn step(&mut self, args: &[RuntimeValue]) -> Result<(), SqliteError> {
        if self.step_words.is_empty() || self.step_words[0].is_empty() {
            return Ok(());
        }
        let mut call = self.step_words.clone();
        call.push(self.state.clone());
        for v in args {
            call.push(value_to_tcl_arg_str(&v.value));
        }
        let line = format_list(&call);
        let Some((res, _)) = eval_global_in_active_interp(&line) else {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "no active Tcl interpreter",
            ));
        };
        match res {
            Ok(s) => {
                self.state = s;
                Ok(())
            }
            Err(ctrl) => Err(SqliteError::new(ErrorCode::Error, ctrl.err_msg())),
        }
    }

    fn value(&self) -> Result<RuntimeValue, SqliteError> {
        if !self.has_window_hooks || self.value_words.is_empty() || self.value_words[0].is_empty() {
            return Ok(RuntimeValue::plain(Value::Null));
        }
        let mut call = self.value_words.clone();
        call.push(self.state.clone());
        let line = format_list(&call);
        let Some((res, is_bytearray)) = eval_global_in_active_interp(&line) else {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "no active Tcl interpreter",
            ));
        };
        match res {
            Ok(s) => Ok(RuntimeValue::plain(tcl_return_to_sqlite_value(
                &s,
                "any",
                is_bytearray,
            ))),
            Err(ctrl) => Err(SqliteError::new(ErrorCode::Error, ctrl.err_msg())),
        }
    }

    fn inverse(&mut self, args: &[RuntimeValue]) -> Result<(), SqliteError> {
        if !self.has_window_hooks || self.inv_words.is_empty() || self.inv_words[0].is_empty() {
            return Ok(());
        }
        let mut call = self.inv_words.clone();
        call.push(self.state.clone());
        for v in args {
            call.push(value_to_tcl_arg_str(&v.value));
        }
        let line = format_list(&call);
        let Some((res, _)) = eval_global_in_active_interp(&line) else {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "no active Tcl interpreter",
            ));
        };
        match res {
            Ok(s) => {
                self.state = s;
                Ok(())
            }
            Err(ctrl) => Err(SqliteError::new(ErrorCode::Error, ctrl.err_msg())),
        }
    }

    fn finalize(&mut self) -> Result<RuntimeValue, SqliteError> {
        if self.final_words.is_empty() || self.final_words[0].is_empty() {
            return Ok(RuntimeValue::plain(Value::Null));
        }
        let mut call = self.final_words.clone();
        call.push(self.state.clone());
        let line = format_list(&call);
        let Some((res, is_bytearray)) = eval_global_in_active_interp(&line) else {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "no active Tcl interpreter",
            ));
        };
        self.state.clear();
        match res {
            Ok(s) => Ok(RuntimeValue::plain(tcl_return_to_sqlite_value(
                &s,
                "any",
                is_bytearray,
            ))),
            Err(ctrl) => Err(SqliteError::new(ErrorCode::Error, ctrl.err_msg())),
        }
    }
}

fn cmd_create_window_function(
    host: &SharedHost,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 4 && args.len() != 6 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} db name xStep xFinal ?xValue xInverse?\""
        )));
    }
    let db_tok = &args[0];
    let func_name = &args[1];
    let x_step = args[2].clone();
    let x_final = args[3].clone();
    let x_value = args.get(4).cloned().unwrap_or_default();
    let x_inverse = args.get(5).cloned().unwrap_or_default();

    let (db_id, conn) = {
        let h = host.borrow();
        let Some(id) = h.resolve_db_id(db_tok) else {
            return Err(TclControl::Error(format!("not a database: {db_tok}")));
        };
        let Some(DbSlot::Present(db)) = h.dbs.get(&id) else {
            return Err(TclControl::Error(format!("not a database: {db_tok}")));
        };
        (id, Arc::clone(&db.conn))
    };

    let step_words = parse_list(&x_step).unwrap_or_else(|_| vec![x_step.clone()]);
    let final_words = parse_list(&x_final).unwrap_or_else(|_| vec![x_final.clone()]);
    let value_words = parse_list(&x_value).unwrap_or_else(|_| vec![x_value.clone()]);
    let inv_words = parse_list(&x_inverse).unwrap_or_else(|_| vec![x_inverse.clone()]);
    let has_window_hooks = args.len() == 6;

    conn.register_window_function(
        func_name,
        -1,
        FunctionFlags::default(),
        has_window_hooks,
        has_window_hooks,
        move || {
            Box::new(TclWindowAcc {
                state: String::new(),
                step_words: step_words.clone(),
                final_words: final_words.clone(),
                value_words: value_words.clone(),
                inv_words: inv_words.clone(),
                has_window_hooks,
            })
        },
    )
    .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    host.borrow_mut().clear_db_error(db_id);
    Ok(String::new())
}

fn cmd_create_window_function_misuse(
    host: &SharedHost,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} db\""
        )));
    }
    let db_tok = &args[0];
    if host.borrow().resolve_db_id(db_tok).is_none() {
        return Err(TclControl::Error(format!("not a database: {db_tok}")));
    }
    Ok(String::new())
}

struct SumIntAcc {
    count: i64,
    sum: i64,
}

impl WindowAggregateInstance for SumIntAcc {
    fn step(&mut self, args: &[RuntimeValue]) -> Result<(), SqliteError> {
        match args.first().map(|rv| &rv.value) {
            Some(Value::Null) | None => {}
            Some(Value::Integer(i)) => {
                self.count += 1;
                self.sum = self.sum.wrapping_add(*i);
            }
            _ => {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "invalid argument to sumint()",
                ));
            }
        }
        Ok(())
    }

    fn value(&self) -> Result<RuntimeValue, SqliteError> {
        if self.count > 0 {
            Ok(RuntimeValue::plain(Value::Integer(self.sum)))
        } else {
            Ok(RuntimeValue::plain(Value::Null))
        }
    }

    fn inverse(&mut self, args: &[RuntimeValue]) -> Result<(), SqliteError> {
        if let Some(Value::Integer(i)) = args.first().map(|rv| &rv.value) {
            self.count -= 1;
            self.sum = self.sum.wrapping_sub(*i);
        }
        Ok(())
    }

    fn finalize(&mut self) -> Result<RuntimeValue, SqliteError> {
        self.value()
    }
}

fn register_sumint_on_conn(conn: &Connection, name: &str) -> Result<(), SqliteError> {
    conn.create_window_function(name, 1, FunctionFlags::default(), || {
        Box::new(SumIntAcc { count: 0, sum: 0 })
    })
}

fn cmd_create_sumint(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} db\""
        )));
    }
    let conn = {
        let h = host.borrow();
        let Some(id) = h.resolve_db_id(&args[0]) else {
            return Err(TclControl::Error(format!("not a database: {}", args[0])));
        };
        let Some(DbSlot::Present(db)) = h.dbs.get(&id) else {
            return Err(TclControl::Error(format!("not a database: {}", args[0])));
        };
        Arc::clone(&db.conn)
    };
    register_sumint_on_conn(&conn, "sumint").map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    Ok(String::new())
}

fn cmd_override_sum(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} db\""
        )));
    }
    let conn = {
        let h = host.borrow();
        let Some(id) = h.resolve_db_id(&args[0]) else {
            return Err(TclControl::Error(format!("not a database: {}", args[0])));
        };
        let Some(DbSlot::Present(db)) = h.dbs.get(&id) else {
            return Err(TclControl::Error(format!("not a database: {}", args[0])));
        };
        Arc::clone(&db.conn)
    };
    conn.create_aggregate_function("sum", 1, FunctionFlags::default(), || {
        Box::new(SumIntAcc { count: 0, sum: 0 })
    })
    .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    Ok(String::new())
}

struct LegacyCountAcc(i64);

/// test1.c `t1CountStep` / `t1CountFinalize`: counts the non-NULL arguments (all rows without
/// one); an argument 40 is a UTF-8 error and 41 a UTF-16 one ("abc") in the step function, a
/// total of 42 an error in the finalize function.
struct XCountAcc(i64);

impl WindowAggregateInstance for XCountAcc {
    fn step(&mut self, args: &[RuntimeValue]) -> Result<(), SqliteError> {
        if args.first().is_none_or(|a| !a.value.is_null()) {
            self.0 += 1;
        }
        if let Some(a) = args.first() {
            match a.value.to_integer_lossy() as i32 {
                40 => return Err(SqliteError::new(ErrorCode::Error, "value of 40 handed to x_count")),
                41 => return Err(SqliteError::new(ErrorCode::Error, "abc")),
                _ => {}
            }
        }
        Ok(())
    }

    fn finalize(&mut self) -> Result<RuntimeValue, SqliteError> {
        if self.0 == 42 {
            return Err(SqliteError::new(ErrorCode::Error, "x_count totals to 42"));
        }
        Ok(RuntimeValue::plain(Value::Integer(self.0)))
    }
}

impl WindowAggregateInstance for LegacyCountAcc {
    fn step(&mut self, _args: &[RuntimeValue]) -> Result<(), SqliteError> {
        self.0 += 1;
        Ok(())
    }

    fn finalize(&mut self) -> Result<RuntimeValue, SqliteError> {
        Ok(RuntimeValue::plain(Value::Integer(self.0)))
    }
}

fn cmd_create_aggregate(
    host: &SharedHost,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} db\""
        )));
    }
    let conn = {
        let h = host.borrow();
        let Some(id) = h.resolve_db_id(&args[0]) else {
            return Err(TclControl::Error(format!("not a database: {}", args[0])));
        };
        let Some(DbSlot::Present(db)) = h.dbs.get(&id) else {
            return Err(TclControl::Error(format!("not a database: {}", args[0])));
        };
        Arc::clone(&db.conn)
    };
    conn.create_aggregate_function("x_count", 0, FunctionFlags::default(), || {
        Box::new(XCountAcc(0))
    })
    .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    conn.create_aggregate_function("x_count", 1, FunctionFlags::default(), || {
        Box::new(XCountAcc(0))
    })
    .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    conn.create_aggregate_function("legacy_count", 0, FunctionFlags::default(), || {
        Box::new(LegacyCountAcc(0))
    })
    .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    Ok("SQLITE_OK".to_string())
}

/// main.c:2944-2947 (`createCollation`): a rejected `sqlite3_create_collation()` leaves the error
/// state of the connection (`sqlite3ErrorWithMsg(db, SQLITE_BUSY, ...)`) although the test
/// commands that ignore the return code do not report it.
fn record_collation_failure(host: &SharedHost, db_tok: &str, res: &Result<(), SqliteError>) {
    if let Err(e) = res {
        let id = host.borrow().resolve_db_id(db_tok);
        if let Some(id) = id {
            host.borrow_mut().set_db_error(id, e.code as i32, e.extended_code, e.message.clone());
        }
    }
}

fn cmd_add_test_collate(
    host: &SharedHost,
    _invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    let Some(db_tok) = args.first() else {
        return Ok(String::new());
    };
    let conn = {
        let h = host.borrow();
        let Some(id) = h.resolve_db_id(db_tok) else {
            return Ok(String::new());
        };
        let Some(DbSlot::Present(db)) = h.dbs.get(&id) else {
            return Ok(String::new());
        };
        Arc::clone(&db.conn)
    };
    // test1.c test_collate(): "test_collate" for UTF-8, UTF-16LE and UTF-16BE (each set when
    // its flag is true, else cleared); the function calls the Tcl proc `test_collate ENC A B`
    let mut rc = Ok(());
    for (i, (enc, label)) in [
        (TextEncoding::Utf8, "UTF-8"),
        (TextEncoding::Utf16Le, "UTF-16LE"),
        (TextEncoding::Utf16Be, "UTF-16BE"),
    ]
    .into_iter()
    .enumerate()
    {
        let on = args.get(i + 1).is_some_and(|v| parse_tcl_bool(v).unwrap_or(false));
        let cb: Option<sqliters_core::execution_context::CollationFn> = on.then(|| {
            let f: sqliters_core::execution_context::CollationFn = std::sync::Arc::new(move |a: &str, b: &str| {
                let line = format_list(&["test_collate".to_string(), label.to_string(), a.to_string(), b.to_string()]);
                let n = match eval_global_in_active_interp(&line) {
                    Some((Ok(r), _)) => parse_tcl_int(r.trim()).unwrap_or(0),
                    _ => 0,
                };
                Ok(n.cmp(&0))
            });
            f
        });
        rc = conn.create_collation_for_encoding("test_collate", enc, cb);
        record_collation_failure(host, db_tok, &rc);
        if rc.is_err() {
            break;
        }
    }
    match rc {
        Ok(()) => Ok(String::new()),
        Err(e) => Err(TclControl::Error(sqlite_err_name(e.extended_code & 0xff).to_string())),
    }
}

/// test1.c:3472-3510 `add_test_utf16bin_collate DB`: a UTF-16 collation "utf16bin" that compares
/// the native-order bytes the way the built-in "binary" does: memcmp over the shorter length,
/// then the difference of the lengths.
fn cmd_add_test_utf16bin_collate(
    host: &SharedHost,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    let [db_tok] = args else {
        return Err(TclControl::Error(format!("wrong # args: should be \"{invoked_name} DB\"")));
    };
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db_tok)?;
    let cb: sqliters_core::execution_context::CollationFn =
        std::sync::Arc::new(|a: &str, b: &str| {
            let native = |s: &str| -> Vec<u8> {
                s.encode_utf16()
                    .flat_map(|u| if cfg!(target_endian = "little") { u.to_le_bytes() } else { u.to_be_bytes() })
                    .collect()
            };
            Ok(native(a).cmp(&native(b)))
        });
    match conn.create_collation_for_encoding("utf16bin", NATIVE_UTF16, Some(cb)) {
        Ok(()) => Ok(String::new()),
        Err(e) => Err(TclControl::Error(sqlite_err_name(e.extended_code & 0xff).to_string())),
    }
}

fn cmd_create_collation_v2(
    host: &SharedHost,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    let [db_tok, col_name, comparator, destructor] = args else {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB-HANDLE NAME CMP-PROC DEL-PROC\""
        )));
    };
    let (db_id, conn, _) = resolve_db_conn_and_cmd_name(host, db_tok)?;
    register_tcl_collation(db_id, &conn, col_name, comparator, Some(destructor))
}

fn cmd_create_function_legacy(
    host: &SharedHost,
    args: &[String],
) -> TclResult<String> {
    if args.len() < 5 {
        return Ok("SQLITE_OK".to_string());
    }
    let db_tok = &args[0];
    let fn_name = &args[1];
    let n_arg = parse_tcl_int(args[2].trim()).unwrap_or(-1);
    let func_proc = args.get(4).cloned().unwrap_or_default();
    let Some(db_id) = host.borrow().resolve_db_id(db_tok) else {
        return Ok("SQLITE_OK".to_string());
    };
    if !func_proc.is_empty() {
        let mut sub_args = vec![fn_name.clone()];
        if n_arg >= 0 {
            sub_args.push("-argcount".to_string());
            sub_args.push(n_arg.to_string());
        }
        sub_args.push(func_proc);
        let _ = db_function_cmd(host, db_tok, db_id, &sub_args, None);
    }
    Ok("SQLITE_OK".to_string())
}

struct TclFunctionDestructor(String);

impl Drop for TclFunctionDestructor {
    fn drop(&mut self) {
        let _ = with_active_interp(|interp| {
            interp.last_result_is_bytearray = false;
            if let Ok(text) = interp.eval(&self.0) {
                FUNCTION_DESTRUCTOR_RESULTS.with(|stack| {
                    if let Some(slot) = stack.borrow_mut().last_mut() {
                        *slot = Some(TclScalar { text, bytearray: interp.last_result_is_bytearray, canonical_list: false, rep: crate::interp::Rep::Infer });
                    }
                });
            }
        });
    }
}

struct TestNullAggregate;

impl WindowAggregateInstance for TestNullAggregate {
    fn step(&mut self, _args: &[RuntimeValue]) -> Result<(), SqliteError> {
        Ok(())
    }

    fn finalize(&mut self) -> Result<RuntimeValue, SqliteError> {
        Ok(RuntimeValue::null())
    }
}

fn function_v2_choice<'a>(value: &str, kind: &str, choices: &[&'a str]) -> TclResult<&'a str> {
    if let Some(exact) = choices.iter().copied().find(|choice| *choice == value) {
        return Ok(exact);
    }
    let mut prefixes = choices.iter().copied().filter(|choice| choice.starts_with(value));
    let first = prefixes.next();
    if let Some(prefix) = first && prefixes.next().is_none() {
        return Ok(prefix);
    }
    let (last, earlier) = choices.split_last().expect("function v2 option names");
    let reason = if first.is_some() { "ambiguous" } else { "bad" };
    Err(TclControl::Error(format!(
        "{reason} {kind} \"{value}\": must be {}, or {last}", earlier.join(", "),
    )))
}

fn cmd_create_function_v2(
    host: &SharedHost,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    let [database, name, arity, encoding, switches @ ..] = args else {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB NAME NARG ENC SWITCHES...\"",
        )));
    };
    if switches.len() % 2 != 0 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB NAME NARG ENC SWITCHES...\"",
        )));
    }
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, database)?;
    let arity = parse_tcl_function_arity(arity)?;
    let encoding = function_v2_choice(encoding, "encoding", &["utf8", "utf16", "utf16le", "utf16be", "any", "0"])?;
    let mut scalar = false;
    let mut step = false;
    let mut finalize = false;
    let mut destroy_script = None;
    for pair in switches.chunks_exact(2) {
        match function_v2_choice(&pair[0], "switch", &["-func", "-step", "-final", "-destroy"])? {
            "-func" => scalar = true,
            "-step" => step = true,
            "-final" => finalize = true,
            "-destroy" => destroy_script = Some(pair[1].clone()),
            _ => unreachable!("validated function v2 switch"),
        }
    }
    // C's test command installs empty handlers and runs only the destructor script.
    // An owner is armed once Tcl parsing succeeds, even if SQLite rejects the registration.
    let destructor = destroy_script.map(|script| Arc::new(TclFunctionDestructor(script)));
    if !matches!(encoding, "utf8" | "0") || !(step || finalize) {
        // sqlite3CreateFunc(): SQLITE_UTF16 is the native order; SQLITE_ANY registers the
        // function for UTF-8, UTF-16LE and UTF-16BE (one destructor, released by the last)
        let encodings: &[TextEncoding] = match encoding {
            "utf16" => &[NATIVE_UTF16],
            "utf16le" => &[TextEncoding::Utf16Le],
            "utf16be" => &[TextEncoding::Utf16Be],
            "utf8" | "0" => &[TextEncoding::Utf8],
            _ => &[TextEncoding::Utf8, TextEncoding::Utf16Le, TextEncoding::Utf16Be],
        };
        let func: Option<sqliters_core::execution_context::ScalarFunctionCallback> = match (scalar, step, finalize) {
            (true, false, false) => Some(Arc::new(move |_: &[RuntimeValue]| {
                let _owner = &destructor;
                Ok(RuntimeValue::null())
            })),
            (false, false, false) => None,
            _ => {
                drop(destructor);
                return Err(TclControl::Error(sqlite_err_name(ErrorCode::Misuse as i32).to_owned()));
            }
        };
        conn.create_scalar_function_for_encodings(name, arity, encodings, FunctionFlags::NONE, func)
            .map_err(|error| TclControl::Error(sqlite_err_name(error.extended_code).to_owned()))?;
        return Ok(String::new());
    }
    register_null_function(&conn, name, arity, (scalar, step, finalize), destructor)
        .map_err(|error| TclControl::Error(sqlite_err_name(error.extended_code).to_owned()))?;
    Ok(String::new())
}

fn register_null_function(
    conn: &Connection,
    name: &str,
    arity: i32,
    callbacks: (bool, bool, bool),
    destructor: Option<Arc<TclFunctionDestructor>>,
) -> sqliters_types::Result<()> {
    match callbacks {
        (true, false, false) => conn.create_scalar_function(name, arity, FunctionFlags::NONE, move |_| {
            let _owner = &destructor;
            Ok(RuntimeValue::null())
        }),
        (false, true, true) => conn.create_aggregate_function(name, arity, FunctionFlags::NONE, move || {
            let _owner = &destructor;
            Box::new(TestNullAggregate)
        }),
        (false, false, false) => conn.unregister_scalar_function(name, arity).map(|_| ()),
        _ => Err(SqliteError::misuse(ErrorCode::Misuse.as_str())),
    }
}

fn cmd_check_function_registration(host: &SharedHost, name: &str, args: &[String]) -> TclResult<String> {
    let [database] = args else {
        return Err(TclControl::Error(format!("wrong # args: should be \"{name} DB\"")));
    };
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, database)?;
    let failed = || TclControl::Error("sqlite3_create_function abused test failed".to_owned());
    let scalar = (true, false, false);
    let suffix = "_123456789".repeat(25);
    let oversized_name = format!("funcxx{suffix}");
    for (name, arity, callbacks) in [
        ("tx", 1, (true, true, true)),
        ("tx", 1, (true, true, false)),
        ("tx", 1, (true, false, true)),
        ("tx", 1, (false, false, true)),
        ("tx", 1, (false, true, false)),
        ("tx", -2, scalar),
        ("tx", 32768, scalar),
        (&oversized_name, 1, scalar),
    ] {
        if !register_null_function(&conn, name, arity, callbacks, None)
            .is_err_and(|error| error.code == ErrorCode::Misuse)
        {
            return Err(failed());
        }
    }
    let maximum_name = format!("nullx{suffix}");
    conn.set_function_arg_limit(isize::MAX);
    register_null_function(&conn, &maximum_name, sqliters_types::SQLITE_MAX_FUNCTION_ARG as i32, scalar, None)
        .map_err(|_| failed())?;
    Ok(String::new())
}

fn cmd_register_test_function(
    host: &SharedHost,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    let [database, name] = args else {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB FUNCTION-NAME"
        )));
    };
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, database)?;
    conn.register_test_result_value_function(name, -1, test_function_result)
        .map_err(|error| TclControl::Error(error.code.as_str().to_owned()))?;
    Ok(String::new())
}

fn test_function_result(mut args: &[RuntimeValue]) -> sqliters_types::Result<RuntimeValue> {
    let mut result = RuntimeValue::null();
    while let Some(([tag, arg], remaining)) = args.split_first_chunk::<2>() {
        let text = tag.value.to_text_lossy();
        let operation = text
            .split('\0')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let value = &arg.value;
        result = match operation.as_str() {
            "int" => Value::Integer(i64::from(value.to_integer_lossy() as i32)).into(),
            "int64" => Value::Integer(value.to_integer_lossy()).into(),
            "double" => Value::real(value.to_real_lossy()).into(),
            "null" => RuntimeValue::null(),
            "string" if value.is_null() => RuntimeValue::null(),
            "string" => {
                let text = value.to_text_lossy();
                Value::Text(text.split('\0').next().unwrap_or_default().to_owned()).into()
            }
            "value" => {
                let index = value.to_integer_lossy() as i32;
                if index == 0 {
                    // The operation name has already been converted to TEXT.
                    Value::Text(text).with_subtype(u32::from(tag.subtype))
                } else {
                    usize::try_from(index)
                        .ok()
                        .and_then(|index| args.get(index))
                        .cloned()
                        .ok_or_else(|| SqliteError::new(
                            ErrorCode::Error,
                            "test function value index out of range",
                        ))?
                }
            }
            _ => {
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "first argument should be one of: int int64 string double null value",
                ));
            }
        };
        args = remaining;
    }
    Ok(result)
}

fn cmd_delete_function(
    host: &SharedHost,
    _invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    if args.len() < 2 {
        return Ok("SQLITE_OK".to_string());
    }
    let db_tok = &args[0];
    let fn_name = &args[1];
    let conn = {
        let h = host.borrow();
        let Some(id) = h.resolve_db_id(db_tok) else {
            return Ok("SQLITE_OK".to_string());
        };
        let Some(DbSlot::Present(db)) = h.dbs.get(&id) else {
            return Ok("SQLITE_OK".to_string());
        };
        Arc::clone(&db.conn)
    };
    // (test1.c: the name of the result code of sqlite3_create_function / _collation)
    match conn.remove_scalar_function(fn_name, -1) {
        Ok(_) => Ok("SQLITE_OK".to_string()),
        Err(e) => Ok(sqlite_err_name(e.extended_code & 0xff).to_string()),
    }
}

fn cmd_delete_collation(
    host: &SharedHost,
    _invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    if args.len() < 2 {
        return Ok("SQLITE_OK".to_string());
    }
    let db_tok = &args[0];
    let col_name = &args[1];
    let conn = {
        let h = host.borrow();
        let Some(id) = h.resolve_db_id(db_tok) else {
            return Ok("SQLITE_OK".to_string());
        };
        let Some(DbSlot::Present(db)) = h.dbs.get(&id) else {
            return Ok("SQLITE_OK".to_string());
        };
        Arc::clone(&db.conn)
    };
    // (test1.c: the name of the result code of sqlite3_create_function / _collation)
    match conn.remove_collation(col_name) {
        Ok(_) => Ok("SQLITE_OK".to_string()),
        Err(e) => Ok(sqlite_err_name(e.extended_code & 0xff).to_string()),
    }
}

fn cmd_busy_timeout(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 2 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB MS\""
        )));
    }
    let ms = parse_tcl_int(args[1].trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[1])))?;
    let conn = {
        let h = host.borrow();
        let Some(id) = h.resolve_db_id(&args[0]) else {
            return Err(TclControl::Error(format!("not a database: {}", args[0])));
        };
        let Some(DbSlot::Present(db)) = h.dbs.get(&id) else {
            return Err(TclControl::Error(format!("not a database: {}", args[0])));
        };
        Arc::clone(&db.conn)
    };
    let timeout_ms = if ms <= 0 { 0u64 } else { ms as u64 };
    let _ = conn.busy_timeout(timeout_ms);
    Ok("0".to_string())
}

/// `test_setlk_timeout` (`test1.c:6216-6250`):
/// `sqlite3_setlk_timeout ?-blockonconnect? DB MS`
fn cmd_setlk_timeout(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    let mut b_block_on_connect = 0usize;
    if args.len() == 3 {
        let z_arg = args[0].as_str();
        if (2..=15).contains(&z_arg.len()) && "-blockonconnect".starts_with(z_arg) {
            b_block_on_connect = 1;
        }
    }
    if args.len() != 2 + b_block_on_connect {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} ?-blockonconnect? DB MS\""
        )));
    }
    let db_arg = &args[args.len() - 2];
    let ms_arg = &args[args.len() - 1];
    let conn = {
        let h = host.borrow();
        let Some(id) = h.resolve_db_id(db_arg) else {
            return Err(TclControl::Error(format!("not a database: {db_arg}")));
        };
        let Some(DbSlot::Present(db)) = h.dbs.get(&id) else {
            return Err(TclControl::Error(format!("not a database: {db_arg}")));
        };
        Arc::clone(&db.conn)
    };
    let ms = parse_tcl_int(ms_arg.trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{ms_arg}\"")))?;
    let flags = if b_block_on_connect != 0 {
        sqliters_types::SQLITE_SETLK_BLOCK_ON_CONNECT
    } else {
        0
    };
    let rc = match conn.setlk_timeout(ms as i32, flags) {
        Ok(()) => 0,
        Err(e) => e.extended_code,
    };
    Ok(sqlite_err_name(rc).to_owned())
}

/// test1.c test_get_table_printf over sqlite3_get_table: "rc nRow nCol header... values..."
/// (NULL as "NULL"), or "rc errmsg"; with COUNT, the first COUNT result strings only.
fn cmd_get_table_printf(host: &SharedHost, interp: &mut TclInterp, builtin: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 3 && args.len() != 4 {
        return Err(TclControl::Error(format!("wrong # args: should be \"{builtin} DB FORMAT STRING ?COUNT?")));
    }
    let res_count = match args.get(3) {
        Some(c) => Some(parse_tcl_int(c.trim())
            .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{c}\"")))?),
        None => None,
    };
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
    let sql = crate::printf_cmds::mprintf_str(&args[1], &args[2]);
    let text = |v: &Value| -> Option<String> {
        match v {
            Value::Null => None,
            Value::Integer(i) => Some(i.to_string()),
            Value::Real(r) => Some(sqliters_types::format_sqlite_real(*r)),
            Value::Text(t) => Some(t.clone()),
            Value::Blob(b) | Value::RawText(b) => Some(String::from_utf8_lossy(b).into_owned()),
        }
    };
    // sqlite3_get_table_cb: the column names come before the first row; every statement
    // must have the column count of the first one that returned rows
    let mut result: Vec<Option<String>> = Vec::new();
    let mut n_row = 0usize;
    let mut n_col: Option<usize> = None;
    let mut rest = sql.as_str();
    // (PRAGMA empty_result_callbacks: SQLITE_NullCallback, table.c:130)
    let null_callback = conn.empty_result_callbacks();
    let outcome: Result<(), (i32, String)> = (|| {
        let _interp = enter_interp_scope(interp);
        while !rest.trim().is_empty() {
            let mut stmt = conn.prepare(rest).map_err(|e| (e.code as i32, sqlite_err_text(&e)))?;
            let tail_len = stmt.tail().len();
            let mut callback_init = false;
            loop {
                let step = stmt.step().map_err(|e| (e.code as i32, sqlite_err_text(&e)))?;
                let vals: Option<Vec<Value>> = match step {
                    StepResult::Row(row) => Some(row.into_values()),
                    StepResult::Done if !callback_init && null_callback => None,
                    StepResult::Done => break,
                };
                callback_init = true;
                // sqlite3_get_table_cb(nCol, argv, colv)
                let nc = stmt.column_count();
                if n_row == 0 {
                    n_col = Some(nc);
                    result.extend(stmt.column_names().iter().map(|n| Some(n.clone())));
                } else if n_col != Some(nc) {
                    return Err((1, "sqlite3_get_table() called with two or more incompatible queries".to_owned()));
                }
                match vals {
                    Some(v) => {
                        result.extend(v.iter().map(text));
                        n_row += 1;
                    }
                    None => break,
                }
            }
            rest = &rest[rest.len() - tail_len..];
        }
        Ok(())
    })();
    match outcome {
        Ok(()) => {
            let n_col = n_col.unwrap_or(0);
            let mut out = vec!["0".to_owned()];
            let count = match res_count {
                Some(c) => c.max(0) as usize,
                None => {
                    out.push(n_row.to_string());
                    out.push(n_col.to_string());
                    result.len()
                }
            };
            out.extend(result.into_iter().take(count).map(|v| v.unwrap_or_else(|| "NULL".to_owned())));
            Ok(format_list(&out))
        }
        Err((rc, msg)) => Ok(format_list(&[rc.to_string(), msg])),
    }
}

pub(crate) fn resolve_db_conn_and_cmd_name(
    host: &SharedHost,
    raw_token: &str,
) -> Result<(DbId, Arc<Connection>, String), TclControl> {
    let h = host.borrow();
    let Some(id) = h.resolve_db_id(raw_token) else {
        return Err(TclControl::Error(format!("not a database: {raw_token}")));
    };
    let Some(DbSlot::Present(db)) = h.dbs.get(&id) else {
        return Err(TclControl::Error(format!("not a database: {raw_token}")));
    };
    let cmd_name = h
        .cmd_table
        .iter()
        .find_map(|(name, target)| match target {
            HostCmdTarget::Db(tid) if *tid == id => Some(name.clone()),
            _ => None,
        })
        .unwrap_or_else(|| raw_token.to_string());
    Ok((id, Arc::clone(&db.conn), cmd_name))
}

fn cmd_sqlite3_load_extension(
    host: &SharedHost,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    if args.len() < 2 || args.len() > 3 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB FILE ?PROC?\""
        )));
    }
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
    let proc_name = args.get(2).map(String::as_str);
    conn.load_extension(&args[1], proc_name)
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    Ok(String::new())
}

fn cmd_load_static_extension(
    host: &SharedHost,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    if args.len() < 2 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} db NAME ...\""
        )));
    }
    // (getDbPointer() reads a name that is no db command as a pointer, here NULL; the init of
    // appendvfs ignores its db argument, the others need a connection)
    let resolved = resolve_db_conn_and_cmd_name(host, &args[0]);
    for raw_ext in &args[1..] {
        let base = Path::new(raw_ext.trim())
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(raw_ext.trim())
            .to_ascii_lowercase();
        if base == "appendvfs" {
            // sqlite3_appendvfs_init(): "apndvfs" over the default VFS, not the default
            let mut h = host.borrow_mut();
            let orig = h.disk_vfs();
            h.apnd_vfs = Some(Arc::new(sqliters_vfs::appendvfs::AppendVfs::new(orig)));
            if let Some(vfs) = &h.apnd_vfs {
                sqliters_vfs::vfs_register(Arc::clone(vfs), false);
            }
            continue;
        }
        let (_db_id, conn, db_cmd_name) = match &resolved {
            Ok(r) => r.clone(),
            Err(e) => return Err(e.clone()),
        };
        let res: sqliters_types::Result<()> = match base.as_str() {
            "wholenumber" => conn.register_module(Arc::new(crate::vtab_helpers::WholenumberModule)),
            "qpvtab" => conn.register_module(Arc::new(crate::vtab_helpers::QpVtabModule)),
            "series" | "generate_series" => {
                conn.register_module(Arc::new(sqliters_core::GenerateSeriesModule))
            }
            "strdup" => crate::vtab_helpers::register_strdup_extension(&conn),
            "randomjson" => crate::vtab_helpers::register_randomjson_extension(&conn),
            "eval" => crate::vtab_helpers::register_eval_extension(&conn, db_cmd_name.clone()),
            "csv" => conn
                .register_module(Arc::new(sqliters_core::CsvModule::new()))
                .and_then(|()| conn.register_module(Arc::new(sqliters_core::CsvModule::faux_write()))),
            "explain" => conn.register_module(Arc::new(sqliters_core::ExplainModule)),
            "prefixes" => conn.register_module(Arc::new(sqliters_core::PrefixesModule)).and_then(|()| {
                // sqlite3_create_function(db, "prefix_length", 2, SQLITE_UTF8, 0, prefixLengthFunc)
                conn.create_scalar_function("prefix_length", 2, FunctionFlags::NONE, |args| {
                    let text = |v: &sqliters_core::RuntimeValue| {
                        (!v.value.is_null()).then(|| v.value.to_text_lossy().into_bytes())
                    };
                    let (l, r) = (text(&args[0]), text(&args[1]));
                    Ok(sqliters_core::RuntimeValue::plain(Value::Integer(sqliters_core::prefix_length(
                        l.as_deref(),
                        r.as_deref(),
                    ))))
                })
            }),
            "closure" => conn.register_module(Arc::new(sqliters_core::ClosureModule)),
            "fuzzer" => conn.register_module(Arc::new(sqliters_core::FuzzerModule)),
            "unionvtab" => sqliters_core::misc_ext::unionvtab::register_unionvtab(&conn),
            "tryeval" => sqliters_core::misc_ext::tryeval::register_tryeval(&conn),
            "remember" => sqliters_core::misc_ext::remember::register_remember(&conn),
            "spellfix" | "spellfix1" => sqliters_core::misc_ext::spellfix::register_spellfix(&conn),
            "nextchar" => sqliters_core::misc_ext::nextchar::register_nextchar(&conn),
            "amatch" => sqliters_core::misc_ext::amatch::register_amatch(&conn),
            "fileio" => sqliters_core::misc_ext::fileio::register_fileio(&conn),
            "decimal" => sqliters_core::misc_ext::decimal::register_decimal(&conn),
            "ieee754" => sqliters_core::misc_ext::ieee754::register_ieee754(&conn),
            "stmtrand" => sqliters_core::misc_ext::stmtrand::register_stmtrand(&conn),
            "regexp" => sqliters_core::misc_ext::regexp::register_regexp(&conn),
            "totype" => sqliters_core::misc_ext::totype::register_totype(&conn),
            "basexx" | "base64" | "base85" => sqliters_core::misc_ext::basexx::register_basexx(&conn),
            "diskused" => sqliters_core::misc_ext::diskused::register_diskused(&conn),
            "zipfile" => sqliters_core::misc_ext::zipfile::register_zipfile(&conn),
            "sqlar" => sqliters_core::misc_ext::sqlar::register_sqlar(&conn),
            "fossildelta" => sqliters_core::misc_ext::fossildelta::register(&conn),
            #[cfg(feature = "vec1")]
            "vec1" | "vec1testscalar" => sqliters_core::vec1::register_vec1(&conn),
            "vtablog" => conn.register_module(Arc::new(crate::vtab_helpers::VtabLogModule)),
            other => {
                return Err(TclControl::Error(format!(
                    "unsupported static extension: {other}"
                )));
            }
        };
        res.map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    }
    Ok(String::new())
}

fn cmd_register_dbstat_vtab(
    host: &SharedHost,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB\""
        )));
    }
    let _ = resolve_db_conn_and_cmd_name(host, &args[0])?;
    Ok("SQLITE_OK".to_string())
}

fn cmd_register_rtree_geometry(
    host: &SharedHost,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    let takes_script = matches!(invoked_name, "register_box_geom" | "register_box_query");
    if args.len() != (if takes_script { 2 } else { 1 }) {
        let usage = if takes_script { "DB SCRIPT" } else { "DB" };
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} {usage}\""
        )));
    }
    let (_, conn, db_name) = resolve_db_conn_and_cmd_name(host, &args[0])?;
    let result = match invoked_name {
        "register_box_geom" => return crate::rtree_helpers::register_box(&conn, &args[1])
            .map_err(|e| TclControl::Error(sqlite_err_text(&e))),
        "register_box_query" => return crate::rtree_helpers::register_box_query(&conn, db_name, &args[1])
            .map(|_| String::new())
            .map_err(|e| TclControl::Error(sqlite_err_text(&e))),
        "register_cube_geom" => crate::rtree_helpers::register_cube(&conn),
        _ => crate::rtree_helpers::register_circle(&conn),
    };
    Ok(result.map_or_else(|e| sqlite_err_name(e.extended_code), |()| "SQLITE_OK").to_owned())
}

fn cmd_register_wholenumber_module(
    host: &SharedHost,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB\""
        )));
    }
    let (_id, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
    conn.register_module(Arc::new(crate::vtab_helpers::WholenumberModule))
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    Ok(String::new())
}

fn cmd_register_schema_module(
    host: &SharedHost,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB\""
        )));
    }
    let (_id, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
    conn.register_module(Arc::new(crate::vtab_helpers::SchemaTestModule))
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    Ok(String::new())
}

fn cmd_register_tclvar_module(
    host: &SharedHost,
    interp: &mut TclInterp,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB\""
        )));
    }
    let (_id, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
    conn.register_module(Arc::new(crate::vtab_helpers::TclvarTestModule))
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    interp.eval(crate::vtab_helpers::TCLVAR_HELPER_PROCS)?;
    Ok(String::new())
}

fn cmd_register_tcl_module(
    host: &SharedHost,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    if args.is_empty() || args.len() > 2 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB ?DEFAULT-CMD?\""
        )));
    }
    let (db_id, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
    let module = crate::vtab_helpers::TclVtabTestModule {
        default_cmd: args.get(1).cloned(),
        allow_update: args.len() == 2,
        db_id,
    };
    conn.register_module(Arc::new(module))
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    Ok(String::new())
}

fn cmd_register_echo_module(
    host: &SharedHost,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB\""
        )));
    }
    let (_id, conn, command) = resolve_db_conn_and_cmd_name(host, &args[0])?;
    conn.register_module(Arc::new(crate::vtab_helpers::EchoTestModule::new("echo", &command)))
        .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    conn.register_module(Arc::new(crate::vtab_helpers::EchoTestModule::new(
        "echo_v2", &command,
    )))
    .map_err(|e| TclControl::Error(sqlite_err_text(&e)))?;
    Ok("SQLITE_OK".to_string())
}

fn cmd_sqlite3_declare_vtab(
    host: &SharedHost,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 2 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB SQL\""
        )));
    }
    let (db_id, _, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
    let misuse_code = ErrorCode::Misuse as i32;
    let msg = "bad parameter or other API misuse".to_string();
    host.borrow_mut()
        .set_db_error(db_id, misuse_code, misuse_code, msg.clone());
    Err(TclControl::Error(msg))
}

fn cmd_db_status(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    let [db, parameter, reset] = args else {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB PARAMETER RESETFLAG\""
        )));
    };
    let op = parameter.strip_prefix("SQLITE_").unwrap_or(parameter);
    let op = op.strip_prefix("DBSTATUS_").unwrap_or(op);
    let number = parse_tcl_int(parameter);
    let cache_stat = match (op, number) {
        ("CACHE_HIT", _) | (_, Some(7)) => Some(PAGER_STAT_HIT),
        ("CACHE_MISS", _) | (_, Some(8)) => Some(PAGER_STAT_MISS),
        ("CACHE_WRITE", _) | (_, Some(9)) => Some(PAGER_STAT_WRITE),
        ("CACHE_SPILL", _) | (_, Some(12)) => Some(PAGER_STAT_SPILL),
        _ => None,
    };
    if op == "DEFERRED_FKS" || number == Some(10) {
        let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)?;
        parse_tcl_bool(reset).map_err(TclControl::Error)?;
        let pending = conn
            .test_deferred_fks_pending()
            .map_err(|error| TclControl::Error(sqlite_err_text(&error)))?;
        return Ok(format!("0 {} 0", i32::from(pending)));
    }
    if op == "TEMPBUF_SPILL" || number == Some(13) {
        let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)?;
        let reset = parse_tcl_bool(reset).map_err(TclControl::Error)?;
        let current = conn
            .test_tempbuf_spill(reset)
            .map_err(|error| TclControl::Error(sqlite_err_text(&error)))?;
        // (sqlite3_db_status reports an int)
        return Ok(format!("0 {} 0", current as i32));
    }
    if op == "RECURSION" || number == Some(14) {
        let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)?;
        let reset = parse_tcl_bool(reset).map_err(TclControl::Error)?;
        let (cur, hi) = conn
            .db_status64(14, reset)
            .map_err(|error| TclControl::Error(sqlite_err_text(&error)))?;
        return Ok(format!("0 {} {}", cur as i32, hi as i32));
    }
    if op == "CACHE_USED_SHARED" || number == Some(11) {
        // test1.c test_db_status: `[list SQLITE_OK cur hi]`
        let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)?;
        let reset = parse_tcl_bool(reset).map_err(TclControl::Error)?;
        let (cur, hi) = conn
            .db_status64(11, reset)
            .map_err(|error| TclControl::Error(sqlite_err_text(&error)))?;
        return Ok(format!("0 {} {}", cur as i32, hi as i32));
    }
    if op != "CACHE_USED" && number != Some(1) && cache_stat.is_none() {
        // test1.c test_db_status: `[list SQLITE_OK cur hi]` for the remaining counters
        // (LOOKASIDE_*, SCHEMA_USED, STMT_USED, ...)
        let code = match (op, number) {
            ("LOOKASIDE_USED", _) | (_, Some(0)) => 0,
            ("SCHEMA_USED", _) | (_, Some(2)) => 2,
            ("STMT_USED", _) | (_, Some(3)) => 3,
            ("LOOKASIDE_HIT", _) | (_, Some(4)) => 4,
            ("LOOKASIDE_MISS_SIZE", _) | (_, Some(5)) => 5,
            ("LOOKASIDE_MISS_FULL", _) | (_, Some(6)) => 6,
            _ => return Ok("0".to_owned()),
        };
        let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)?;
        let reset = parse_tcl_bool(reset).map_err(TclControl::Error)?;
        let (cur, hi) = conn
            .db_status64(code, reset)
            .map_err(|error| TclControl::Error(sqlite_err_text(&error)))?;
        return Ok(format!("0 {} {}", cur as i32, hi as i32));
    }
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)?;
    let reset = parse_tcl_bool(reset).map_err(TclControl::Error)?;
    let current = match cache_stat {
        Some(which) => conn.test_cache_stat(which, reset),
        None => conn.test_cache_memory_used(),
    }
    .map_err(|error| TclControl::Error(sqlite_err_text(&error)))?;
    Ok(format!("0 {} 0", current & 0x7fff_ffff))
}

fn cmd_fts5_create_function(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    let [db, name, script] = args else {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB NAME SCRIPT\""
        )));
    };
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)
        .map_err(|_| TclControl::Error(String::new()))?;
    let script = script.clone();
    conn.register_test_fts5_auxiliary(name, move |context, args| {
        crate::fts5_fixture::eval_auxiliary(context, &script, args)
    }).map_err(|error| TclControl::Error(format!("error: {}", sqlite_err_text(&error))))?;
    Ok(String::new())
}

fn cmd_fts5_create_tokenizer(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    let [options @ .., db, name, script] = args else {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} ?OPTIONS? DB NAME SCRIPT\""
        )));
    };
    let mut v2 = false;
    let mut parent = None;
    let mut version = 2;
    let mut options = options.iter();
    while let Some(option) = options.next() {
        let mut matches = ["-v2", "-parent", "-version"].into_iter().filter(|key| key.starts_with(option.as_str()));
        let first = matches.next();
        let ambiguous = matches.next().is_some();
        match first.filter(|_| !ambiguous) {
            Some("-v2") => v2 = true,
            Some("-parent") => parent = Some(options.next().map(String::as_str).ok_or_else(|| {
                TclControl::Error("option requires an argument: -parent".to_owned())
            })?),
            Some("-version") => {
                let value = options.next().ok_or_else(|| TclControl::Error("option requires an argument: -version".to_owned()))?;
                version = parse_tcl_int(value.trim()).ok_or_else(|| TclControl::Error(format!("expected integer but got \"{value}\"")))?;
            }
            _ => {
                let kind = if ambiguous { "ambiguous" } else { "bad" };
                return Err(TclControl::Error(format!("{kind} OPTION \"{option}\": must be -v2, -parent, or -version")));
            }
        }
    }
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db).map_err(|_| TclControl::Error(String::new()))?;
    let registration_error = || TclControl::Error(format!(
        "error in fts5_api.xCreateTokenizer{}()", if v2 { "_v2" } else { "" }
    ));
    if v2 && version > 2 {
        return Err(registration_error());
    }
    let script = script.clone();
    conn.register_test_fts5_tokenizer(name, parent, v2, Arc::new(move |args| {
        crate::fts5_fixture::create_tokenizer(&script, args)
    })).map_err(|_| registration_error())?;
    Ok(String::new())
}

fn cmd_fts5_tokenize(host: &SharedHost, interp: &mut TclInterp<'_>, invoked_name: &str, args: &[String]) -> TclResult<String> {
    let (subst, db, spec, text) = match args {
        [db, spec, text] => (false, db, spec, text),
        [option, db, spec, text] if option == "-subst" => (true, db, spec, text),
        [option, ..] if args.len() == 4 => {
            return Err(TclControl::Error(format!("unrecognized option: {option}")));
        }
        _ => {
            return Err(TclControl::Error(format!(
                "wrong # args: should be \"{invoked_name} ?-subst? DB NAME TEXT\""
            )));
        }
    };
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)
        .map_err(|_| TclControl::Error(String::new()))?;
    let spec = parse_list(spec).map_err(TclControl::Error)?;
    let text = text.as_bytes();
    let mut result = Vec::new();
    let _interp = enter_interp_scope(interp);
    conn.tokenize_fts5_for_testing(&spec, text, &mut |token, start, end| {
        result.push(String::from_utf8_lossy(token).into_owned());
        if subst {
            result.push(String::from_utf8_lossy(text.get(start..end).unwrap_or_default()).into_owned());
        } else {
            result.push(start.to_string());
            result.push(end.to_string());
        }
    })
    .map_err(|err| TclControl::Error(err.message))?;
    Ok(format_list(&result))
}

fn cmd_fts5_register_matchinfo(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    let [db] = args else {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB\""
        )));
    };
    let (db_id, conn, _) = resolve_db_conn_and_cmd_name(host, db)
        .map_err(|_| TclControl::Error(String::new()))?;
    let allocation = Arc::new(crate::fts5_fixture::MatchinfoAllocationFault::default());
    let callback_allocation = Arc::clone(&allocation);
    conn.register_test_fts5_auxiliary("matchinfo", move |context, args| {
        crate::fts5_fixture::eval_matchinfo(context, args, &callback_allocation)
    })
    .map_err(|error| TclControl::Error(sqlite_err_name(error.extended_code).to_owned()))?;
    if let Some(DbSlot::Present(db)) = host.borrow().dbs.get(&db_id) {
        db.cb_meta.borrow_mut().matchinfo_allocation = Some(allocation);
    }
    Ok(String::new())
}

fn cmd_fts5_matchinfo_alloc_fail(host: &SharedHost, name: &str, args: &[String]) -> TclResult<String> {
    let [db, armed] = args else {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{name} DB BOOLEAN\""
        )));
    };
    let armed = parse_tcl_bool(armed).map_err(TclControl::Error)?;
    let h = host.borrow();
    let Some(DbSlot::Present(db_handle)) = h.resolve_db_id(db).and_then(|id| h.dbs.get(&id)) else {
        return Err(TclControl::Error(format!("not a database: {db}")));
    };
    let meta = db_handle.cb_meta.borrow();
    let Some(allocation) = &meta.matchinfo_allocation else {
        return Err(TclControl::Error("matchinfo is not registered".to_owned()));
    };
    Ok(u8::from(allocation.configure(armed)).to_string())
}

fn cmd_fts5_register_tokenize_module(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    let [db] = args else {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB\""
        )));
    };
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)
        .map_err(|_| TclControl::Error(String::new()))?;
    conn.register_test_fts5_tokenize_module()
        .map_err(|error| TclControl::Error(sqlite_err_name(error.extended_code).to_owned()))?;
    Ok(String::new())
}

fn cmd_fts5_register_origintext(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    let [db] = args else {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB\""
        )));
    };
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)
        .map_err(|_| TclControl::Error(String::new()))?;
    conn.register_test_fts5_origintext()
        .map_err(|error| TclControl::Error(format!("error: {}", sqlite_err_text(&error))))?;
    Ok(String::new())
}

fn cmd_fts5_register_str(host: &SharedHost, invoked_name: &str, args: &[String]) -> TclResult<String> {
    let [db] = args else {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB\""
        )));
    };
    let (_, conn, _) = resolve_db_conn_and_cmd_name(host, db)
        .map_err(|_| TclControl::Error(String::new()))?;
    let _ = conn.create_scalar_function("str", 1, FunctionFlags::NONE, |args| {
        let value = &args[0].value;
        if value.is_null() {
            return Ok(RuntimeValue::plain(Value::Null));
        }
        let text = match value {
            Value::Real(number) => sqliters_types::real_to_text(*number),
            _ => value.to_text_lossy(),
        };
        let prefix = text.split('\0').next().unwrap_or_default();
        Ok(RuntimeValue::plain(Value::Text(prefix.to_owned())))
    });
    Ok(String::new())
}

fn cmd_fts5_may_be_corrupt(
    host: &SharedHost,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    if args.len() > 1 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} ?BOOLEAN?\""
        )));
    }
    let _ = host;
    // fts5_tcl.c f5tMayBeCorrupt: the process-wide `sqlite3_fts5_may_be_corrupt` (initially 1)
    let old = if sqliters_types::FTS5_MAY_BE_CORRUPT.load(std::sync::atomic::Ordering::Relaxed) { "1" } else { "0" }.to_string();
    if let Some(arg) = args.first() {
        let new_val = parse_tcl_bool(arg).map_err(TclControl::Error)?;
        sqliters_types::FTS5_MAY_BE_CORRUPT.store(new_val, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(old)
}

fn cmd_fts5_drop_corrupt_table(
    host: &SharedHost,
    interp: &mut TclInterp,
    invoked_name: &str,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 3 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} DB DATABASE TABLE\""
        )));
    }
    let (_db_id, conn, _) = resolve_db_conn_and_cmd_name(host, &args[0])?;
    let db_schema = args[1].replace('"', "\"\"");
    let tab = args[2].replace('"', "\"\"");
    let old_defensive = conn.db_config_defensive(None);
    if old_defensive {
        conn.db_config_defensive(Some(false));
    }
    let sql = format!(
        "DELETE FROM \"{db_schema}\".\"{tab}_data\"; \
         DELETE FROM \"{db_schema}\".\"{tab}_config\"; \
         INSERT INTO \"{db_schema}\".\"{tab}_data\" VALUES(10, X'0000000000'); \
         INSERT INTO \"{db_schema}\".\"{tab}_config\" VALUES('version', 4); \
         DROP TABLE \"{db_schema}\".\"{tab}\";"
    );
    let res = {
        let _interp_guard = enter_interp_scope(interp);
        conn.execute_batch(&sql)
    };
    if old_defensive {
        conn.db_config_defensive(Some(true));
    }
    match res {
        Ok(()) => Ok(String::new()),
        Err(e) => Err(TclControl::Error(format!("error: {}", sqlite_err_text(&e)))),
    }
}

pub(crate) fn sqlite_err_text(e: &SqliteError) -> String {
    if e.message.is_empty() {
        e.code.as_str().to_string()
    } else {
        e.message.clone()
    }
}

pub(crate) fn format_tcl_double(r: f64) -> String {
    crate::expr::tcl_print_double(r)
}

/// Decodes raw bytes into a Tcl 8.6 string (`Tcl_UtfToUniChar`): valid UTF-8 sequences
/// decode to their Unicode scalar, while any invalid byte `>= 0x80` maps directly to
/// `U+0080..U+00FF` (stops at first NUL byte for C-string text results).
fn tcl86_raw_text_to_string(bytes: &[u8]) -> String {
    let bytes = match bytes.iter().position(|&b| b == 0) {
        Some(n) => &bytes[..n],
        None => bytes,
    };
    let mut out = String::with_capacity(bytes.len());
    let mut rem = bytes;
    while !rem.is_empty() {
        match std::str::from_utf8(rem) {
            Ok(valid) => {
                out.push_str(valid);
                break;
            }
            Err(e) => {
                let n = e.valid_up_to();
                if n > 0 {
                    out.push_str(std::str::from_utf8(&rem[..n]).expect("valid prefix"));
                }
                // Tcl 8.6 `Tcl_UtfToUniChar` consumes one invalid byte as Latin-1 U+00XX.
                out.push(char::from(rem[n]));
                rem = &rem[n + 1..];
            }
        }
    }
    out
}

fn value_to_tcl_str(v: &Value, nullvalue: &str) -> String {
    match v {
        Value::Null => nullvalue.to_string(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => format_tcl_double(*r),
        Value::Text(s) => s.split('\0').next().unwrap_or("").to_string(),
        Value::RawText(b) => tcl86_raw_text_to_string(b),
        Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

thread_local! {
    /// Latin-1 spellings of the invalid-UTF-8 TEXT values the database handed to Tcl.
    static RAW_TEXT_REPS: std::cell::RefCell<std::collections::HashSet<String>> = std::cell::RefCell::new(std::collections::HashSet::new());
}

pub(crate) fn value_to_tcl_scalar(value: &Value, nullvalue: &str) -> TclScalar {
    if let Value::Blob(bytes) = value {
        TclScalar {
            text: bytes.iter().copied().map(char::from).collect(),
            bytearray: true,
            canonical_list: false,
            rep: crate::interp::Rep::Infer,
        }
    } else if let Value::RawText(bytes) = value {
        // A TEXT value whose bytes are not valid UTF-8: Tcl keeps them in a string object, and
        // dbPrepareAndBind (tclsqlite.c) binds the object's bytes as TEXT. The Latin-1 text stands
        // for them, as for a byte array; the text is remembered so that binding it gives TEXT.
        let text: String = bytes.iter().copied().map(char::from).collect();
        RAW_TEXT_REPS.with(|r| r.borrow_mut().insert(text.clone()));
        TclScalar { text, bytearray: true, canonical_list: false, rep: crate::interp::Rep::Infer }
    } else {
        // (dbEvalColumnValue: an INTEGER is a wide-int object, a REAL a double, TEXT and NULL
        // pure strings)
        let rep = match value {
            Value::Integer(_) => crate::interp::Rep::Int,
            Value::Real(_) => crate::interp::Rep::Double,
            _ => crate::interp::Rep::Str,
        };
        TclScalar { text: value_to_tcl_str(value, nullvalue), bytearray: false, canonical_list: false, rep }
    }
}

fn tcl_string_to_sqlite_value(s: &str) -> Value {
    if let Some(i) = parse_tcl_int(s)
        && i.to_string() == s
    {
        return Value::Integer(i);
    }
    if (s.contains('.') || s.contains('e') || s.contains('E'))
        && let Some(f) = parse_tcl_float(s)
        && f.is_finite()
    {
        return Value::real(f);
    }
    Value::Text(s.to_string())
}

fn check_expected(result: &str, expected: &str) -> bool {
    let is_slash_form =
        (expected.starts_with('/') && expected.ends_with('/') && expected.len() >= 2)
            || ((expected.starts_with("~/") || expected.starts_with("#/"))
                && expected.ends_with('/')
                && expected.len() >= 3);

    if is_slash_form {
        if let Some(inner) = expected
            .strip_prefix("~/")
            .and_then(|s| s.strip_suffix('/'))
        {
            let matched = if inner.starts_with('*') {
                glob_match(inner, result, false)
            } else {
                let re_pat = inner.replace('#', "[-0-9.]+");
                Regex::compile(&re_pat, false)
                    .map(|r| r.is_match(result))
                    .unwrap_or(false)
            };
            return !matched;
        }
        if let Some(inner) = expected
            .strip_prefix("#/")
            .and_then(|s| s.strip_suffix('/'))
        {
            let Ok(r_items) = parse_list(result) else {
                return false;
            };
            let Ok(e_items) = parse_list(inner) else {
                return false;
            };
            if r_items.len() != e_items.len() {
                return false;
            }
            for (rv, ev) in r_items.iter().zip(e_items.iter()) {
                let Some(rf) = parse_tcl_float(rv.trim()) else {
                    return false;
                };
                if let Some((lo_s, hi_s)) = ev.split_once("..") {
                    let (Some(lo), Some(hi)) = (parse_tcl_float(lo_s), parse_tcl_float(hi_s))
                    else {
                        return false;
                    };
                    if rf < lo || rf > hi {
                        return false;
                    }
                } else if let Some(ef) = parse_tcl_float(ev.trim()) {
                    let lo = (0.9 * ef).min(1.1 * ef);
                    let hi = (0.9 * ef).max(1.1 * ef);
                    if rf < lo || rf > hi {
                        return false;
                    }
                } else {
                    return false;
                }
            }
            return true;
        }
        if let Some(inner) = expected.strip_prefix('/').and_then(|s| s.strip_suffix('/')) {
            if inner.starts_with('*') {
                return glob_match(inner, result, false);
            }
            let re_pat = inner.replace('#', "[-0-9.]+");
            return Regex::compile(&re_pat, false)
                .map(|r| r.is_match(result))
                .unwrap_or(false);
        }
    }

    if expected.ends_with('*') && expected.len() >= 2 {
        if let Some(glob_pat) = expected.strip_prefix("~*") {
            let full = format!("*{glob_pat}");
            return !glob_match(&full, result, false);
        }
        if expected.starts_with('*') {
            return glob_match(expected, result, false);
        }
    }

    result == expected || fpnum_compare(result, expected)
}

/// ext/misc/mmapwarm.c `sqlite3_mmap_warm()`: a read transaction on the database, its page
/// size, then every page of the mapping is touched (`xFetch`/`xUnfetch`, which changes no
/// state that SQL can observe) and the transaction is ended.
fn mmap_warm(conn: &Connection, z_db: Option<&str>) -> i32 {
    let rc_of = |r: Result<(), SqliteError>| r.map_or_else(|e| e.code as i32, |()| 0);
    if !conn.is_autocommit() {
        return ErrorCode::Misuse as i32;
    }
    let prefix = z_db.map_or_else(String::new, |db| format!("'{}'.", db.replace('\'', "''")));
    let mut rc = rc_of(conn.execute_batch(&format!("BEGIN; SELECT * FROM {prefix}sqlite_schema")));
    if rc == 0 {
        let mut pgsz = 0;
        rc = rc_of((|| {
            let mut stmt = conn.prepare(&format!("PRAGMA {prefix}page_size"))?;
            if let sqliters_core::StepResult::Row(row) = stmt.step()? {
                pgsz = row.get_i64(0).unwrap_or(0);
            }
            Ok(())
        })());
        if rc == 0 && pgsz == 0 {
            rc = ErrorCode::Error as i32;
        }
    }
    if rc == 0 {
        let rc2 = rc_of(conn.execute_batch("END"));
        rc = rc2;
    }
    rc
}

/// Symbolic SQLite result/error code name (`sqlite3ErrName` in `main.c` / `t1ErrorName` in `test1.c`).
pub fn sqlite_err_name(code: i32) -> &'static str {
    match code {
        -1 => "SQLITE_UNKNOWN(-1)",
        0 => "SQLITE_OK",
        1 => "SQLITE_ERROR",
        2 => "SQLITE_INTERNAL",
        3 => "SQLITE_PERM",
        4 => "SQLITE_ABORT",
        5 => "SQLITE_BUSY",
        6 => "SQLITE_LOCKED",
        7 => "SQLITE_NOMEM",
        8 => "SQLITE_READONLY",
        9 => "SQLITE_INTERRUPT",
        10 => "SQLITE_IOERR",
        11 => "SQLITE_CORRUPT",
        12 => "SQLITE_NOTFOUND",
        13 => "SQLITE_FULL",
        14 => "SQLITE_CANTOPEN",
        15 => "SQLITE_PROTOCOL",
        16 => "SQLITE_EMPTY",
        17 => "SQLITE_SCHEMA",
        18 => "SQLITE_TOOBIG",
        19 => "SQLITE_CONSTRAINT",
        20 => "SQLITE_MISMATCH",
        21 => "SQLITE_MISUSE",
        22 => "SQLITE_NOLFS",
        23 => "SQLITE_AUTH",
        24 => "SQLITE_FORMAT",
        25 => "SQLITE_RANGE",
        26 => "SQLITE_NOTADB",
        27 => "SQLITE_NOTICE",
        28 => "SQLITE_WARNING",
        100 => "SQLITE_ROW",
        101 => "SQLITE_DONE",
        extended::SQLITE_ERROR_MISSING_COLLSEQ => "SQLITE_ERROR_MISSING_COLLSEQ",
        extended::SQLITE_ERROR_RETRY => "SQLITE_ERROR_RETRY",
        extended::SQLITE_ERROR_SNAPSHOT => "SQLITE_ERROR_SNAPSHOT",
        extended::SQLITE_IOERR_READ => "SQLITE_IOERR_READ",
        extended::SQLITE_IOERR_SHORT_READ => "SQLITE_IOERR_SHORT_READ",
        extended::SQLITE_IOERR_WRITE => "SQLITE_IOERR_WRITE",
        extended::SQLITE_IOERR_FSYNC => "SQLITE_IOERR_FSYNC",
        extended::SQLITE_IOERR_DIR_FSYNC => "SQLITE_IOERR_DIR_FSYNC",
        extended::SQLITE_IOERR_TRUNCATE => "SQLITE_IOERR_TRUNCATE",
        extended::SQLITE_IOERR_FSTAT => "SQLITE_IOERR_FSTAT",
        extended::SQLITE_IOERR_UNLOCK => "SQLITE_IOERR_UNLOCK",
        extended::SQLITE_IOERR_RDLOCK => "SQLITE_IOERR_RDLOCK",
        extended::SQLITE_IOERR_DELETE => "SQLITE_IOERR_DELETE",
        extended::SQLITE_IOERR_BLOCKED => "SQLITE_IOERR_BLOCKED",
        extended::SQLITE_IOERR_NOMEM => "SQLITE_IOERR_NOMEM",
        extended::SQLITE_IOERR_ACCESS => "SQLITE_IOERR_ACCESS",
        extended::SQLITE_IOERR_CHECKRESERVEDLOCK => "SQLITE_IOERR_CHECKRESERVEDLOCK",
        extended::SQLITE_IOERR_LOCK => "SQLITE_IOERR_LOCK",
        extended::SQLITE_IOERR_CLOSE => "SQLITE_IOERR_CLOSE",
        extended::SQLITE_IOERR_DIR_CLOSE => "SQLITE_IOERR_DIR_CLOSE",
        extended::SQLITE_IOERR_SHMOPEN => "SQLITE_IOERR_SHMOPEN",
        extended::SQLITE_IOERR_SHMSIZE => "SQLITE_IOERR_SHMSIZE",
        extended::SQLITE_IOERR_SHMLOCK => "SQLITE_IOERR_SHMLOCK",
        extended::SQLITE_IOERR_SHMMAP => "SQLITE_IOERR_SHMMAP",
        extended::SQLITE_IOERR_SEEK => "SQLITE_IOERR_SEEK",
        extended::SQLITE_IOERR_DELETE_NOENT => "SQLITE_IOERR_DELETE_NOENT",
        extended::SQLITE_IOERR_MMAP => "SQLITE_IOERR_MMAP",
        extended::SQLITE_IOERR_GETTEMPPATH => "SQLITE_IOERR_GETTEMPPATH",
        extended::SQLITE_IOERR_CONVPATH => "SQLITE_IOERR_CONVPATH",
        extended::SQLITE_IOERR_IN_PAGE => "SQLITE_IOERR_IN_PAGE",
        extended::SQLITE_BUSY_RECOVERY => "SQLITE_BUSY_RECOVERY",
        extended::SQLITE_BUSY_SNAPSHOT => "SQLITE_BUSY_SNAPSHOT",
        extended::SQLITE_BUSY_TIMEOUT => "SQLITE_BUSY_TIMEOUT",
        extended::SQLITE_CANTOPEN_NOTEMPDIR => "SQLITE_CANTOPEN_NOTEMPDIR",
        extended::SQLITE_CANTOPEN_ISDIR => "SQLITE_CANTOPEN_ISDIR",
        extended::SQLITE_CANTOPEN_FULLPATH => "SQLITE_CANTOPEN_FULLPATH",
        extended::SQLITE_CANTOPEN_CONVPATH => "SQLITE_CANTOPEN_CONVPATH",
        extended::SQLITE_CANTOPEN_SYMLINK => "SQLITE_CANTOPEN_SYMLINK",
        extended::SQLITE_CORRUPT_VTAB => "SQLITE_CORRUPT_VTAB",
        extended::SQLITE_CORRUPT_INDEX => "SQLITE_CORRUPT_INDEX",
        extended::SQLITE_READONLY_RECOVERY => "SQLITE_READONLY_RECOVERY",
        extended::SQLITE_READONLY_CANTLOCK => "SQLITE_READONLY_CANTLOCK",
        extended::SQLITE_READONLY_ROLLBACK => "SQLITE_READONLY_ROLLBACK",
        extended::SQLITE_READONLY_DBMOVED => "SQLITE_READONLY_DBMOVED",
        extended::SQLITE_READONLY_CANTINIT => "SQLITE_READONLY_CANTINIT",
        extended::SQLITE_READONLY_DIRECTORY => "SQLITE_READONLY_DIRECTORY",
        extended::SQLITE_ABORT_ROLLBACK => "SQLITE_ABORT_ROLLBACK",
        extended::SQLITE_CONSTRAINT_CHECK => "SQLITE_CONSTRAINT_CHECK",
        extended::SQLITE_CONSTRAINT_COMMITHOOK => "SQLITE_CONSTRAINT_COMMITHOOK",
        extended::SQLITE_CONSTRAINT_FOREIGNKEY => "SQLITE_CONSTRAINT_FOREIGNKEY",
        extended::SQLITE_CONSTRAINT_NOTNULL => "SQLITE_CONSTRAINT_NOTNULL",
        extended::SQLITE_CONSTRAINT_PRIMARYKEY => "SQLITE_CONSTRAINT_PRIMARYKEY",
        extended::SQLITE_CONSTRAINT_UNIQUE => "SQLITE_CONSTRAINT_UNIQUE",
        extended::SQLITE_CONSTRAINT_ROWID => "SQLITE_CONSTRAINT_ROWID",
        extended::SQLITE_CONSTRAINT_PINNED => "SQLITE_CONSTRAINT_PINNED",
        extended::SQLITE_CONSTRAINT_DATATYPE => "SQLITE_CONSTRAINT_DATATYPE",
        extended::SQLITE_CONSTRAINT_TRIGGER => "SQLITE_CONSTRAINT_TRIGGER",
        extended::SQLITE_NOTICE_RECOVER_WAL => "SQLITE_NOTICE_RECOVER_WAL",
        extended::SQLITE_NOTICE_RECOVER_ROLLBACK => "SQLITE_NOTICE_RECOVER_ROLLBACK",
        // main.c sqlite3ErrName(): SQLITE_LOCKED_SHAREDCACHE, SQLITE_CONSTRAINT_FUNCTION,
        // SQLITE_CONSTRAINT_VTAB, SQLITE_NOTICE_RBU
        262 => "SQLITE_LOCKED_SHAREDCACHE",
        1043 => "SQLITE_CONSTRAINT_FUNCTION",
        2323 => "SQLITE_CONSTRAINT_VTAB",
        795 => "SQLITE_NOTICE_RBU",
        // (SQLITE_WARNING | (1<<8))
        284 => "SQLITE_WARNING_AUTOINDEX",
        other => match other & 0xff {
            1 => "SQLITE_ERROR",
            2 => "SQLITE_INTERNAL",
            3 => "SQLITE_PERM",
            4 => "SQLITE_ABORT",
            5 => "SQLITE_BUSY",
            6 => "SQLITE_LOCKED",
            7 => "SQLITE_NOMEM",
            8 => "SQLITE_READONLY",
            9 => "SQLITE_INTERRUPT",
            10 => "SQLITE_IOERR",
            11 => "SQLITE_CORRUPT",
            12 => "SQLITE_NOTFOUND",
            13 => "SQLITE_FULL",
            14 => "SQLITE_CANTOPEN",
            15 => "SQLITE_PROTOCOL",
            16 => "SQLITE_EMPTY",
            17 => "SQLITE_SCHEMA",
            18 => "SQLITE_TOOBIG",
            19 => "SQLITE_CONSTRAINT",
            20 => "SQLITE_MISMATCH",
            21 => "SQLITE_MISUSE",
            22 => "SQLITE_NOLFS",
            23 => "SQLITE_AUTH",
            24 => "SQLITE_FORMAT",
            25 => "SQLITE_RANGE",
            26 => "SQLITE_NOTADB",
            27 => "SQLITE_NOTICE",
            28 => "SQLITE_WARNING",
            _ => "SQLITE_ERROR",
        },
    }
}

const TESTER_TCL_PRELUDE: &str = r#"
proc execsql {sql {db db}} {
  uplevel [list $db eval $sql]
}

proc execsql_timed {sql {db db}} {
  uplevel [list $db eval $sql]
}

proc execsql_pp {sql {db db}} {
  uplevel [list $db eval $sql]
  return ""
}

proc expand_all_sql {db} {
  return ""
}

proc catchsql {sql {db db}} {
  set r [catch [list uplevel [list $db eval $sql]] msg]
  lappend r $msg
  return $r
}

proc execsql2 {sql} {
  set result {}
  db eval $sql data {
    foreach f $data(*) {
      lappend result $f $data($f)
    }
  }
  return $result
}

proc catchsql2 {sql {db db}} {
  set r [catch [list uplevel [list execsql2 $sql]] msg]
  lappend r $msg
  return $r
}

proc memdbsql {sql} {
  sqlite3 memdb :memory:
  set result [memdb eval $sql]
  memdb close
  return $result
}

proc fix_testname {varname} {
  upvar $varname testname
  if {[info exists ::testprefix] && [string is digit [string range $testname 0 0]]} {
    set testname "${::testprefix}-$testname"
  }
}

proc normalize_list {L} {
  set L2 [list]
  foreach l $L {lappend L2 $l}
  set L2
}

proc do_execsql_test {args} {
  set db db
  if {[lindex $args 0]=="-db"} {
    set db [lindex $args 1]
    set args [lrange $args 2 end]
  }
  if {[llength $args]==2} {
    foreach {testname sql} $args {}
    set result ""
  } elseif {[llength $args]==3} {
    foreach {testname sql result} $args {}
    if {[llength $result]==0} { set result "" }
  } else {
    error "wrong # args: should be \"do_execsql_test ?-db DB? testname sql ?result?\""
  }
  fix_testname testname
  uplevel do_test [list $testname] [list "execsql {$sql} $db"] [list [list {*}$result]]
}

proc do_catchsql_test {args} {
  set db db
  if {[lindex $args 0]=="-db"} {
    set db [lindex $args 1]
    set args [lrange $args 2 end]
  }
  foreach {testname sql result} $args {}
  fix_testname testname
  uplevel do_test [list $testname] [list "catchsql {$sql} $db"] [list $result]
}

proc do_timed_execsql_test {testname sql {result {}}} {
  uplevel [list do_execsql_test $testname $sql $result]
}

proc realnum_normalize {r} {
  string map {1.#INF inf Inf inf .0e e} [regsub -all {(e[+-])0+} $r {\1}]
}

proc do_realnum_test {name cmd expected} {
  uplevel [list do_test $name [subst -nocommands { realnum_normalize [ $cmd ] }] [realnum_normalize $expected]]
}

proc filepath_normalize {p} {
  set p
}

proc do_filepath_test {name cmd expected} {
  uplevel [list do_test $name $cmd $expected]
}

proc append_graph {prefix dxname cxname level} {
  upvar $dxname dx $cxname cx
  set a ""
  set x $cx($level)
  set n [llength $x]
  for {set i 0} {$i<$n} {incr i} {
    set id [lindex $x $i]
    if {$i==$n-1} {
      set p1 "`--"
      set p2 "   "
    } else {
      set p1 "|--"
      set p2 "|  "
    }
    append a $prefix$p1$dx($id)\n
    if {[info exists cx($id)]} {
      append a [append_graph "$prefix$p2" dx cx $id]
    }
  }
  return $a
}

proc query_plan_graph {sql} {
  db eval "EXPLAIN QUERY PLAN $sql" {
    set dx($id) $detail
    lappend cx($parent) $id
  }
  set a "\n  QUERY PLAN\n"
  append a [append_graph "  " dx cx 0]
  regsub -all {SUBQUERY 0x[A-F0-9]+\y} $a {SUBQUERY xxxxxx} a
  regsub -all {(MATERIALIZE|CO-ROUTINE|SUBQUERY) \d+\y} $a {\1 xxxxxx} a
  regsub -all {\((join|subquery)-\d+\)} $a {(\1-xxxxxx)} a
  return $a
}

proc do_eqp_test {name sql res} {
  if {[regexp {^\s+QUERY PLAN\n} $res]} {

    set query_plan [query_plan_graph $sql]

    if {[list {*}$query_plan]==[list {*}$res]} {
      uplevel [list do_test $name [list set {} ok] ok]
    } else {
      uplevel [list \
        do_test $name [list query_plan_graph $sql] $res
      ]
    }
  } else {
    if {[string index $res 0]!="/"} {
      set res "/*$res*/"
    }
    uplevel do_execsql_test $name [list "EXPLAIN QUERY PLAN $sql"] [list $res]
  }
}

proc do_eqp_execsql_test {name sql res1 res2} {
  if {[regexp {^\s+QUERY PLAN\n} $res1]} {

    set query_plan [query_plan_graph $sql]

    if {[list {*}$query_plan]==[list {*}$res1]} {
      uplevel [list do_test ${name}a [list set {} ok] ok]
    } else {
      uplevel [list \
        do_test ${name}a [list query_plan_graph $sql] $res1
      ]
    }
  } else {
    if {[string index $res 0]!="/"} {
      set res1 "/*$res1*/"
    }
    uplevel do_execsql_test ${name}a [list "EXPLAIN QUERY PLAN $sql"] [list $res1]
  }
  uplevel do_execsql_test ${name}b [list $sql] [list $res2]
}

proc do_select_tests {prefix args} {

  set testlist [lindex $args end]
  set switches [lrange $args 0 end-1]

  set errfmt ""
  set countonly 0
  set tclquery ""
  set repair ""

  for {set i 0} {$i < [llength $switches]} {incr i} {
    set s [lindex $switches $i]
    set n [string length $s]
    if {$n>=2 && [string equal -length $n $s "-query"]} {
      set tclquery [list execsql [lindex $switches [incr i]]]
    } elseif {$n>=2 && [string equal -length $n $s "-tclquery"]} {
      set tclquery [lindex $switches [incr i]]
    } elseif {$n>=2 && [string equal -length $n $s "-errorformat"]} {
      set errfmt [lindex $switches [incr i]]
    } elseif {$n>=2 && [string equal -length $n $s "-repair"]} {
      set repair [lindex $switches [incr i]]
    } elseif {$n>=2 && [string equal -length $n $s "-count"]} {
      set countonly 1
    } else {
      error "unknown switch: $s"
    }
  }

  if {$countonly && $errfmt!=""} {
    error "Cannot use -count and -errorformat together"
  }
  set nTestlist [llength $testlist]
  if {$nTestlist%3 || $nTestlist==0 } {
    error "SELECT test list contains [llength $testlist] elements"
  }

  eval $repair
  foreach {tn sql res} $testlist {
    if {$tclquery != ""} {
      execsql $sql
      uplevel do_test ${prefix}.$tn [list $tclquery] [list [list {*}$res]]
    } elseif {$countonly} {
      set nRow 0
      db eval $sql {incr nRow}
      uplevel do_test ${prefix}.$tn [list [list set {} $nRow]] [list $res]
    } elseif {$errfmt==""} {
      uplevel do_execsql_test ${prefix}.${tn} [list $sql] [list [list {*}$res]]
    } else {
      set res [list 1 [string trim [format $errfmt {*}$res]]]
      uplevel do_catchsql_test ${prefix}.${tn} [list $sql] [list $res]
    }
    eval $repair
  }

}

proc integrity_check {name {db db}} {
  ifcapable integrityck {
    do_test $name [list execsql {PRAGMA integrity_check} $db] {ok}
  }
}

proc forcedelete {args} {
  foreach f $args {
    file delete -force -- $f
  }
}

proc delete_file {args} {
  foreach f $args {
    file delete -force -- $f
  }
}

proc copy_file {from to} {
  file copy -force -- $from $to
}

proc forcecopy {from to} {
  file copy -force -- $from $to
}

proc db_save {} {
  foreach f [glob -nocomplain sv_test.db*] { forcedelete $f }
  foreach f [glob -nocomplain test.db*] {
    forcecopy $f "sv_$f"
  }
}

proc db_save_and_close {} {
  db_save
  catch { db close }
  return ""
}

proc db_restore {} {
  foreach f [glob -nocomplain test.db*] { forcedelete $f }
  foreach f2 [glob -nocomplain sv_test.db*] {
    set f [string range $f2 3 end]
    forcecopy $f2 $f
  }
}

proc db_restore_and_reopen {{dbfile test.db}} {
  catch { db close }
  db_restore
  sqlite3 db $dbfile
}

proc db_delete_and_reopen {{file test.db}} {
  catch { db close }
  foreach f [glob -nocomplain test.db*] { forcedelete $f }
  sqlite3 db $file
}

# (tester.tcl procs, verbatim; verbose without a -verbose command line option is 0)
proc verbose {} {
  if {[info exists ::cmdlinearg(verbose)]} { return $::cmdlinearg(verbose) }
  return 0
}

proc output1 {args} {
  set v [verbose]
  if {$v==1} {
    uplevel output2 $args
  } elseif {$v==2} {
    uplevel puts [lrange $args 0 end-1] $::G(output_fd) [lrange $args end end]
  }
}

proc output2 {args} {
  set nArg [llength $args]
  uplevel puts $args
}

# (tester.tcl: speed_trial and friends, verbatim)
proc speed_trial {name numstmt units sql} {
  output2 -nonewline [format {%-21.21s } $name...]
  flush stdout
  set speed [time {sqlite3_exec_nr db $sql}]
  set tm [lindex $speed 0]
  if {$tm == 0} {
    set rate [format %20s "many"]
  } else {
    set rate [format %20.5f [expr {1000000.0*$numstmt/$tm}]]
  }
  set u2 $units/s
  output2 [format {%12d uS %s %s} $tm $rate $u2]
  global total_time
  set total_time [expr {$total_time+$tm}]
  lappend ::speed_trial_times $name $tm
}
proc speed_trial_tcl {name numstmt units script} {
  output2 -nonewline [format {%-21.21s } $name...]
  flush stdout
  set speed [time {eval $script}]
  set tm [lindex $speed 0]
  if {$tm == 0} {
    set rate [format %20s "many"]
  } else {
    set rate [format %20.5f [expr {1000000.0*$numstmt/$tm}]]
  }
  set u2 $units/s
  output2 [format {%12d uS %s %s} $tm $rate $u2]
  global total_time
  set total_time [expr {$total_time+$tm}]
  lappend ::speed_trial_times $name $tm
}
proc speed_trial_init {name} {
  global total_time
  set total_time 0
  set ::speed_trial_times [list]
  sqlite3 versdb :memory:
  set vers [versdb one {SELECT sqlite_source_id()}]
  versdb close
  output2 "SQLite $vers"
}
proc speed_trial_summary {name} {
  global total_time
  output2 [format {%-21.21s %12d uS TOTAL} $name $total_time]
}

proc output2_if_no_verbose {args} {
  set v [verbose]
  if {$v==0} {
    uplevel output2 $args
  } elseif {$v==2} {
    uplevel puts [lrange $args 0 end-1] stdout [lrange $args end end]
  }
}

proc is_relative_file { file } {
  return [expr {[file pathtype $file] != "absolute"}]
}

proc test_pwd { args } {
  if {[llength $args] > 0} {
    set suffix1 [lindex $args 0]
    if {[llength $args] > 1} {
      set suffix2 [lindex $args 1]
    } else {
      set suffix2 $suffix1
    }
  } else {
    set suffix1 ""; set suffix2 ""
  }
  ifcapable curdir {
    return "[get_pwd]$suffix1"
  } else {
    return $suffix2
  }
}

proc sql36231 {sql} {
  set B [hexio_read test.db 92 8]
  set A [hexio_read test.db 28 4]
  sqlite3 db36231 test.db
  catch { db36231 func a_string a_string }
  execsql $sql db36231
  db36231 close
  hexio_write test.db 28 $A
  hexio_write test.db 92 $B
  return ""
}

proc explain {sql {db db}} {
  output2 ""
  output2 "addr  opcode        p1      p2      p3      p4               p5  #"
  output2 "----  ------------  ------  ------  ------  ---------------  --  -"
  $db eval "explain $sql" {} {
    output2 [format {%-4d  %-12.12s  %-6d  %-6d  %-6d  % -17s %s  %s} \
      $addr $opcode $p1 $p2 $p3 $p4 $p5 $comment
    ]
  }
}

proc explain_i {sql {db db}} {
  output2 ""
  output2 "addr  opcode        p1      p2      p3      p4                p5  #"
  output2 "----  ------------  ------  ------  ------  ----------------  --  -"


  # Set up colors for the different opcodes. Scheme is as follows:
  #
  #   Red:   Opcodes that write to a b-tree.
  #   Blue:  Opcodes that reposition or seek a cursor. 
  #   Green: The ResultRow opcode.
  #
  if { [catch {fconfigure stdout -mode}]==0 } {
    set R "\033\[31;1m"        ;# Red fg
    set G "\033\[32;1m"        ;# Green fg
    set B "\033\[34;1m"        ;# Red fg
    set D "\033\[39;0m"        ;# Default fg
  } else {
    set R ""
    set G ""
    set B ""
    set D ""
  }
  foreach opcode {
      Seek SeekGE SeekGT SeekLE SeekLT NotFound Last Rewind
      NoConflict Next Prev VNext VPrev VFilter
      SorterSort SorterNext NextIfOpen
  } {
    set color($opcode) $B
  }
  foreach opcode {ResultRow} {
    set color($opcode) $G
  }
  foreach opcode {IdxInsert Insert Delete IdxDelete} {
    set color($opcode) $R
  }

  set bSeenGoto 0
  $db eval "explain $sql" {} {
    set x($addr) 0
    set op($addr) $opcode

    if {$opcode == "Goto" && ($bSeenGoto==0 || ($p2 > $addr+10))} {
      set linebreak($p2) 1
      set bSeenGoto 1
    }

    if {$opcode=="Once"} {
      for {set i $addr} {$i<$p2} {incr i} {
        set star($i) $addr
      }
    }

    if {$opcode=="Next"  || $opcode=="Prev" 
     || $opcode=="VNext" || $opcode=="VPrev"
     || $opcode=="SorterNext" || $opcode=="NextIfOpen"
    } {
      for {set i $p2} {$i<$addr} {incr i} {
        incr x($i) 2
      }
    }

    if {$opcode == "Goto" && $p2<$addr && $op($p2)=="Yield"} {
      for {set i [expr $p2+1]} {$i<$addr} {incr i} {
        incr x($i) 2
      }
    }

    if {$opcode == "Halt" && $comment == "End of coroutine"} {
      set linebreak([expr $addr+1]) 1
    }
  }

  $db eval "explain $sql" {} {
    if {[info exists linebreak($addr)]} {
      output2 ""
    }
    set I [string repeat " " $x($addr)]

    if {[info exists star($addr)]} {
      set ii [expr $x($star($addr))]
      append I "  "
      set I [string replace $I $ii $ii *]
    }

    set col ""
    catch { set col $color($opcode) }

    output2 [format {%-4d  %s%s%-12.12s%s  %-6d  %-6d  %-6d  % -17s %s  %s} \
      $addr $I $col $opcode $D $p1 $p2 $p3 $p4 $p5 $comment
    ]
  }
  output2 "----  ------------  ------  ------  ------  ----------------  --  -"
}

proc dumpbytes {s} {
  set r ""
  for {set i 0} {$i < [string length $s]} {incr i} {
    if {$i > 0} {append r " "}
    append r [format %02X [scan [string index $s $i] %c]]
  }
  return $r
}

proc drop_all_tables {{db db}} {
  ifcapable trigger&&foreignkey {
    set pk [$db one "PRAGMA foreign_keys"]
    $db eval "PRAGMA foreign_keys = OFF"
  }
  foreach {idx name file} [db eval {PRAGMA database_list}] {
    if {$idx==1} {
      set master sqlite_temp_master
    } else {
      set master $name.sqlite_master
    }
    foreach {t type} [$db eval "
      SELECT name, type FROM $master
      WHERE type IN('table', 'view') AND name NOT LIKE 'sqliteX_%' ESCAPE 'X'
    "] {
      $db eval "DROP $type \"$t\""
    }
  }
  ifcapable trigger&&foreignkey {
    $db eval "PRAGMA foreign_keys = $pk"
  }
}

proc delete_all_data {} {
  db eval {SELECT tbl_name AS t FROM sqlite_master WHERE type = 'table'} {
    db eval "DELETE FROM '[string map {' ''} $t]'"
  }
}

proc sql_uses_stmt {db sql} {
  set stmt [sqlite3_prepare $db $sql -1 dummy]
  set uses [uses_stmt_journal $stmt]
  sqlite3_finalize $stmt
  return $uses
}

proc stepsql {dbptr sql} {
  set sql [string trim $sql]
  set r 0
  while {[string length $sql]>0} {
    if {[catch {sqlite3_prepare $dbptr $sql -1 sqltail} vm]} {
      return [list 1 $vm]
    }
    set sql [string trim $sqltail]
#    while {[sqlite_step $vm N VAL COL]=="SQLITE_ROW"} {
#      foreach v $VAL {lappend r $v}
#    }
    while {[sqlite3_step $vm]=="SQLITE_ROW"} {
      for {set i 0} {$i<[sqlite3_data_count $vm]} {incr i} {
        lappend r [sqlite3_column_text $vm $i]
      }
    }
    if {[catch {sqlite3_finalize $vm} errmsg]} {
      return [list 1 $errmsg]
    }
  }
  return $r
}

proc permutation {} { return "" }
proc presql {} { return "" }
proc get_pwd {} { pwd }
proc flush_async_queue {} {}
proc isquick {} { return 0 }
proc omit_test {args} {}
proc warning {args} {}
proc verify_ex_errcode {name expected {db db}} {
  do_test $name [list sqlite3_extended_errcode $db] $expected
}

proc do_not_use_codec {} {
  set ::do_not_use_codec 1
  reset_db
}
proc nonzero_reserved_bytes {} { return [sqlite3 -has-codec] }
proc wal_is_wal_mode {} {
  expr {[permutation] eq "wal"}
}
proc wal_set_journal_mode {{db db}} {
  if { [wal_is_wal_mode] } {
    $db eval "PRAGMA journal_mode = WAL"
  }
}
proc wal_check_journal_mode {testname {db db}} {
  if { [wal_is_wal_mode] } {
    $db eval { SELECT * FROM sqlite_master }
    do_test $testname [list $db eval "PRAGMA main.journal_mode"] {wal}
  }
}
proc wal_is_capable {} {
  ifcapable !wal { return 0 }
  if {[permutation]=="journaltest"} { return 0 }
  return 1
}

proc explain_no_trace {sql} {
  set tr [db eval "EXPLAIN $sql"]
  return [lrange $tr 7 end]
}

proc do_vmstep_test {tn sql nstep {res {}}} {
  uplevel [list do_execsql_test $tn.0 $sql $res]

  set vmstep [db status vmstep]
  if {[string range $nstep 0 0]=="+"} {
    set body "if {$vmstep<$nstep} {
      error \"got $vmstep, expected more than [string range $nstep 1 end]\"
    }"
  } else {
    set body "if {$vmstep>$nstep} {
      error \"got $vmstep, expected less than $nstep\"
    }"
  }

  # set name "$tn.vmstep=$vmstep,expect=$nstep"
  set name "$tn.1"
  uplevel [list do_test $name $body {}]
}

proc drop_all_indexes {{db db}} {
  set L [$db eval {
    SELECT name FROM sqlite_master WHERE type='index' AND sql LIKE 'create%'
  }]
  foreach idx $L { $db eval "DROP INDEX $idx" }
}

proc cksum {{db db}} {
  set txt [$db eval {
      SELECT name, type, sql FROM sqlite_master order by name
  }]\n
  foreach tbl [$db eval {
      SELECT name FROM sqlite_master WHERE type='table' order by name
  }] {
    append txt [$db eval "SELECT * FROM $tbl"]\n
  }
  foreach prag {default_synchronous default_cache_size} {
    append txt $prag-[$db eval "PRAGMA $prag"]\n
  }
  set cksum [string length $txt]-[md5 $txt]
  # puts $cksum-[file size test.db]
  return $cksum
}

proc allcksum {{db db}} {
  set ret [list]
  ifcapable tempdb {
    set sql {
      SELECT name FROM sqlite_master WHERE type = 'table' UNION
      SELECT name FROM sqlite_temp_master WHERE type = 'table' UNION
      SELECT 'sqlite_master' UNION
      SELECT 'sqlite_temp_master' ORDER BY 1
    }
  } else {
    set sql {
      SELECT name FROM sqlite_master WHERE type = 'table' UNION
      SELECT 'sqlite_master' ORDER BY 1
    }
  }
  set tbllist [$db eval $sql]
  set txt {}
  foreach tbl $tbllist {
    append txt [$db eval "SELECT * FROM $tbl"]
  }
  foreach prag {default_cache_size} {
    append txt $prag-[$db eval "PRAGMA $prag"]\n
  }
  # puts txt=$txt
  return [md5 $txt]
}

proc dbcksum {db dbname} {
  if {$dbname=="temp"} {
    set master sqlite_temp_master
  } else {
    set master $dbname.sqlite_master
  }
  set alltab [$db eval "SELECT name FROM $master WHERE type='table'"]
  set txt [$db eval "SELECT * FROM $master"]\n
  foreach tab $alltab {
    append txt [$db eval "SELECT * FROM $dbname.$tab"]\n
  }
  return [md5 $txt]
}

proc test_set_config_pagecache {sz nPg} {
  catch {db close}
  catch {db2 close}
  catch {db3 close}
  sqlite3_shutdown
  set ::old_pagecache_config [sqlite3_config_pagecache $sz $nPg]
  sqlite3_initialize
  autoinstall_test_functions
  reset_db
}

proc test_restore_config_pagecache {} {
  catch {db close}
  catch {db2 close}
  catch {db3 close}
  sqlite3_shutdown
  if {[info exists ::old_pagecache_config]} {
    eval sqlite3_config_pagecache $::old_pagecache_config
    unset ::old_pagecache_config
  }
  sqlite3_initialize
  autoinstall_test_functions
  sqlite3 db test.db
}

# Run fault types explicitly installed by a test through FAULTSIM. Allocator
# fault types are unavailable until the corresponding injection hooks exist.
proc do_faultsim_test {name args} {
  array set opts {-start 1 -end 0 -prep {} -body {} -test {} -install {} -uninstall {}}
  set opts(-faults) [expr {[array exists ::FAULTSIM] ? [array names ::FAULTSIM] : {}}]
  array set opts $args
  set faults {}
  if {[array exists ::FAULTSIM]} {
    foreach pattern $opts(-faults) {
      set faults [concat $faults [array names ::FAULTSIM $pattern]]
    }
  }
  if {[llength $faults]==0} {
    # No injectable fault of these types (allocator faults): C's loop ends with an
    # iteration that injects nothing, so the connection and the database are left as
    # -prep and an undisturbed -body leave them.
    # (a step that needs a fixture command this harness lacks does not stop the script)
    catch $opts(-install)
    set iFail 1
    if {[catch $opts(-prep)]==0} {
      set rc [catch $opts(-body) result]
      proc fixture_faultsim_result {testrc testresult testnfail testerrlist} $opts(-test)
      catch {fixture_faultsim_result $rc $result 0 {}}
    }
    catch $opts(-uninstall)
    return
  }
  foreach method [lsort -unique $faults] {
    array unset hook
    array set hook {-injectinstall {} -injectuninstall {} -injecterrlist {}}
    array set hook $::FAULTSIM($method)
    proc fixture_faultsim_result {testrc testresult testnfail testerrlist} $opts(-test)
    eval $hook(-injectinstall)
    eval $opts(-install)
    # (iFail: the loop variable of malloc_common.tcl's do_one_faultsim_test, visible to -prep)
    for {set iFail $opts(-start)} {$opts(-end)==0 || $iFail<=$opts(-end)} {incr iFail} {
      set trial $iFail
      eval $opts(-prep)
      eval $hook(-injectstart) $iFail
      set rc [catch $opts(-body) result]
      set hits [eval $hook(-injectstop)]
      set check [list fixture_faultsim_result $rc $result $hits $hook(-injecterrlist)]
      set checkrc [catch $check message]
      if {$checkrc==0} { set message ok }
      do_test $name-$method.$iFail [list list $checkrc $message] {0 ok}
      if {$hits==0} { break }
    }
    eval $opts(-uninstall)
    eval $hook(-injectuninstall)
  }
}

proc faultsim_test_result {args} {
  upvar 1 testrc rc testresult result testnfail hits testerrlist injected_errors
  set outcome [list $rc $result]
  set allowed [concat $args $injected_errors]
  if {($hits==0 && $outcome != [lindex $allowed 0]) || [lsearch -exact $allowed $outcome]<0} {
    error "nfail=$hits rc=$rc result=$result list=$allowed"
  }
}

# malloc_common.tcl:300 faultsim_test_result_int_strict
proc faultsim_test_result_strict {args} {
  upvar 1 testrc rc testresult result testnfail hits testerrlist injected_errors
  set outcome [list $rc $result]
  set allowed [concat $args $injected_errors]
  set nFail [expr {$hits - $::oom_nbenign}]
  set idx [lsearch -exact $allowed $outcome]
  if {($nFail==0 && $idx!=0) || ($nFail>0 && $idx<=0)} {
    error "nfail=$nFail nbenign=$::oom_nbenign rc=$rc result=$result list=$allowed"
  }
}

# malloc_common.tcl: the allocator fault types (the budgeted allocation points of the port)
set ::MEMDEBUG 1
set ::oom_nbenign 0
set ::FAULTSIM(oom-transient) [list          \
  -injectstart   {oom_injectstart 0}       \
  -injectstop    oom_injectstop            \
  -injecterrlist {{1 {out of memory}}}     \
]
set ::FAULTSIM(oom-persistent) [list         \
  -injectstart {oom_injectstart 1000000}   \
  -injectstop oom_injectstop               \
  -injecterrlist {{1 {out of memory}}}     \
]
proc oom_injectstart {nRepeat iFail} {
  sqlite3_memdebug_fail [expr $iFail-1] -repeat $nRepeat
}
proc oom_injectstop {} {
  set nFail [sqlite3_memdebug_fail -1 -benigncnt ::oom_nbenign]
  set nFail
}

# The fault loop of do_malloc_test is not run (no allocation point fails here), but its
# visible side effect is kept: every iteration starts from a fresh test.db (malloc_common.tcl
# "Remove all traces of database files test.db and test2.db"), so later tests of the file see
# an empty database.
# tester.tcl crashsql (the child runs crash.tcl in a new testfixture)
proc crashsql {args} {

  set blocksize ""
  set crashdelay 1
  set prngseed 0
  set opendb { sqlite3 db test.db -vfs crash }
  set tclbody {}
  set crashfile ""
  set dc ""
  set dfltvfs 0
  set sql [lindex $args end]

  for {set ii 0} {$ii < [llength $args]-1} {incr ii 2} {
    set z [lindex $args $ii]
    set n [string length $z]
    set z2 [lindex $args [expr $ii+1]]

    if     {$n>1 && [string first $z -delay]==0}     {set crashdelay $z2} \
    elseif {$n>1 && [string first $z -opendb]==0}    {set opendb $z2} \
    elseif {$n>1 && [string first $z -seed]==0}      {set prngseed $z2} \
    elseif {$n>1 && [string first $z -file]==0}      {set crashfile $z2}  \
    elseif {$n>1 && [string first $z -tclbody]==0}   {set tclbody $z2}  \
    elseif {$n>1 && [string first $z -blocksize]==0} {set blocksize "-s $z2" } \
    elseif {$n>1 && [string first $z -characteristics]==0} {set dc "-c {$z2}" }\
    elseif {$n>1 && [string first $z -dfltvfs]==0} {set dfltvfs $z2 }\
    else   { error "Unrecognized option: $z" }
  }

  if {$crashfile eq ""} {
    error "Compulsory option -file missing"
  }

  # $crashfile gets compared to the native filename in
  # cfSync(), which can be different then what TCL uses by
  # default, so here we force it to the "nativename" format.
  set cfile [string map {\\ \\\\} [file nativename [file join [get_pwd] $crashfile]]]

  set f [open crash.tcl w]
  puts $f "sqlite3_initialize ; sqlite3_shutdown"
  puts $f "catch { install_malloc_faultsim 1 }"
  puts $f "sqlite3_crash_enable 1 $dfltvfs"
  puts $f "sqlite3_crashparams $blocksize $dc $crashdelay $cfile"
  puts $f "sqlite3_test_control_pending_byte $::sqlite_pending_byte"
  puts $f "autoinstall_test_functions"

  # This block sets the cache size of the main database to 10
  # pages. This is done in case the build is configured to omit
  # "PRAGMA cache_size".
  if {$opendb!=""} {
    puts $f $opendb 
    puts $f {db eval {SELECT * FROM sqlite_master;}}
    puts $f {set bt [btree_from_db db]}
    puts $f {btree_set_cache_size $bt 10}
  }

  if {$prngseed} {
    set seed [expr {$prngseed%10007+1}]
    # puts seed=$seed
    puts $f "db eval {SELECT randomblob($seed)}"
  }

  if {[string length $tclbody]>0} {
    puts $f $tclbody
  }
  if {[string length $sql]>0} {
    puts $f "db eval {"
    puts $f   "$sql"
    puts $f "}"
  }
  close $f
  set r [catch {
    exec [info nameofexec] crash.tcl >@stdout 2>@stdout
  } msg]

  # Windows/ActiveState TCL returns a slightly different
  # error message.  We map that to the expected message
  # so that we don't have to change all of the test
  # cases.
  if {$::tcl_platform(platform) eq "windows"} {
    if {$msg=="child killed: unknown signal"} {
      set msg "child process exited abnormally"
    }
  }
  if {$r && [string match {*ERROR: LeakSanitizer*} $msg]} {
    set msg "child process exited abnormally"
  }

  lappend r $msg
}

proc crash_on_write {args} {

  set nArg [llength $args]
  if {$nArg<2 || $nArg%2} {
    error "bad args: $args"
  }
  set zSql [lindex $args end]
  set nDelay [lindex $args end-1]

  set devchar {}
  for {set ii 0} {$ii < $nArg-2} {incr ii 2} {
    set opt [lindex $args $ii]
    switch -- [lindex $args $ii] {
      -devchar {
        set devchar [lindex $args [expr $ii+1]]
      }

      default { error "unrecognized option: $opt" }
    }
  }

  set f [open crash.tcl w]
  puts $f "sqlite3_crash_on_write $nDelay"
  puts $f "sqlite3_test_control_pending_byte $::sqlite_pending_byte"
  puts $f "sqlite3 db test.db -vfs writecrash"
  puts $f "db eval {$zSql}"
  puts $f "set {} {}"

  close $f
  set r [catch {
    exec [info nameofexec] crash.tcl >@stdout
  } msg]

  # Windows/ActiveState TCL returns a slightly different
  # error message.  We map that to the expected message
  # so that we don't have to change all of the test
  # cases.
  if {$::tcl_platform(platform) eq "windows"} {
    if {$msg=="child killed: unknown signal"} {
      set msg "child process exited abnormally"
    }
  }

  lappend r $msg
}

proc do_select_test {name sql result} {
  uplevel [list doPassiveTest 0 $name $sql [list 0 [list {*}$result]]]
}

proc do_restart_select_test {name sql result} {
  uplevel [list doPassiveTest 1 $name $sql [list 0 $result]]
}

proc do_error_test {name sql error} {
  uplevel [list doPassiveTest 0 $name $sql [list 1 $error]]
}

proc doPassiveTest {isRestart name sql catchres} {
  if {![info exists ::DO_MALLOC_TEST]} { set ::DO_MALLOC_TEST 1 }

  if {[info exists ::testprefix] 
   && [string is integer [string range $name 0 0]]
  } {
    set name $::testprefix.$name
  }

  switch $::DO_MALLOC_TEST {
    0 { # No malloc failures.
      do_test $name [list set {} [uplevel [list catchsql $sql]]] $catchres
      return
    }
    1 { # Simulate transient failures.
      set nRepeat 1
      set zName "transient"
      set nStartLimit 100000
      set nBackup 1
    }
    2 { # Simulate persistent failures.
      set nRepeat 1
      set zName "persistent"
      set nStartLimit 100000
      set nBackup 1
    }
    3 { # Simulate transient failures with extra brute force.
      set nRepeat 100000
      set zName "ridiculous"
      set nStartLimit 1
      set nBackup 10
    }
  }

  # The set of acceptable results from running [catchsql $sql].
  #
  set answers [list {1 {out of memory}} $catchres]
  set str [join $answers " OR "]

  set nFail 1
  for {set iLimit $nStartLimit} {$nFail} {incr iLimit} {
    for {set iFail 1} {$nFail && $iFail<=$iLimit} {incr iFail} {
      for {set iTest 0} {$iTest<$nBackup && ($iFail-$iTest)>0} {incr iTest} {

        if {$isRestart} { sqlite3 db test.db }

        sqlite3_memdebug_fail [expr $iFail-$iTest] -repeat $nRepeat
        set res [uplevel [list catchsql $sql]]
        if {[lsearch -exact $answers $res]>=0} { set res $str }
        set testname "$name.$zName.$iFail"
        do_test "$name.$zName.$iLimit.$iFail" [list set {} $res] $str

        set nFail [sqlite3_memdebug_fail -1 -benigncnt nBenign]
      }
    }
  }
}

proc do_write_test {name tbl sql} {
  if {![info exists ::DO_MALLOC_TEST]} { set ::DO_MALLOC_TEST 1 }

  # Figure out an statement to get a checksum for table $tbl.
  db eval "SELECT * FROM $tbl" V break
  set cksumsql "SELECT md5sum([join [concat rowid $V(*)] ,]) FROM $tbl"

  # Calculate the initial table checksum.
  set cksum1 [db one $cksumsql]

  if {$::DO_MALLOC_TEST } {
    set answers [list {1 {out of memory}} {0 {}}]
    if {$::DO_MALLOC_TEST==1} {
      set modes {100000 persistent}
    } else {
      set modes {1 transient}
    }
  } else {
    set answers [list {0 {}}]
    set modes [list 0 nofail]
  }
  set str [join $answers " OR "]

  foreach {nRepeat zName} $modes {
    for {set iFail 1} 1 {incr iFail} {
      if {$::DO_MALLOC_TEST} {sqlite3_memdebug_fail $iFail -repeat $nRepeat}

      set res [uplevel [list catchsql $sql]]
      set nFail [sqlite3_memdebug_fail -1 -benigncnt nBenign]
      if {$nFail==0} {
        do_test $name.$zName.$iFail [list set {} $res] {0 {}}
        return
      } else {
        if {[lsearch $answers $res]>=0} {
          set res $str
        }
        do_test $name.$zName.$iFail [list set {} $res] $str
        set cksum2 [db one $cksumsql]
        if {$cksum1 != $cksum2} return
      }
    }
  }
}

proc do_malloc_test {args} {
  catch {db close}
  catch {db2 close}
  forcedelete test.db test.db-journal test.db-wal test2.db test2.db-journal test2.db-wal
  catch { sqlite3 db test.db }
  if {[info commands db] ne ""} { sqlite3_extended_result_codes db 1 }
}
# Sweep the supported native VFS operations for ordinary SQL. Only a hit at
# an actual fault boundary earns a case. A clean no-hit attempt stops the sweep.
proc fixture_ioerr_disarm {} {
  set ::sqlite_io_error_persist 0
  set ::sqlite_io_error_pending 0
  set ::sqlite_io_error_hit 0
  set ::sqlite_io_error_hardhit 0
}

proc fixture_ioerr_sweep {testname settings} {
  array set opts $settings
  for {set n $opts(-start)} {$opts(-count) > 0} {incr n} {
    incr opts(-count) -1
    if {[lsearch -exact $opts(-exclude) $n] >= 0} { continue }
    set ::TN $n
    catch {db close}
    catch {db2 close}
    forcedelete test.db test.db-journal test.db-wal test.db-shm
    forcedelete test2.db test2.db-journal test2.db-wal test2.db-shm
    sqlite3 db test.db
    set ::DB [sqlite3_connection_pointer db]
    sqlite3_extended_result_codes $::DB $opts(-erc)
    eval $opts(-tclprep)
    if {$opts(-sqlprep) ne {}} {db eval $opts(-sqlprep)}
    set ::sqlite_io_error_pending $n
    set ::sqlite_io_error_persist $opts(-persist)
    set failed [catch {
      eval $opts(-tclbody)
      if {$opts(-sqlbody) ne {}} {db eval $opts(-sqlbody)}
    } message]
    set hits $::sqlite_io_error_hit
    set hardhits $::sqlite_io_error_hardhit
    fixture_ioerr_disarm
    if {$opts(-cleanup) ne {}} {eval $opts(-cleanup)}
    if {$hits == 0} {
      if {$failed} {error "$testname.$n failed without an injected I/O error: $message"}
      break
    }
    set accepted [expr {$failed == 1 || ($failed == 0 && $hardhits == 0)}]
    do_test $testname.$n.3 [list set result $accepted] 1
  }
}

# (tester.tcl)
proc do_ioerr_test {testname args} {

  set ::ioerropts(-start) 1
  set ::ioerropts(-cksum) 0
  set ::ioerropts(-erc) 0
  set ::ioerropts(-count) 100000000
  set ::ioerropts(-persist) 1
  set ::ioerropts(-ckrefcount) 0
  set ::ioerropts(-restoreprng) 1
  array set ::ioerropts $args

  # TEMPORARY: For 3.5.9, disable testing of extended result codes. There are
  # a couple of obscure IO errors that do not return them.
  set ::ioerropts(-erc) 0

  # Create a single TCL script from the TCL and SQL specified
  # as the body of the test.
  set ::ioerrorbody {}
  if {[info exists ::ioerropts(-tclbody)]} {
    append ::ioerrorbody "$::ioerropts(-tclbody)\n"
  }
  if {[info exists ::ioerropts(-sqlbody)]} {
    append ::ioerrorbody "db eval {$::ioerropts(-sqlbody)}"
  }

  save_prng_state
  if {$::ioerropts(-cksum)} {
    run_ioerr_prep
    eval $::ioerrorbody
    set ::goodcksum [cksum]
  }

  set ::go 1
  #reset_prng_state
  for {set n $::ioerropts(-start)} {$::go} {incr n} {
    set ::TN $n
    incr ::ioerropts(-count) -1
    if {$::ioerropts(-count)<0} break

    # Skip this IO error if it was specified with the "-exclude" option.
    if {[info exists ::ioerropts(-exclude)]} {
      if {[lsearch $::ioerropts(-exclude) $n]!=-1} continue
    }
    if {$::ioerropts(-restoreprng)} {
      restore_prng_state
    }

    # Delete the files test.db and test2.db, then execute the TCL and
    # SQL (in that order) to prepare for the test case.
    do_test $testname.$n.1 {
      run_ioerr_prep
    } {0}

    # Read the 'checksum' of the database.
    if {$::ioerropts(-cksum)} {
      set ::checksum [cksum]
    }

    # Set the Nth IO error to fail.
    do_test $testname.$n.2 [subst {
      set ::sqlite_io_error_persist $::ioerropts(-persist)
      set ::sqlite_io_error_pending $n
    }] $n

    # Execute the TCL script created for the body of this test. If
    # at least N IO operations performed by SQLite as a result of
    # the script, the Nth will fail.
    do_test $testname.$n.3 {
      set ::sqlite_io_error_hit 0
      set ::sqlite_io_error_hardhit 0
      set r [catch $::ioerrorbody msg]
      set ::errseen $r
      if {[info commands db]!=""} {
        set rc [sqlite3_errcode db]
        if {$::ioerropts(-erc)} {
          # If we are in extended result code mode, make sure all of the
          # IOERRs we get back really do have their extended code values.
          # If an extended result code is returned, the sqlite3_errcode
          # TCLcommand will return a string of the form:  SQLITE_IOERR+nnnn
          # where nnnn is a number
          if {[regexp {^SQLITE_IOERR} $rc] && ![regexp {IOERR\+\d} $rc]} {
            return $rc
          }
        } else {
          # If we are not in extended result code mode, make sure no
          # extended error codes are returned.
          if {[regexp {\+\d} $rc]} {
            return $rc
          }
        }
      }
      # The test repeats as long as $::go is non-zero.  $::go starts out
      # as 1.  When a test runs to completion without hitting an I/O
      # error, that means there is no point in continuing with this test
      # case so set $::go to zero.
      #
      if {$::sqlite_io_error_pending>0} {
        set ::go 0
        set q 0
        set ::sqlite_io_error_pending 0
      } else {
        set q 1
      }

      set s [expr $::sqlite_io_error_hit==0]
      if {$::sqlite_io_error_hit>$::sqlite_io_error_hardhit && $r==0} {
        set r 1
      }
      set ::sqlite_io_error_hit 0

      # One of two things must have happened. either
      #   1.  We never hit the IO error and the SQL returned OK
      #   2.  An IO error was hit and the SQL failed
      #
      #puts "s=$s r=$r q=$q"
      expr { ($s && !$r && !$q) || (!$s && $r && $q) }
    } {1}

    set ::sqlite_io_error_hit 0
    set ::sqlite_io_error_pending 0

    # Check that no page references were leaked. There should be
    # a single reference if there is still an active transaction,
    # or zero otherwise.
    #
    # UPDATE: If the IO error occurs after a 'BEGIN' but before any
    # locks are established on database files (i.e. if the error
    # occurs while attempting to detect a hot-journal file), then
    # there may 0 page references and an active transaction according
    # to [sqlite3_get_autocommit].
    #
    if {$::go && $::sqlite_io_error_hardhit && $::ioerropts(-ckrefcount)} {
      do_test $testname.$n.4 {
        set bt [btree_from_db db]
        db_enter db
        array set stats [btree_pager_stats $bt]
        db_leave db
        set nRef $stats(ref)
        expr {$nRef == 0 || ([sqlite3_get_autocommit db]==0 && $nRef == 1)}
      } {1}
    }

    # If there is an open database handle and no open transaction,
    # and the pager is not running in exclusive-locking mode,
    # check that the pager is in "unlocked" state. Theoretically,
    # if a call to xUnlock() failed due to an IO error the underlying
    # file may still be locked.
    #
    ifcapable pragma {
      if { [info commands db] ne ""
        && $::ioerropts(-ckrefcount)
        && [db one {pragma locking_mode}] eq "normal"
        && [sqlite3_get_autocommit db]
      } {
        do_test $testname.$n.5 {
          set bt [btree_from_db db]
          db_enter db
          array set stats [btree_pager_stats $bt]
          db_leave db
          set stats(state)
        } 0
      }
    }

    # If an IO error occurred, then the checksum of the database should
    # be the same as before the script that caused the IO error was run.
    #
    if {$::go && $::sqlite_io_error_hardhit && $::ioerropts(-cksum)} {
      do_test $testname.$n.6 {
        catch {db close}
        catch {db2 close}
        set ::DB [sqlite3 db test.db; sqlite3_connection_pointer db]
        set nowcksum [cksum]
        set res [expr {$nowcksum==$::checksum || $nowcksum==$::goodcksum}]
        if {$res==0} {
          output2 "now=$nowcksum"
          output2 "the=$::checksum"
          output2 "fwd=$::goodcksum"
        }
        set res
      } 1
    }

    set ::sqlite_io_error_hardhit 0
    set ::sqlite_io_error_pending 0
    if {[info exists ::ioerropts(-cleanup)]} {
      catch $::ioerropts(-cleanup)
    }
  }
  set ::sqlite_io_error_pending 0
  set ::sqlite_io_error_persist 0
  unset ::ioerropts
}
proc run_ioerr_prep {} {
  set ::sqlite_io_error_pending 0
  catch {db close}
  catch {db2 close}
  catch {forcedelete test.db}
  catch {forcedelete test.db-journal}
  catch {forcedelete test2.db}
  catch {forcedelete test2.db-journal}
  set ::DB [sqlite3 db test.db; sqlite3_connection_pointer db]
  sqlite3_extended_result_codes $::DB $::ioerropts(-erc)
  if {[info exists ::ioerropts(-tclprep)]} {
    eval $::ioerropts(-tclprep)
  }
  if {[info exists ::ioerropts(-sqlprep)]} {
    execsql $::ioerropts(-sqlprep)
  }
  expr 0
}

proc faultsim_save {args} { uplevel [linsert $args 0 db_save] }
proc faultsim_save_and_close {args} { uplevel [linsert $args 0 db_save_and_close] }
proc faultsim_restore {args} { uplevel [linsert $args 0 db_restore] }
proc faultsim_restore_and_reopen {args} {
  uplevel [linsert $args 0 db_restore_and_reopen]
  sqlite3_extended_result_codes db 1
  sqlite3_db_config_lookaside db 0 0 0
}
proc faultsim_delete_and_reopen {args} {
  uplevel [linsert $args 0 db_delete_and_reopen]
  sqlite3_extended_result_codes db 1
  sqlite3_db_config_lookaside db 0 0 0
}
proc faultsim_integrity_check {{db db}} {
  set ic [$db eval { PRAGMA integrity_check }]
  if {$ic != "ok"} { error "Integrity check: $ic" }
}
"#;

#[cfg(test)]
#[test]
fn test_order_by_idx_join_optimization_control() {
    crate::run_test_script(
        "order_by_idx_join_optimization_control",
        r#"
set testdir [file dirname $argv0]
source $testdir/tester.tcl
set fixture {
  CREATE TABLE album(aid INTEGER PRIMARY KEY,title TEXT UNIQUE NOT NULL);
  CREATE TABLE track(tid INTEGER PRIMARY KEY,aid INTEGER NOT NULL REFERENCES album,
                     tn INTEGER NOT NULL,name TEXT,UNIQUE(aid,tn));
  INSERT INTO album VALUES (1,'1-one'),(2,'2-two'),(3,'3-three');
  INSERT INTO track VALUES (NULL,1,1,'one-a'),(NULL,2,2,'two-b'),(NULL,3,3,'three-c'),
                           (NULL,1,3,'one-c'),(NULL,2,1,'two-a'),(NULL,3,1,'three-a');
  ANALYZE;
}
db eval $fixture
sqlite3 peer :memory:
peer eval $fixture
set query {SELECT name FROM album JOIN track USING (aid) ORDER BY title, tn}
set eqp "EXPLAIN QUERY PLAN $query"
do_test opt-1.1 {db eval $eqp} {~/ORDER BY/}
do_test opt-1.2 {optimization_control db order-by-idx-join 0} 64
db cache flush
do_test opt-1.3 {db eval $eqp} {/USE TEMP B-TREE FOR ORDER BY/}
do_test opt-1.4 {db eval $query} {one-a one-c two-a two-b three-a three-c}
do_test opt-1.5 {peer eval $eqp} {~/ORDER BY/}
do_test opt-1.6 {optimization_control db all 1} 0
db cache flush
do_test opt-1.7 {db eval $eqp} {~/ORDER BY/}
peer close
finish_test
"#,
    );
}

/// `Sqliteconfig_Init()` (test_config.c): the `SQLITE_MAX_*` / `SQLITE_DEFAULT_*` variables.
pub fn link_config_vars(interp: &mut TclInterp) {
    // test_config.c LINKVAR(): the compile-time limits of the reference build
    for (name, value) in [
        ("SQLITE_MAX_LENGTH", "1000000000"),
        ("SQLITE_MAX_COLUMN", "2000"),
        ("SQLITE_MAX_SQL_LENGTH", "1000000000"),
        ("SQLITE_MAX_EXPR_DEPTH", "1000"),
        ("SQLITE_MAX_COMPOUND_SELECT", "500"),
        ("SQLITE_MAX_VDBE_OP", "250000000"),
        ("SQLITE_MAX_FUNCTION_ARG", "1000"),
        ("SQLITE_MAX_VARIABLE_NUMBER", "32766"),
        ("SQLITE_MAX_PAGE_COUNT", "-2"),
        ("SQLITE_MAX_LIKE_PATTERN_LENGTH", "50000"),
        ("SQLITE_MAX_TRIGGER_DEPTH", "1000"),
        ("SQLITE_DEFAULT_CACHE_SIZE", "-2000"),
        ("SQLITE_DEFAULT_FILE_FORMAT", "4"),
        ("SQLITE_DEFAULT_SYNCHRONOUS", "2"),
        ("SQLITE_DEFAULT_WAL_SYNCHRONOUS", "2"),
        ("SQLITE_MAX_DEFAULT_PAGE_SIZE", "8192"),
        ("SQLITE_MAX_WORKER_THREADS", "8"),
        ("SQLITE_MAX_SCHEMA", "10000000"),
        ("SQLITE_MAX_TRIGGER_STEPS", "65000"),
        ("SQLITE_DEFAULT_CTES", "50000"),
        ("SQLITE_MAX_CTES", "1000000"),
        ("SQLITE_MAX_RECURSION", "1000"),
        ("SQLITE_MAX_ATTACHED", "10"),
        ("SQLITE_MAX_PAGE_SIZE", "65536"),
        ("SQLITE_DEFAULT_PAGE_SIZE", "1024"),
    ] {
        if interp.get_var(name).is_err() {
            let _ = interp.set_var(name, value.to_string());
        }
    }
}

/// test1.c `test_bind_text16`: `sqlite3_bind_text16 ?-static? STMT N VALUE BYTES`, VALUE being
/// the UTF-16 (native byte order) bytes of a Tcl byte array.
fn cmd_bind_text16(host: &SharedHost, args: &[String]) -> TclResult<String> {
    if args.len() != 4 && args.len() != 5 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_bind_text16 STMT N VALUE BYTES\"".to_string(),
        ));
    }
    let a = &args[args.len() - 4..];
    let id = a[0].as_str();
    let idx = parse_tcl_int(a[1].trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", a[1])))?;
    let bytes: Vec<u8> = a[2].chars().map(|c| (c as u32 & 0xff) as u8).collect();
    let n_bytes = parse_tcl_int(a[3].trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", a[3])))?;
    let conn = {
        let h = host.borrow();
        let st = h.lock_stmts();
        match st.get(id) {
            Some(StmtSlot::Present(rec)) => rec.owner_db_id,
            _ => return Err(TclControl::Error(format!("no such statement: {id}"))),
        }
    };
    let limit = {
        let h = host.borrow();
        match h.dbs.get(&conn) {
            Some(DbSlot::Present(db)) => i64::from(db.conn.limit(0, -1)),
            _ => i64::MAX,
        }
    };
    // sqlite3VdbeMemSetStr(): the bytes up to a 0x0000 pair (or the count given), at most
    // SQLITE_LIMIT_LENGTH of them
    let n = if n_bytes < 0 {
        let mut n = 0usize;
        while (n as i64) <= limit && n + 1 < bytes.len() + 2 {
            let lo = bytes.get(n).copied().unwrap_or(0);
            let hi = bytes.get(n + 1).copied().unwrap_or(0);
            if lo | hi == 0 {
                break;
            }
            n += 2;
        }
        n
    } else {
        n_bytes as usize
    };
    let result = if n as i64 > limit {
        Err(SqliteError::new(ErrorCode::TooBig, "string or blob too big"))
    } else {
        let take = (n & !1).min(bytes.len() & !1);
        let units: Vec<u16> =
            bytes[..take].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        let text = String::from_utf16_lossy(&units);
        let h = host.borrow();
        let mut st = h.lock_stmts();
        match st.get_mut(id) {
            Some(StmtSlot::Present(rec)) => {
                if idx <= 0 {
                    Err(SqliteError::new(ErrorCode::Range, "column index out of range"))
                } else {
                    rec.stmt.bind_unchecked_size(idx as usize, Value::Text(text)).map(|_| ())
                }
            }
            _ => Err(SqliteError::misuse("bad parameter or other API misuse")),
        }
    };
    match result {
        Ok(()) => {
            host.borrow_mut().clear_db_error(conn);
            Ok(String::new())
        }
        Err(e) => {
            let msg = sqlite_err_text(&e);
            let eff = host.borrow_mut().set_db_error(conn, e.code as i32, e.extended_code, msg);
            Err(TclControl::Error(sqlite_err_name(eff).to_string()))
        }
    }
}

thread_local! {
    /// `sqlite3_system_errno()` of the connections whose `sqlite3_open()` failed.
    static API_OPEN_ERRNO: RefCell<HashMap<u64, i32>> = RefCell::new(HashMap::new());
    /// Pointers of the connections `sqlite3_close` closed.
    static API_CLOSED: RefCell<std::collections::HashSet<String>> = RefCell::new(std::collections::HashSet::new());
}

fn api_handle_closed(token: &str) -> bool {
    API_CLOSED.with(|c| c.borrow().contains(token))
}

/// The UTF-16 (native byte order) bytes of `text` as a Tcl byte array, with the two-byte
/// terminator when `terminated` (test1.c returns `n+2` bytes from the `*16` column calls).
fn utf16_bytearray(text: &str, terminated: bool) -> String {
    let mut out: String = text.encode_utf16().flat_map(u16::to_le_bytes).map(char::from).collect();
    if terminated {
        out.push('\0');
        out.push('\0');
    }
    out
}

/// The text of a UTF-16 Tcl byte array: its first `n_bytes` bytes (all when `None`), up to a
/// 0x0000 code unit.
fn utf16_arg_text(arg: &str, n_bytes: Option<usize>) -> String {
    let bytes: Vec<u8> = arg.chars().map(|c| (c as u32 & 0xff) as u8).collect();
    let end = n_bytes.map_or(bytes.len(), |n| n.min(bytes.len()));
    let mut units = Vec::new();
    for c in bytes[..end].chunks_exact(2) {
        let u = u16::from_le_bytes([c[0], c[1]]);
        if u == 0 {
            break;
        }
        units.push(u);
    }
    String::from_utf16_lossy(&units)
}

/// test1.c `test_open` / `test_open16`: `sqlite3_open ?FILENAME? ?OPTIONS?` returns the
/// connection pointer even when the open failed (its error code is then SQLITE_CANTOPEN).
fn cmd_api_open(host: &SharedHost, interp: &mut TclInterp, utf16: bool, args: &[String]) -> TclResult<String> {
    if args.len() > 2 || (utf16 && args.len() != 2) {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{} filename options-list\"",
            if utf16 { "sqlite3_open16" } else { "sqlite3_open" }
        )));
    }
    let name = match args.first() {
        None => String::new(),
        Some(a) if utf16 => utf16_arg_text(a, None),
        Some(a) => a.clone(),
    };
    api_open_impl(host, interp, name, utf16, None)
}

/// test1.c test_open_v2: `sqlite3_open_v2 FILENAME FLAGS VFS`.
fn cmd_api_open_v2(host: &SharedHost, interp: &mut TclInterp, args: &[String]) -> TclResult<String> {
    let [file, flag_list, vfs_name] = args else {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite3_open_v2 FILENAME FLAGS VFS\"".to_owned(),
        ));
    };
    const FLAGS: &[(&str, u32)] = &[
        ("SQLITE_OPEN_READONLY", 0x1),
        ("SQLITE_OPEN_READWRITE", 0x2),
        ("SQLITE_OPEN_CREATE", 0x4),
        ("SQLITE_OPEN_DELETEONCLOSE", 0x8),
        ("SQLITE_OPEN_EXCLUSIVE", 0x10),
        ("SQLITE_OPEN_AUTOPROXY", 0x20),
        ("SQLITE_OPEN_MAIN_DB", 0x100),
        ("SQLITE_OPEN_TEMP_DB", 0x200),
        ("SQLITE_OPEN_TRANSIENT_DB", 0x400),
        ("SQLITE_OPEN_MAIN_JOURNAL", 0x800),
        ("SQLITE_OPEN_TEMP_JOURNAL", 0x1000),
        ("SQLITE_OPEN_SUBJOURNAL", 0x2000),
        ("SQLITE_OPEN_SUPER_JOURNAL", 0x4000),
        ("SQLITE_OPEN_NOMUTEX", 0x8000),
        ("SQLITE_OPEN_FULLMUTEX", 0x10000),
        ("SQLITE_OPEN_SHAREDCACHE", 0x20000),
        ("SQLITE_OPEN_PRIVATECACHE", 0x40000),
        ("SQLITE_OPEN_WAL", 0x80000),
        ("SQLITE_OPEN_URI", 0x40),
        ("SQLITE_OPEN_EXRESCODE", 0x0200_0000),
    ];
    let mut flags = 0u32;
    for f in crate::list::parse_list(flag_list).map_err(TclControl::Error)? {
        let Some((_, v)) = FLAGS.iter().find(|(n, _)| *n == f) else {
            let names: Vec<&str> = FLAGS.iter().map(|(n, _)| *n).collect();
            return Err(TclControl::Error(format!(
                "bad flag \"{f}\": must be {}, or {}",
                names[..names.len() - 1].join(", "),
                names[names.len() - 1]
            )));
        };
        flags |= v;
    }
    let vfs = (!vfs_name.is_empty()).then(|| vfs_name.clone());
    api_open_impl(host, interp, file.clone(), false, Some((OpenFlags(flags), vfs)))
}

/// sqlite3_open / sqlite3_open16 (`v2: None`) and sqlite3_open_v2 (`v2: Some((flags, zVfs))`).
fn api_open_impl(
    host: &SharedHost,
    interp: &mut TclInterp,
    name: String,
    utf16: bool,
    v2: Option<(OpenFlags, Option<String>)>,
) -> TclResult<String> {
    let v2_flags = v2.as_ref().map(|(f, _)| *f);
    let uri_enabled = host.borrow().default_uri
        || v2_flags.is_some_and(|f| f.contains(OpenFlags::URI));
    let (mut opts, vfs, mut vfs_error) = {
        let mut h = host.borrow_mut();
        h.sqlite_initialized = true;
        // (sqlite3_open with SQLITE_CONFIG_URI: a file: name is a URI, and its vfs= parameter
        // selects the VFS, as for the sqlite3 command; otherwise sqlite3_open_v2's zVfs)
        let uri_vfs = uri_enabled
            .then(|| Connection::uri_selected_vfs_name(&name))
            .flatten();
        let wanted = uri_vfs.or_else(|| v2.as_ref().and_then(|(_, v)| v.clone()));
        let mut vfs_error = None;
        let vfs = match wanted.as_deref() {
            None | Some("") | Some("memdb") => h.disk_vfs(),
            Some(n) => match sqliters_vfs::vfs_find(Some(n)) {
                Some(v) => v,
                None => {
                    vfs_error = Some(sqliters_types::SqliteError::new(
                        ErrorCode::Error,
                        format!("no such vfs: {n}"),
                    ));
                    h.disk_vfs()
                }
            },
        };
        (h.open_options(), vfs, vfs_error)
    };
    opts.uri |= uri_enabled;
    let mut flags = match v2_flags {
        // (openDatabase: only READONLY, READWRITE and READWRITE|CREATE are accepted)
        Some(f) => {
            let mode = f.0 & 7;
            if (1u32 << mode) & 0x46 == 0 {
                return Ok("0".to_owned());
            }
            OpenFlags(f.0 & (0x1 | 0x2 | 0x4 | 0x80 | 0x40 | 0x2_0000 | 0x4_0000))
        }
        None => OpenFlags::READWRITE | OpenFlags::CREATE,
    };
    if uri_enabled {
        flags = flags | OpenFlags::URI;
    }
    let path = if name.is_empty() {
        None
    } else if name == ":memory:" {
        flags = flags | OpenFlags::MEMORY;
        Some(PathBuf::from(&name))
    } else if opts.uri && name.starts_with("file:") {
        Some(PathBuf::from(resolve_file_uri_in_cwd(&name, &interp.cwd)))
    } else {
        Some(interp.resolve_path(&name))
    };
    // unixFullPathname(): "osGetcwd(zPwd, ...)" for a relative name; failure is SQLITE_CANTOPEN
    #[cfg(unix)]
    if vfs_error.is_none()
        && path.is_some()
        && !name.starts_with('/')
        && !name.starts_with("file:")
        && sqliters_vfs::getcwd_fails()
    {
        vfs_error = Some(sqliters_types::SqliteError::new(ErrorCode::CantOpen, ErrorCode::CantOpen.as_str()));
    }
    let opened = match vfs_error {
        Some(e) => Err(e),
        None => {
            let _interp = enter_interp_scope(interp);
            Connection::open_with_vfs_and_options(Arc::clone(&vfs), path.as_deref(), flags, opts.clone())
        }
    };
    let (conn, failure) = match opened {
        Ok(conn) => (conn, None),
        Err(e) if e.code == ErrorCode::NoMem => {
            // main.c openDatabase() at opendb_out: "if( (rc&0xff)==SQLITE_NOMEM ){
            // sqlite3_close(db); db = 0; }" - the caller gets no handle at all
            return Ok("0".to_owned());
        }
        Err(e) => {
            // (C returns a connection that holds the error; an unopened in-memory
            // connection stands in for it)
            let _interp = enter_interp_scope(interp);
            let stand_in = Connection::open_with_vfs_and_options(
                vfs,
                Some(Path::new(":memory:")),
                OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MEMORY,
                opts,
            )
            .map_err(|e2| TclControl::Error(sqlite_err_text(&e2)))?;
            (stand_in, Some(e))
        }
    };
    let _ = conn.set_working_dir(Some(interp.cwd.clone()));
    let _ = conn.set_enable_test_functions(true);
    // (testfixture is built with SQLITE_ENABLE_PERCENTILE)
    let _ = conn.register_percentile_functions();
    if utf16 && failure.is_none() {
        // main.c:3827-3829 (`sqlite3_open16`): a new database defaults to native UTF-16
        // directly on the handle, without running a PRAGMA statement.
        let native = if cfg!(target_endian = "little") {
            sqliters_types::TextEncoding::Utf16Le
        } else {
            sqliters_types::TextEncoding::Utf16Be
        };
        conn.set_initial_encoding(native);
    }
    let cmd_name = {
        let h = host.borrow();
        format!("::sqlite3_open#{}", h.next_db_id)
    };
    let (db_id, ptr) = host.borrow_mut().register_new_db(cmd_name, conn);
    if let Some(e) = failure {
        let code = e.extended_code;
        // (sqlite3_open(): the message of the error code, not the OS error; a URI or VFS
        // error keeps its own message, sqlite3ErrorWithMsg)
        let message = if matches!(e.code, ErrorCode::Error | ErrorCode::Perm) {
            e.message.clone()
        } else {
            ErrorCode::from_raw_primary(code & 0xff).as_str().to_owned()
        };
        host.borrow_mut().set_db_error(db_id, code & 0xff, code, message);
        API_OPEN_ERRNO.with(|m| m.borrow_mut().insert(db_id.0, 2));
    }
    Ok(ptr)
}

/// test1.c `sqlite_test_close` / `_v2`: the name of the result code of `sqlite3_close()`.
fn cmd_api_close(host: &SharedHost, interp: &mut TclInterp, cmd: &str, args: &[String]) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error(format!("wrong # args: should be \"{cmd} DB\"")));
    }
    if api_handle_closed(&args[0]) {
        // (sqlite3SafetyCheckSickOrOk() on a closed connection)
        return Ok("SQLITE_MISUSE".to_string());
    }
    let Some(db_id) = host.borrow().resolve_db_id(&args[0]) else {
        return Err(TclControl::Error(format!("no such db: {}", args[0])));
    };
    let name = {
        let h = host.borrow();
        h.cmd_table
            .iter()
            .find(|(_, t)| matches!(t, HostCmdTarget::Db(id) if *id == db_id))
            .map(|(n, _)| n.clone())
    };
    let res = {
        let _interp = enter_interp_scope(interp);
        close_db_handle(host, name.as_deref().unwrap_or(&args[0]), db_id, false)
    };
    match res {
        Ok(_) => {
            API_OPEN_ERRNO.with(|m| m.borrow_mut().remove(&db_id.0));
            API_CLOSED.with(|c| c.borrow_mut().insert(db_ptr_token(db_id.0)));
            if let Some(n) = name {
                delete_host_cmd_if_exists(host, interp, &n);
                // (the Tcl command of the connection stays: its "close" method deletes it,
                // the sqlite3_close() it makes on the freed handle being harmless)
                let n = crate::list::format_list_elem(&n);
                let _ = interp.eval(&format!(
                    "proc {n} {{args}} {{ if {{[lindex $args 0] eq \"close\"}} {{ rename {n} {{}}; return {{}} }}; error \"library routine called out of sequence\" }}"
                ));
            }
            Ok("SQLITE_OK".to_string())
        }
        // sqlite3_close_v2(): with statements or backups still open the connection becomes a
        // zombie (eOpenState SQLITE_STATE_ZOMBIE) and is closed when the last one goes.
        Err(_) if cmd == "sqlite3_close_v2" => {
            API_CLOSED.with(|c| c.borrow_mut().insert(db_ptr_token(db_id.0)));
            host.borrow_mut().clear_db_error(db_id);
            Ok("SQLITE_OK".to_string())
        }
        Err(_) => Ok("SQLITE_BUSY".to_string()),
    }
}

/// test1.c `test_prepare16` / `test_prepare16_v2`: `DB SQL BYTES ?TAILVAR?` with SQL a UTF-16
/// byte array; the tail is the rest of that byte array.
/// `sqlite3Utf16ByteLen` (utf.c:547-591; trunk b0bd984):
/// `raw` is a UTF-16 byte slice of even length (native endian unless preceded by a BOM).
/// Returns the number of bytes of `raw` that translate into the first `n_utf8` UTF-8 bytes
/// (with invalid unpaired surrogates decoded to 3-byte U+FFFD, matching `String::from_utf16_lossy`).
fn sqlite3_utf16_byte_len(raw: &[u8], n_utf8: usize) -> usize {
    let n_byte = raw.len() & !1;
    let mut i = 0usize;
    let mut n = 0usize;
    let mut i_hi = if cfg!(target_endian = "big") { 0usize } else { 1usize };
    if n_byte > 1 {
        if raw[0] == 0xFE && raw[1] == 0xFF {
            i_hi = 0;
            i = 2;
        } else if raw[0] == 0xFF && raw[1] == 0xFE {
            i_hi = 1;
            i = 2;
        }
    }
    while n < n_utf8 && i + 1 < n_byte {
        let c = ((raw[i + i_hi] as u32) << 8) | (raw[i + 1 - i_hi] as u32);
        i += 2;
        if c < 0x80 {
            n += 1;
        } else if c < 0x800 {
            n += 2;
        } else if !(0xd800..0xe000).contains(&c) || i + 1 >= n_byte {
            n += 3;
        } else {
            let c2 = ((raw[i + i_hi] as u32) << 8) | (raw[i + 1 - i_hi] as u32);
            if c >= 0xdc00 || !(0xdc00..0xe000).contains(&c2) {
                n += 3;
            } else {
                i += 2;
                n += 4;
            }
        }
    }
    i
}

/// `sqlite3Utf16to8` (utf.c:517-535; trunk b0bd984): handles leading BOM and NUL termination.
fn utf16_bytes_to_utf8(raw: &[u8], n_bytes: Option<usize>) -> (String, usize) {
    let limit = n_bytes.map_or(raw.len(), |n| n.min(raw.len())) & !1;
    let mut i = 0usize;
    let mut i_hi = if cfg!(target_endian = "big") { 0usize } else { 1usize };
    if limit > 1 {
        if raw[0] == 0xFE && raw[1] == 0xFF {
            i_hi = 0;
            i = 2;
        } else if raw[0] == 0xFF && raw[1] == 0xFE {
            i_hi = 1;
            i = 2;
        }
    }
    let mut units = Vec::with_capacity((limit - i) / 2);
    let mut end = limit;
    while i + 1 < limit {
        let u = ((raw[i + i_hi] as u16) << 8) | (raw[i + 1 - i_hi] as u16);
        if u == 0 {
            end = i;
            break;
        }
        units.push(u);
        i += 2;
    }
    (String::from_utf16_lossy(&units), end)
}

fn cmd_prepare16(
    host: &SharedHost,
    interp: &mut TclInterp,
    cmd_name: &str,
    mode: PrepareMode,
    args: &[String],
) -> TclResult<String> {
    if args.len() != 3 && args.len() != 4 {
        return Err(TclControl::Error(format!(
            "wrong # args: should be \"{cmd_name} DB sql bytes ?tailvar?\""
        )));
    }
    let n_bytes = parse_tcl_int(args[2].trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[2])))?;
    let raw: Vec<u8> = args[1].chars().map(|c| (c as u32 & 0xff) as u8).collect();
    let (sql, raw_end) = utf16_bytes_to_utf8(&raw, (n_bytes >= 0).then_some(n_bytes as usize));
    // prepare.c:1098, utf.c:521 (trunk b0bd984): if UTF-16 input exceeds SQLITE_LIMIT_LENGTH,
    // sqlite3Utf16to8 returns NULL without mallocFailed -> SQLITE_TOOBIG "statement too long".
    let db_info = {
        let h = host.borrow();
        h.resolve_db_id(&args[0]).and_then(|id| match h.dbs.get(&id) {
            Some(DbSlot::Present(db)) => Some((id, db.conn.limit(0, -1))),
            _ => None,
        })
    };
    if let Some((db_id, length_limit)) = db_info {
        let check_len = if n_bytes >= 0 { (n_bytes as usize).min(raw.len()) } else { raw_end };
        if check_len > length_limit.max(0) as usize {
            let msg = "statement too long".to_string();
            let rc = host.borrow_mut().set_db_error(
                db_id,
                ErrorCode::TooBig as i32,
                ErrorCode::TooBig as i32,
                msg.clone(),
            );
            return Err(TclControl::Error(format!("({rc}) {msg}")));
        }
    }
    const TAIL: &str = "::__sqliters_prepare16_tail";
    let mut inner_args = vec![args[0].clone(), sql.clone(), "-1".to_string()];
    if args.len() == 4 {
        inner_args.push(TAIL.to_string());
    }
    let res = cmd_prepare(host, interp, cmd_name, mode, &inner_args);
    if let Some(tail_var) = args.get(3) {
        let tail8 = interp.get_var(TAIL).unwrap_or_default();
        let _ = interp.unset_var(TAIL, true);
        if res.is_ok() {
            // prepare.c:1107, utf.c:547 (trunk b0bd984): compute UTF-16 tail offset matching
            // BOM and invalid surrogates via sqlite3Utf16ByteLen.
            let used_utf8 = sql.len().saturating_sub(tail8.len());
            let used_u16 = sqlite3_utf16_byte_len(&raw[..raw_end], used_utf8);
            let tail: String = raw.iter().skip(used_u16).map(|&b| char::from(b)).collect();
            interp.set_var(tail_var, tail).map_err(TclControl::Error)?;
        }
    }
    res
}

/// test1.c `test_bind`: `sqlite_bind STMT IDX VALUE (null|static|static-nbytes|normal|blob10)`.
fn cmd_sqlite_bind(host: &SharedHost, interp: &mut TclInterp, args: &[String]) -> TclResult<String> {
    if args.len() != 4 {
        return Err(TclControl::Error(
            "wrong # args: should be \"sqlite_bind VM IDX VALUE (null|static|normal)\"".to_string(),
        ));
    }
    let idx = parse_tcl_int(args[1].trim())
        .ok_or_else(|| TclControl::Error(format!("expected integer but got \"{}\"", args[1])))?;
    let static_value = || interp.get_var("::sqlite_static_bind_value").unwrap_or_default();
    let value = match args[3].as_str() {
        "null" => Value::Null,
        "static" => Value::Text(static_value()),
        "static-nbytes" => {
            let v = static_value();
            let n = interp
                .get_var("::sqlite_static_bind_nbyte")
                .ok()
                .and_then(|n| parse_tcl_int(n.trim()))
                .unwrap_or(-1);
            if n >= 0 {
                let end = floor_utf8_boundary(&v, n as usize);
                Value::Text(v[..end].to_string())
            } else {
                Value::Text(v)
            }
        }
        "normal" => Value::Text(args[2].clone()),
        "blob10" => Value::Text("abc\0xyz\0pq".to_string()),
        _ => {
            return Err(TclControl::Error(
                "4th argument should be \"null\" or \"static\" or \"normal\"".to_string(),
            ));
        }
    };
    let h = host.borrow();
    let mut st = h.lock_stmts();
    let Some(StmtSlot::Present(rec)) = st.get_mut(args[0].as_str()) else {
        return Err(TclControl::Error(format!("no such vm: {}", args[0])));
    };
    let res = if idx <= 0 {
        Err(SqliteError::new(ErrorCode::Range, "column index out of range"))
    } else {
        rec.stmt.bind(idx as usize, value).map(|_| ())
    };
    match res {
        Ok(()) => Ok(String::new()),
        Err(e) => {
            let code = e.extended_code & 0xff;
            Err(TclControl::Error(format!("({code}) {}", ErrorCode::from_raw_primary(code).as_str())))
        }
    }
}

/// test1.c `test_create_function`: `sqlite3_create_function DB` registers the SQL functions
/// the tests use (`x_coalesce`, `hex8`, `hex16`, `tkt2213func`, `counter1`, `counter2`,
/// `intreal`, `add_text_type`, `add_int_type`, `add_real_type`, `strtod`, `dtostr`).
fn cmd_test_create_function(host: &SharedHost, args: &[String]) -> TclResult<String> {
    let conn = {
        let h = host.borrow();
        let Some(id) = h.resolve_db_id(&args[0]) else {
            return Err(TclControl::Error(format!("no such db: {}", args[0])));
        };
        let Some(DbSlot::Present(db)) = h.dbs.get(&id) else {
            return Err(TclControl::Error(format!("no such db: {}", args[0])));
        };
        Arc::clone(&db.conn)
    };
    let text_of = |v: &Value| -> Option<String> {
        match v {
            Value::Null => None,
            Value::Blob(b) => Some(String::from_utf8_lossy(b).into_owned()),
            other => Some(other.to_text_lossy()),
        }
    };
    let mut rc: Result<(), SqliteError> = Ok(());
    let mut reg = |r: Result<(), SqliteError>| {
        if rc.is_ok() {
            rc = r;
        }
    };
    // t1_ifnullFunc: the text of the first argument that is not NULL
    reg(conn.create_scalar_function("x_coalesce", -1, FunctionFlags::NONE, move |args| {
        for a in args {
            if let Some(t) = text_of(&a.value) {
                return Ok(Value::Text(t).into());
            }
        }
        Ok(RuntimeValue::null())
    }));
    // hex8Func: the UTF-8 bytes of the text in lower-case hex (at most 98 of them)
    reg(conn.create_scalar_function("hex8", 1, FunctionFlags::DETERMINISTIC, move |args| {
        let t = text_of(&args[0].value).unwrap_or_default();
        let hex: String = t.bytes().take_while(|&b| b != 0).take(98).map(|b| format!("{b:02x}")).collect();
        Ok(Value::Text(hex).into())
    }));
    // hex16Func: each UTF-16 code unit as "%04x" of its low byte (at most 96 of them)
    reg(conn.create_scalar_function("hex16", 1, FunctionFlags::DETERMINISTIC, move |args| {
        let t = text_of(&args[0].value).unwrap_or_default();
        let hex: String = t
            .encode_utf16()
            .take_while(|&u| u != 0)
            .take(96)
            .map(|u| format!("{:04x}", u & 0xff))
            .collect();
        Ok(Value::Text(hex).into())
    }));
    // inttoptrFunc: the pointer an `intarray_addr` & co. name, with an optional byte offset
    for n_arg in [1, 2] {
        reg(conn.create_scalar_function("inttoptr", n_arg, FunctionFlags::NONE, move |args| {
            let name = text_of(&args[0].value).unwrap_or_default();
            let Some(mut mem) = sqliters_types::test_string_to_pointer(&name) else {
                return Ok(RuntimeValue::null());
            };
            if let Some(off) = args.get(1) {
                mem.offset = mem.offset.wrapping_add(off.value.to_integer_lossy() as i32 as isize as usize);
            }
            Ok(RuntimeValue::with_pointer("carray", mem))
        }));
    }
    // tkt2213Function: a copy of the text of the argument
    reg(conn.create_scalar_function("tkt2213func", 1, FunctionFlags::NONE, move |args| {
        Ok(match text_of(&args[0].value) {
            Some(t) => Value::Text(t).into(),
            None => Value::Text(String::new()).into(),
        })
    }));
    // ptrChngFunction(X, A, B, C): whether the pointer the second accessor returns differs
    // from the first. sqlite3_value_text/text16/blob hand back the Mem's buffer, which is only
    // replaced when the value changes encoding (sqlite3VdbeMemTranslate) or a number becomes a
    // string (sqlite3VdbeMemStringify); _bytes()/_bytes16() reformat only a value that has
    // neither that representation nor a BLOB one (sqlite3ValueBytes).
    reg(conn.create_scalar_function("pointer_change", 4, FunctionFlags::NONE, move |args| {
        struct PtrMem { null: bool, str_: bool, blob: bool, enc16: bool, ptr: u32 }
        fn to_text(m: &mut PtrMem, want16: bool) -> u32 {
            if m.null {
                return 0;
            }
            if m.str_ || m.blob {
                m.str_ = true;
                if m.enc16 != want16 {
                    m.enc16 = want16;
                    m.ptr += 1;
                }
            } else {
                // (a number: sqlite3VdbeMemStringify in the encoding asked for)
                m.str_ = true;
                m.enc16 = want16;
                m.ptr += 1;
            }
            m.ptr
        }
        fn access(m: &mut PtrMem, cmd: &str) -> Option<u32> {
            match cmd {
                "text" => Some(to_text(m, false)),
                "text16" => Some(to_text(m, true)),
                "blob" => Some(if m.str_ || m.blob {
                    m.blob = true;
                    m.ptr
                } else {
                    to_text(m, false)
                }),
                _ => None,
            }
        }
        let v = &args[0].value;
        let mut m = PtrMem {
            null: v.is_null(),
            str_: matches!(v, Value::Text(_)),
            blob: matches!(v, Value::Blob(_)),
            enc16: false,
            ptr: 1,
        };
        let cmd = |i: usize| text_of(&args[i].value);
        let Some(c1) = cmd(1) else { return Ok(RuntimeValue::null()) };
        let Some(p1) = access(&mut m, &c1) else { return Ok(RuntimeValue::null()) };
        let Some(c2) = cmd(2) else { return Ok(RuntimeValue::null()) };
        match c2.as_str() {
            "bytes" | "bytes16" => {
                let want16 = c2 == "bytes16";
                if !(m.str_ && m.enc16 == want16) && !m.blob && !m.null {
                    to_text(&mut m, want16);
                }
            }
            "noop" => {}
            _ => return Ok(RuntimeValue::null()),
        }
        let Some(c3) = cmd(3) else { return Ok(RuntimeValue::null()) };
        let Some(p2) = access(&mut m, &c3) else { return Ok(RuntimeValue::null()) };
        Ok(Value::Integer(i64::from(p1 != p2)).into())
    }));
    // nondeterministicFunction: one counter shared by counter1() and counter2()
    let counter = Arc::new(AtomicI64::new(0));
    for (name, flags) in [("counter1", FunctionFlags::NONE), ("counter2", FunctionFlags::DETERMINISTIC)] {
        let c = Arc::clone(&counter);
        reg(conn.create_scalar_function(name, -1, flags, move |_| {
            Ok(Value::Integer(c.fetch_add(1, Ordering::Relaxed)).into())
        }));
    }
    // intrealFunction: the integer value of the argument as a REAL (MEM_IntReal)
    reg(conn.create_scalar_function("intreal", 1, FunctionFlags::NONE, move |args| {
        Ok(Value::Real(args[0].value.to_integer_lossy() as f64).into())
    }));
    // add_text_type / add_int_type / add_real_type: the argument itself
    for name in ["add_text_type", "add_int_type", "add_real_type"] {
        reg(conn.create_scalar_function(name, 1, FunctionFlags::NONE, move |args| Ok(args[0].clone())));
    }
    // sqlite3ExecFunc (test1.c:910): sqlite3_exec() of the argument on the same connection,
    // every column of every row joined with single spaces (execFuncCallback: NULL as "NULL").
    // The error of the exec is dropped (`(void)sqlite3_exec(...)`); what was collected is returned.
    reg(conn.register_scoped_scalar_function("x_sqlite_exec", 1, FunctionFlags::NONE, move |args, sql| {
        let Some(sql) = sql else { return Ok(Value::Text(String::new()).into()) };
        let mut rest = text_of(&args[0].value).unwrap_or_default();
        let mut out = String::new();
        while !rest.is_empty() {
            let Ok(q) = sql.run_one(&rest) else { break };
            for row in &q.rows {
                for i in 0..q.column_count {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    match row.get(i) {
                        Some(Value::Null) | None => out.push_str("NULL"),
                        Some(v) => out.push_str(&v.to_text_lossy()),
                    }
                }
            }
            if q.step_error.is_some() || q.consumed == 0 {
                break;
            }
            rest = rest.get(q.consumed..).unwrap_or("").to_owned();
        }
        Ok(Value::Text(out).into())
    }));
    // shellStrtod: C strtod() of the text
    reg(conn.create_scalar_function("strtod", 1, FunctionFlags::NONE, move |args| {
        let Some(t) = text_of(&args[0].value) else { return Ok(RuntimeValue::null()) };
        Ok(Value::Real(c_strtod(&t)).into())
    }));
    // shellDtostr: printf("%#+.*e", n, r) with n = 26 by default, in 1..=350
    for n_args in [1, 2] {
        reg(conn.create_scalar_function("dtostr", n_args, FunctionFlags::NONE, move |args| {
            let r = args[0].value.to_real_lossy();
            let n = if args.len() >= 2 { args[1].value.to_integer_lossy() as i32 } else { 26 };
            Ok(Value::Text(c_printf_sharp_plus_e(r, n.clamp(1, 350) as usize)).into())
        }));
    }
    match rc {
        // test1.c:1308: Tcl_SetResult(interp, (char *)t1ErrorName(rc), 0); return TCL_OK;
        Ok(()) => Ok("SQLITE_OK".to_owned()),
        Err(e) => Ok(sqlite_err_name(e.extended_code & 0xff).to_string()),
    }
}

/// C `strtod(z, 0)`: the longest prefix of `z` (after white space) that is a decimal number,
/// "inf"/"infinity" or "nan"; 0.0 when there is none.
fn c_strtod(z: &str) -> f64 {
    let s = z.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let b = s.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let rest = s[i..].to_ascii_lowercase();
    let neg = s.starts_with('-');
    if rest.starts_with("inf") {
        return if neg { f64::NEG_INFINITY } else { f64::INFINITY };
    }
    if rest.starts_with("nan") {
        return f64::NAN;
    }
    let start_digits = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let mut digits = i - start_digits;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let f = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        digits += i - f;
    }
    if digits == 0 {
        return 0.0;
    }
    let mantissa_end = i;
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        let e0 = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > e0 {
            i = j;
        }
    }
    let end = if i > mantissa_end { i } else { mantissa_end };
    s[..end].parse::<f64>().unwrap_or(0.0)
}

/// C `printf("%#+.*e", n, r)`.
fn c_printf_sharp_plus_e(r: f64, n: usize) -> String {
    if r.is_nan() {
        return if r.is_sign_negative() { "-nan".to_string() } else { "+nan".to_string() };
    }
    if r.is_infinite() {
        return if r < 0.0 { "-inf".to_string() } else { "+inf".to_string() };
    }
    let s = format!("{:.*e}", n, r.abs());
    let (mant, exp) = s.split_once('e').unwrap_or((&s, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let sign = if r.is_sign_negative() { '-' } else { '+' };
    let esign = if exp < 0 { '-' } else { '+' };
    let mut mant = mant.to_string();
    if !mant.contains('.') {
        mant.push('.');
    }
    format!("{sign}{mant}e{esign}{:02}", exp.abs())
}

/// test1.c `test_function`: `add_test_function DB UTF8 UTF16LE UTF16BE` registers
/// test_function(X) for each encoding whose flag is true; it calls the Tcl proc
/// `test_function ENC X` and returns its result.
fn cmd_add_test_function(host: &SharedHost, args: &[String]) -> TclResult<String> {
    if args.len() != 4 {
        return Err(TclControl::Error(
            "wrong # args: should be \"add_test_function <DB> <utf8> <utf16le> <utf16be>\"".to_string(),
        ));
    }
    let conn = {
        let h = host.borrow();
        let Some(id) = h.resolve_db_id(&args[0]) else {
            return Err(TclControl::Error(format!("no such db: {}", args[0])));
        };
        let Some(DbSlot::Present(db)) = h.dbs.get(&id) else {
            return Err(TclControl::Error(format!("no such db: {}", args[0])));
        };
        Arc::clone(&db.conn)
    };
    for (i, (enc, label)) in [
        (TextEncoding::Utf8, "UTF-8"),
        (TextEncoding::Utf16Le, "UTF-16LE"),
        (TextEncoding::Utf16Be, "UTF-16BE"),
    ]
    .into_iter()
    .enumerate()
    {
        let on = parse_tcl_bool(&args[i + 1]).map_err(TclControl::Error)?;
        if !on {
            continue;
        }
        let f: sqliters_core::execution_context::ScalarFunctionCallback = Arc::new(move |a: &[RuntimeValue]| {
            let arg = match a.first().map(|v| &v.value) {
                None | Some(Value::Null) => String::new(),
                Some(Value::Blob(b)) => String::from_utf8_lossy(b).into_owned(),
                Some(v) => v.to_text_lossy(),
            };
            let line = format_list(&["test_function".to_string(), label.to_string(), arg]);
            let out = match eval_global_in_active_interp(&line) {
                Some((Ok(r), _)) => r,
                Some((Err(e), _)) => e.err_msg(),
                None => String::new(),
            };
            Ok(RuntimeValue::plain(Value::Text(out)))
        });
        let _ = conn.create_scalar_function_for_encodings("test_function", 1, &[enc], FunctionFlags::NONE, Some(f));
    }
    Ok(String::new())
}

/// test1.c `test_collate_needed`: `add_test_collate_needed DB` installs a collation-needed
/// callback that records the name in `sqlite_last_needed_collation` and defines
/// "test_collate" for the database encoding (calling the Tcl proc `test_collate ENC A B`).
fn cmd_add_test_collate_needed(host: &SharedHost, interp: &mut TclInterp, args: &[String]) -> TclResult<String> {
    if args.len() != 1 {
        return Err(TclControl::Error("wrong # args: should be \"add_test_collate_needed DB\"".to_string()));
    }
    let conn = {
        let h = host.borrow();
        let Some(id) = h.resolve_db_id(&args[0]) else {
            return Err(TclControl::Error(format!("no such db: {}", args[0])));
        };
        let Some(DbSlot::Present(db)) = h.dbs.get(&id) else {
            return Err(TclControl::Error(format!("no such db: {}", args[0])));
        };
        Arc::clone(&db.conn)
    };
    let _ = interp.set_var("::sqlite_last_needed_collation", String::new());
    // (the callback cannot hold the connection: it asks the harness to define the collation
    // through a Tcl command, as C's callback calls sqlite3_create_collation on `db`)
    let db_token = args[0].clone();
    conn.set_collation_needed(Some(Arc::new(move |name: &str| {
        let line = format_list(&["::__sqliters_test_collate_needed".to_string(), db_token.clone(), name.to_string()]);
        let _ = eval_global_in_active_interp(&line);
    })));
    Ok(String::new())
}

/// `sqlite3_error_offset(db)`: -1 unless the most recent error has a byte offset.
fn c_error_offset(host: &SharedHost, db_tok: &str) -> i64 {
    let h = host.borrow();
    let Some(id) = h.resolve_db_id(db_tok) else { return -1 };
    match h.dbs.get(&id) {
        Some(DbSlot::Present(db)) if db.last_errcode != 0 => db.conn.error_offset(),
        _ => -1,
    }
}

/// `DB_strs` of tclsqlite.c DbObjCmd().
const TCLSQLITE_METHODS: &[&str] = &[
    "authorizer", "backup", "bind_fallback", "busy", "cache", "changes", "close", "collate",
    "collation_needed", "commit_hook", "complete", "config", "copy", "deserialize",
    "enable_load_extension", "errorcode", "erroroffset", "eval", "exists", "format", "function",
    "incrblob", "interrupt", "last_insert_rowid", "nullvalue", "onecolumn", "preupdate",
    "profile", "progress", "rekey", "restore", "rollback_hook", "serialize", "status", "timeout",
    "total_changes", "trace", "trace_v2", "transaction", "unlock_notify", "update_hook",
    "version", "wal_hook",
];

/// `Tcl_GetIndexFromObj(interp, objv[1], DB_strs, "option", 0, &choice)`: the method an exact
/// name or a unique prefix names, else Tcl's "bad option" / "ambiguous option" error.
fn tclsqlite_method(name: &str) -> TclResult<&'static str> {
    if let Some(m) = TCLSQLITE_METHODS.iter().find(|m| **m == name) {
        return Ok(m);
    }
    let matches: Vec<&&str> = TCLSQLITE_METHODS.iter().filter(|m| !name.is_empty() && m.starts_with(name)).collect();
    if matches.len() == 1 {
        return Ok(matches[0]);
    }
    let all = TCLSQLITE_METHODS.join(", ");
    let (head, last) = all.rsplit_once(", ").unwrap_or((&all, ""));
    let kind = if matches.is_empty() { "bad" } else { "ambiguous" };
    Err(TclControl::Error(format!("{kind} option \"{name}\": must be {head}, or {last}")))
}

/// The usage text of a method whose argument count (`objc`, the command and the method
/// included) tclsqlite.c rejects with Tcl_WrongNumArgs(interp, 2, objv, USAGE).
fn tclsqlite_wrong_args(method: &str, objc: usize) -> Option<&'static str> {
    let bad = |ok: bool, usage: &'static str| (!ok).then_some(usage);
    match method {
        "authorizer" | "bind_fallback" | "commit_hook" | "profile" | "trace" => bad(objc <= 3, "?CALLBACK?"),
        "rollback_hook" => bad(objc <= 3, "?SCRIPT?"),
        "busy" => bad(objc <= 3, "CALLBACK"),
        "backup" | "restore" => bad(objc == 3 || objc == 4, "?DATABASE? FILENAME"),
        "changes" | "last_insert_rowid" | "total_changes" => bad(objc == 2, ""),
        "cache" => bad(objc >= 3, "option ?arg?"),
        "collate" => bad(objc == 4, "NAME SCRIPT"),
        "collation_needed" => bad(objc == 3, "SCRIPT"),
        "complete" | "onecolumn" => bad(objc == 3, "SQL"),
        "config" => bad(objc <= 4, "?OPTION? ?BOOLEAN?"),
        "copy" => bad((5..=7).contains(&objc), "CONFLICT-ALGORITHM TABLE FILENAME ?SEPARATOR? ?NULLINDICATOR?"),
        "deserialize" => bad(objc >= 3, "?DATABASE? VALUE"),
        "enable_load_extension" => bad(objc == 3, "BOOLEAN"),
        // (eval: DB_EVAL removes its options before it counts the arguments; see db_eval)
        "function" => bad(objc >= 4, "NAME ?SWITCHES? SCRIPT"),
        "nullvalue" => bad(objc == 2 || objc == 3, "NULLVALUE"),
        "progress" => bad(objc == 2 || objc == 4, "N CALLBACK"),
        "rekey" => bad(objc == 3, "KEY"),
        "serialize" => bad(objc == 2 || objc == 3, "?DATABASE?"),
        "status" => bad(objc == 3, "(step|sort|autoindex)"),
        "timeout" => bad(objc == 3, "MILLISECONDS"),
        "trace_v2" => bad(objc <= 4, "?CALLBACK? ?MASK?"),
        "transaction" => bad(objc == 3 || objc == 4, "[TYPE] SCRIPT"),
        "unlock_notify" => bad(objc == 2 || objc == 3, "?SCRIPT?"),
        "preupdate" => bad(objc >= 3, "SUB-COMMAND ?ARGS?"),
        _ => None,
    }
}

thread_local! {
    /// `pDb->zNull` of each connection, for the Tcl SQL functions' NULL arguments.
    static DB_NULLVALUES: RefCell<HashMap<u64, String>> = RefCell::new(HashMap::new());
}

fn db_nullvalue(db_id: DbId) -> String {
    DB_NULLVALUES.with(|m| m.borrow().get(&db_id.0).cloned().unwrap_or_default())
}

/// tclsqlite.c DbMain(): the forms that do not open a database (`-version`, `-sourceid`,
/// `-has-codec`) and the argument errors (sqliteCmdUsage(), "unknown option: X"), checked
/// before any connection is opened.
fn tclsqlite_open_usage(invoked_name: &str, args: &[String]) -> TclResult<Option<String>> {
    let usage = || {
        TclControl::Error(format!(
            "wrong # args: should be \"{invoked_name} HANDLE ?FILENAME? ?-vfs VFSNAME? ?-readonly BOOLEAN? ?-create BOOLEAN? ?-nofollow BOOLEAN? ?-nomutex BOOLEAN? ?-fullmutex BOOLEAN? ?-uri BOOLEAN?\""
        ))
    };
    if args.is_empty() {
        return Err(usage());
    }
    if args.len() == 1 {
        match args[0].as_str() {
            "-version" => return Ok(Some(sqliters_types::SQLITE_VERSION.to_string())),
            "-sourceid" => {
                let id = sqliters_types::SQLITE_SOURCE_ID;
                return Ok(Some(id.strip_suffix(" (sqliters)").unwrap_or(id).to_string()));
            }
            "-has-codec" => return Ok(Some("0".to_string())),
            a if a.starts_with('-') => return Err(usage()),
            _ => {}
        }
    }
    let mut have_file = false;
    let mut i = 1;
    while i < args.len() {
        let a = args[i].as_str();
        if !a.starts_with('-') {
            if have_file {
                return Err(usage());
            }
            have_file = true;
            i += 1;
            continue;
        }
        if i == args.len() - 1 {
            return Err(usage());
        }
        let value = args[i + 1].as_str();
        match a {
            "-key" | "-vfs" => {}
            "-readonly" | "-create" | "-nofollow" | "-nomutex" | "-fullmutex" | "-uri" | "-translatefilename" => {
                parse_tcl_bool(value).map_err(TclControl::Error)?;
            }
            _ => return Err(TclControl::Error(format!("unknown option: {a}"))),
        }
        i += 2;
    }
    Ok(None)
}

thread_local! {
    /// `pDb->zBindFallback` of each connection.
    static DB_BIND_FALLBACKS: RefCell<HashMap<u64, String>> = RefCell::new(HashMap::new());
}

/// `Tcl_DictObjPut` on the dict held by variable `var` (created when unset).
fn tcl_dict_put(interp: &mut TclInterp, var: &str, key: &str, value: &str) {
    let mut items = interp.get_var(var).ok().and_then(|v| crate::list::parse_list(&v).ok()).unwrap_or_default();
    match items.chunks(2).position(|kv| kv[0] == key) {
        Some(i) if i * 2 + 1 < items.len() => items[i * 2 + 1] = value.to_string(),
        _ => {
            items.push(key.to_string());
            items.push(value.to_string());
        }
    }
    let _ = interp.set_var(var, format_list(&items));
}

/// `Tcl_DictObjRemove` on the dict held by variable `var`.
fn tcl_dict_remove(interp: &mut TclInterp, var: &str, key: &str) {
    let Ok(v) = interp.get_var(var) else { return };
    let items = crate::list::parse_list(&v).unwrap_or_default();
    let kept: Vec<String> = items.chunks(2).filter(|kv| kv[0] != key).flatten().cloned().collect();
    let _ = interp.set_var(var, format_list(&kept));
}

thread_local! {
    /// test_blob.c handles: sqlite3TestPtrToText() text -> (blob, owning connection).
    static API_BLOBS: RefCell<HashMap<String, (Blob, DbId)>> = RefCell::new(HashMap::new());
    static API_BLOB_SEQ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The result of a sqlite3_blob_* call on the handle `blobHandleFromObj()` finds.
enum TestBlobCall {
    /// A NULL handle (empty, "0", or a pointer text that names nothing).
    Null,
    Done(Result<String, SqliteError>, Option<DbId>),
}

/// test_blob.c / test1.c sqlite3_blob_* commands over vdbeblob.c.
fn cmd_test_blob(host: &SharedHost, interp: &mut TclInterp, cmd: &str, args: &[String], mut scope: Option<&mut dyn ScopedScalarSql>) -> TclResult<String> {
    let usage = |u: &str| TclControl::Error(format!("wrong # args: should be \"{cmd} {u}\""));
    let int_arg = |a: &str| {
        parse_tcl_int(a.trim()).ok_or_else(|| TclControl::Error(format!("expected integer but got \"{a}\"")))
    };
    let err_name = |h: &SqliteTestHost, db: Option<DbId>, e: &SqliteError| {
        let code = db.map_or(e.extended_code & 0xff, |d| h.db_result_code(d, e.code as i32, e.extended_code));
        sqlite_err_name(code).to_string()
    };
    if cmd == "sqlite3_blob_open" {
        let [dbn, zdb, table, column, rowid, flags, var] = args else {
            return Err(usage("DB DATABASE TABLE COLUMN ROWID FLAGS VARNAME"));
        };
        let db_id = host.borrow().resolve_db_id(dbn).ok_or_else(|| TclControl::Error(format!("no such db: {dbn}")))?;
        let rowid = int_arg(rowid)?;
        let flags = int_arg(flags)?;
        let conn = checkout_db_conn(host, db_id)?.0;
        let opened = {
            let _interp_guard = enter_interp_scope(interp);
            conn.blob_open(zdb, table, column, rowid, flags != 0)
        };
        drop(conn);
        // sqlite3_blob_open(): sqlite3ErrorWithMsg(db, rc, zErr) / sqlite3Error(db, SQLITE_OK)
        match &opened {
            Ok(_) => host.borrow_mut().clear_db_error(db_id),
            Err(e) => {
                host.borrow_mut().set_db_error(db_id, e.code as i32, e.extended_code, e.message.clone());
            }
        }
        match opened {
            Ok(blob) => {
                let token = if var.is_empty() {
                    String::new()
                } else {
                    let n = API_BLOB_SEQ.with(|c| {
                        c.set(c.get() + 1);
                        c.get()
                    });
                    format!("ptr:0xb10b{n:x}")
                };
                if token.is_empty() {
                    let _ = blob.close();
                } else {
                    API_BLOBS.with(|m| m.borrow_mut().insert(token.clone(), (blob, db_id)));
                    interp.set_var(var, token).map_err(TclControl::Error)?;
                }
                Ok(String::new())
            }
            Err(e) => {
                if !var.is_empty() {
                    interp.set_var(var, "0".to_string()).map_err(TclControl::Error)?;
                }
                let h = host.borrow();
                Err(TclControl::Error(err_name(&h, Some(db_id), &e)))
            }
        }
    } else {
        let handle = args.first().ok_or_else(|| usage("HANDLE"))?;
        // (Tcl_Flush(pChan), its result ignored)
        {
            let _scope = enter_interp_scope(interp);
            let _ = incrblob_flush(host, handle);
        }
        let run = |f: &mut dyn FnMut(&mut Blob) -> Result<String, SqliteError>| -> TestBlobCall {
            if let Some(ch) = host.borrow_mut().incrblobs.get_mut(handle.as_str()) {
                // (Tcl_Flush + Tcl_Seek(channel, 0, SEEK_SET) on the channel first)
                ch.pos = 0;
                ch.rbuf.clear();
                ch.eof = false;
                let db = ch.owner_db_id;
                return TestBlobCall::Done(f(&mut ch.blob), Some(db));
            }
            API_BLOBS.with(|m| match m.borrow_mut().get_mut(handle.as_str()) {
                Some((blob, db)) => TestBlobCall::Done(f(blob), Some(*db)),
                None => TestBlobCall::Null,
            })
        };
        match cmd {
            "sqlite3_blob_close" => {
                if args.len() != 1 {
                    return Err(usage("HANDLE"));
                }
                let taken = API_BLOBS.with(|m| m.borrow_mut().remove(handle.as_str()));
                let mut close_blob = |blob: Blob| match scope.as_mut() {
                    Some(scope) => scope.blob_close(blob),
                    None => blob.close(),
                };
                let closed = match taken {
                    Some((blob, db)) => Some((close_blob(blob), Some(db))),
                    None => {
                        let ch = host.borrow_mut().incrblobs.remove(handle.as_str());
                        ch.map(|ch| (close_blob(ch.blob), Some(ch.owner_db_id)))
                    }
                };
                // sqlite3_blob_close() -> sqlite3VdbeFinalize(): sqlite3VdbeReset() leaves the
                // statement's result in the connection (the error, or db->errCode = SQLITE_OK)
                Ok(match closed {
                    Some((Err(e), Some(db))) => {
                        host.borrow_mut().set_db_error(db, e.code as i32, e.extended_code, e.message.clone());
                        err_name(&host.borrow(), Some(db), &e)
                    }
                    Some((Ok(()), Some(db))) => {
                        host.borrow_mut().clear_db_error(db);
                        String::new()
                    }
                    _ => String::new(),
                })
            }
            "sqlite3_blob_bytes" => {
                if args.len() != 1 {
                    return Err(usage("HANDLE"));
                }
                Ok(match run(&mut |b| Ok(b.bytes().to_string())) {
                    TestBlobCall::Null => "0".to_string(),
                    TestBlobCall::Done(r, _) => r.unwrap_or_else(|_| "0".to_string()),
                })
            }
            "sqlite3_blob_read" | "sqlite3_blob_write" | "sqlite3_blob_reopen" => {
                let read = cmd == "sqlite3_blob_read";
                let write = cmd == "sqlite3_blob_write";
                let ok_len = if read { args.len() == 3 } else if write { matches!(args.len(), 3 | 4) } else { args.len() == 2 };
                if !ok_len {
                    return Err(usage(if read { "CHANNEL OFFSET N" } else if write { "HANDLE OFFSET DATA ?NDATA?" } else { "CHANNEL ROWID" }));
                }
                // (blobReadWrite(): a negative offset or length is out of range: SQLITE_ERROR)
                let range_err = || SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str());
                let result = if read {
                    let (off, n) = (int_arg(&args[1])?, int_arg(&args[2])?);
                    run(&mut |b| {
                        if off < 0 || n < 0 {
                            return Err(range_err());
                        }
                        let mut buf = vec![0u8; n as usize];
                        b.read_at(&mut buf, off as usize)?;
                        Ok(buf.into_iter().map(char::from).collect())
                    })
                } else if write {
                    let off = int_arg(&args[1])?;
                    let data: Vec<u8> = args[2].chars().map(|c| (c as u32 & 0xff) as u8).collect();
                    let n = match args.get(3) { Some(a) => int_arg(a)?, None => data.len() as i64 };
                    run(&mut |b| {
                        if off < 0 || n < 0 {
                            return Err(range_err());
                        }
                        let n = (n as usize).min(data.len());
                        b.write_at(&data[..n], off as usize)?;
                        Ok(String::new())
                    })
                } else {
                    let rowid = int_arg(&args[1])?;
                    run(&mut |b| b.reopen(rowid).map(|()| String::new()))
                };
                // blobReadWrite(): sqlite3Error(db, rc) leaves the code with its default message;
                // sqlite3_blob_reopen(): sqlite3ErrorWithMsg(db, rc, zErr)
                match result {
                    TestBlobCall::Null => Err(TclControl::Error("SQLITE_MISUSE".to_string())),
                    TestBlobCall::Done(Ok(v), db) => {
                        if let Some(db) = db {
                            host.borrow_mut().clear_db_error(db);
                        }
                        if read {
                            interp.last_result_is_bytearray = true;
                        }
                        Ok(v)
                    }
                    TestBlobCall::Done(Err(e), db) => {
                        if let Some(db) = db {
                            // (blobReadWriteRetry: sqlite3ErrorWithMsg(db, rc, zErr) with the text of
                            // blobSeekToRow(); every other failure is sqlite3Error(db, rc))
                            let seek_msg = e.message.starts_with("no such rowid: ")
                                || e.message.starts_with("cannot open value of type ");
                            let msg = if cmd == "sqlite3_blob_reopen" || seek_msg { e.message.clone() } else { e.code.as_str().to_string() };
                            host.borrow_mut().set_db_error(db, e.code as i32, e.extended_code, msg);
                        }
                        Err(TclControl::Error(err_name(&host.borrow(), db, &e)))
                    }
                }
            }
            _ => unreachable!(),
        }
    }
}

/// testfixture links `sqlite_like_count` to func.c's `sqlite3_like_count` (Tcl_LinkVar): add
/// the likeFunc() comparisons run since the last step.
pub(crate) fn flush_like_count(interp: &mut TclInterp) {
    // vdbe.c sqlite3_search_count (Tcl_LinkVar sqlite_search_count)
    let s = sqliters_vdbe::functions::take_search_count();
    if s != 0 {
        let var = "::sqlite_search_count";
        let prev = interp.get_var(var).ok().and_then(|v| v.trim().parse::<i64>().ok()).unwrap_or(0);
        let _ = interp.set_var(var, (prev + s).to_string());
    }
    // vdbe.c sqlite3_sort_count (Tcl_LinkVar sqlite_sort_count)
    let t = sqliters_vdbe::functions::take_sort_count();
    if t != 0 {
        let var = "::sqlite_sort_count";
        let prev = interp.get_var(var).ok().and_then(|v| v.trim().parse::<i64>().ok()).unwrap_or(0);
        let _ = interp.set_var(var, (prev + t).to_string());
    }
    // vdbe.c sqlite3_max_blobsize (Tcl_LinkVar sqlite3_max_blobsize)
    let b = sqliters_vdbe::functions::take_max_blobsize();
    if b != 0 {
        let var = "::sqlite3_max_blobsize";
        let prev = interp.get_var(var).ok().and_then(|v| v.trim().parse::<i64>().ok()).unwrap_or(0);
        if i64::from(b) > prev {
            let _ = interp.set_var(var, b.to_string());
        }
    }
    // vdbe.c sqlite3_found_count (Tcl_LinkVar sqlite_found_count)
    let f = sqliters_vdbe::functions::take_found_count();
    if f != 0 {
        let var = "::sqlite_found_count";
        let prev = interp.get_var(var).ok().and_then(|v| v.trim().parse::<i64>().ok()).unwrap_or(0);
        let _ = interp.set_var(var, (prev + f).to_string());
    }
    let n = sqliters_vdbe::functions::take_like_compare_count();
    if n == 0 {
        return;
    }
    let var = "::sqlite_like_count";
    let prev = interp.get_var(var).ok().and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(0);
    let _ = interp.set_var(var, (prev + n as i64).to_string());
}

/// test1.c testHexToInt()
fn test_hex_to_int(h: u8) -> u8 {
    match h {
        b'0'..=b'9' => h - b'0',
        b'a'..=b'f' => h - b'a' + 10,
        b'A'..=b'F' => h - b'A' + 10,
        _ => 0,
    }
}

/// test_quota.c quotaStrglob: `*`, `?`, `[...]` / `[^...]` with ranges, and `/` matching
/// either slash. Bytes compare as C's (signed) `char`; the end of a slice is C's NUL.
pub(crate) fn quota_strglob(glob: &[u8], z: &[u8]) -> bool {
    let ch = |s: &[u8], i: usize| -> i32 { i32::from(s.get(i).copied().unwrap_or(0) as i8) };
    let (mut gi, mut zi) = (0usize, 0usize);
    loop {
        let c = ch(glob, gi);
        gi += 1;
        if c == 0 {
            break;
        }
        if c == i32::from(b'*') {
            let mut c;
            loop {
                c = ch(glob, gi);
                gi += 1;
                if c != i32::from(b'*') && c != i32::from(b'?') {
                    break;
                }
                if c == i32::from(b'?') {
                    let zc = ch(z, zi);
                    zi += 1;
                    if zc == 0 {
                        return false;
                    }
                }
            }
            if c == 0 {
                return true;
            } else if c == i32::from(b'[') {
                while ch(z, zi) != 0 && !quota_strglob(&glob[gi - 1..], &z[zi.min(z.len())..]) {
                    zi += 1;
                }
                return ch(z, zi) != 0;
            }
            let cx = if c == i32::from(b'/') { i32::from(b'\\') } else { c };
            loop {
                let mut c2 = ch(z, zi);
                zi += 1;
                if c2 == 0 {
                    return false;
                }
                while c2 != c && c2 != cx {
                    c2 = ch(z, zi);
                    zi += 1;
                    if c2 == 0 {
                        return false;
                    }
                }
                if quota_strglob(glob.get(gi..).unwrap_or(&[]), z.get(zi..).unwrap_or(&[])) {
                    return true;
                }
            }
        } else if c == i32::from(b'?') {
            let zc = ch(z, zi);
            zi += 1;
            if zc == 0 {
                return false;
            }
        } else if c == i32::from(b'[') {
            let mut prior_c = 0;
            let mut seen = false;
            let mut invert = false;
            let c = ch(z, zi);
            zi += 1;
            if c == 0 {
                return false;
            }
            let mut c2 = ch(glob, gi);
            gi += 1;
            if c2 == i32::from(b'^') {
                invert = true;
                c2 = ch(glob, gi);
                gi += 1;
            }
            if c2 == i32::from(b']') {
                if c == i32::from(b']') {
                    seen = true;
                }
                c2 = ch(glob, gi);
                gi += 1;
            }
            while c2 != 0 && c2 != i32::from(b']') {
                if c2 == i32::from(b'-') && ch(glob, gi) != i32::from(b']') && ch(glob, gi) != 0 && prior_c > 0 {
                    c2 = ch(glob, gi);
                    gi += 1;
                    if c >= prior_c && c <= c2 {
                        seen = true;
                    }
                    prior_c = 0;
                } else {
                    if c == c2 {
                        seen = true;
                    }
                    prior_c = c2;
                }
                c2 = ch(glob, gi);
                gi += 1;
            }
            if c2 == 0 || !(seen ^ invert) {
                return false;
            }
        } else if c == i32::from(b'/') {
            let zc = ch(z, zi);
            if zc != i32::from(b'/') && zc != i32::from(b'\\') {
                return false;
            }
            zi += 1;
        } else {
            let zc = ch(z, zi);
            zi += 1;
            if c != zc {
                return false;
            }
        }
    }
    ch(z, zi) == 0
}
