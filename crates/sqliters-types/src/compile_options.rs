//! Diagnostic profile of the pinned SQLite 3.54.1 C reference build.
//! COMPILER describes that compatibility target; the Rust toolchain is pinned separately.

pub const SQLITE_REFERENCE_COMPILE_OPTIONS: &[&str] = &[
    "ATOMIC_INTRINSICS=1",
    "COMPILER=gcc-15.2.0",
    "DEFAULT_AUTOVACUUM",
    "DEFAULT_CACHE_SIZE=-2000",
    "DEFAULT_FILE_FORMAT=4",
    "DEFAULT_JOURNAL_SIZE_LIMIT=-1",
    "DEFAULT_MMAP_SIZE=0",
    "DEFAULT_PAGE_SIZE=4096",
    "DEFAULT_PCACHE_INITSZ=20",
    "DEFAULT_RECURSIVE_TRIGGERS",
    "DEFAULT_SECTOR_SIZE=4096",
    "DEFAULT_SYNCHRONOUS=2",
    "DEFAULT_WAL_AUTOCHECKPOINT=1000",
    "DEFAULT_WAL_SYNCHRONOUS=2",
    "DEFAULT_WORKER_THREADS=0",
    "DIRECT_OVERFLOW_READ",
    "MALLOC_SOFT_LIMIT=1024",
    "MAX_ATTACHED=10",
    "MAX_COLUMN=2000",
    "MAX_COMPOUND_SELECT=500",
    "MAX_DEFAULT_PAGE_SIZE=8192",
    "MAX_EXPR_DEPTH=1000",
    "MAX_FUNCTION_ARG=1000",
    "MAX_LENGTH=1000000000",
    "MAX_LIKE_PATTERN_LENGTH=50000",
    "MAX_MMAP_SIZE=0x1000000000",
    "MAX_PAGE_COUNT=0xfffffffe",
    "MAX_PAGE_SIZE=65536",
    "MAX_RECURSION=1000",
    "MAX_SCHEMA=10000000",
    "MAX_SQL_LENGTH=1000000000",
    "MAX_TRIGGER_DEPTH=1000",
    "MAX_VARIABLE_NUMBER=32766",
    "MAX_VDBE_OP=250000000",
    "MAX_WORKER_THREADS=8",
    "MUTEX_PTHREADS",
    "SYSTEM_MALLOC",
    "TEMP_STORE=1",
    "THREADSAFE=1",
];

// SQLITE_ENABLE_FTS3 / _FTS4 / _FTS3_PARENTHESIS / _FTS3_TOKENIZER: compile-time options of C
// (the `fts3`, `fts4`, `fts3-parenthesis` and `fts3-tokenizer` features). The Tcl test binaries
// (testfixture is built with FTS3 and FTS4) switch them on at start, as dbpage; so a feature
// unified in by a dev-dependency does not change the library's own build.
const FTS3_BITS: [(&str, u8); 4] = [
    ("ENABLE_FTS3", 1),
    ("ENABLE_FTS3_PARENTHESIS", 2),
    ("ENABLE_FTS3_TOKENIZER", 4),
    ("ENABLE_FTS4", 8),
];
static FTS3_OPTIONS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(
    (cfg!(feature = "fts3") as u8)
        | ((cfg!(feature = "fts3-parenthesis") as u8) << 1)
        | ((cfg!(feature = "fts3-tokenizer") as u8) << 2)
        | ((cfg!(feature = "fts4") as u8) << 3),
);

/// Sets the FTS3 options (`ENABLE_FTS3`, `ENABLE_FTS3_PARENTHESIS`, `ENABLE_FTS3_TOKENIZER`,
/// `ENABLE_FTS4`) of this build.
pub fn set_fts3_options(fts3: bool, parenthesis: bool, tokenizer: bool, fts4: bool) {
    let v = u8::from(fts3) | (u8::from(parenthesis) << 1) | (u8::from(tokenizer) << 2) | (u8::from(fts4) << 3);
    FTS3_OPTIONS.store(v, std::sync::atomic::Ordering::Relaxed);
}

/// sqliteInt.h: "#if defined(SQLITE_ENABLE_FTS4) && !defined(SQLITE_ENABLE_FTS3)  #define
/// SQLITE_ENABLE_FTS3 1": the FTS3 code is in the build when either option is.
pub fn fts3_enabled() -> bool {
    FTS3_OPTIONS.load(std::sync::atomic::Ordering::Relaxed) & (1 | 8) != 0
}

/// `SQLITE_ENABLE_FTS3_PARENTHESIS`
pub fn fts3_parenthesis_option() -> bool {
    FTS3_OPTIONS.load(std::sync::atomic::Ordering::Relaxed) & 2 != 0
}

/// `SQLITE_ENABLE_FTS3_TOKENIZER`
pub fn fts3_tokenizer_option() -> bool {
    FTS3_OPTIONS.load(std::sync::atomic::Ordering::Relaxed) & 4 != 0
}

// SQLITE_ENABLE_FTS5 / _RTREE / _DBSTAT_VTAB / _MATH_FUNCTIONS: compile-time options of C (the
// `fts5`, `rtree`, `dbstat-vtab` and `math-functions` features; the reference shell
// `sqlite3_ext` has all four, the bare `sqlite3` none). The Tcl test binaries switch them on
// at start as testfixture has them, as the FTS3 options.
const EXT_BITS: [(&str, u8); 7] = [
    ("ENABLE_FTS5", 1),
    ("ENABLE_RTREE", 2),
    ("ENABLE_DBSTAT_VTAB", 4),
    ("ENABLE_MATH_FUNCTIONS", 8),
    // SQLITE_ENABLE_GEOPOLY (ext/rtree/geopoly.c, part of the R-Tree module)
    ("ENABLE_GEOPOLY", 16),
    // SQLITE_ENABLE_CARRAY (src/carray.c, part of the core in C)
    ("ENABLE_CARRAY", 32),
    // SQLITE_ENABLE_DBPAGE_VTAB (src/dbpage.c; bit 6 is SERIES_CONSTRAINT_VERIFY, not listed)
    ("ENABLE_DBPAGE_VTAB", 128),
];
static EXT_OPTIONS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(
    (cfg!(feature = "fts5") as u8)
        | ((cfg!(feature = "rtree") as u8) << 1)
        | ((cfg!(feature = "dbstat-vtab") as u8) << 2)
        | ((cfg!(feature = "math-functions") as u8) << 3)
        | ((cfg!(feature = "geopoly") as u8) << 4)
        | ((cfg!(feature = "carray") as u8) << 5)
        | ((cfg!(feature = "dbpage-vtab") as u8) << 7),
);
// (The Tcl binaries build only the code (`geopoly-code`, `carray-code` of sqliters-core) and
// switch the options on with `set_geopoly_option` / `set_carray_option`.)

/// Sets the `ENABLE_FTS5`, `ENABLE_RTREE`, `ENABLE_DBSTAT_VTAB` and `ENABLE_MATH_FUNCTIONS`
/// options of this build.
pub fn set_ext_options(fts5: bool, rtree: bool, dbstat: bool, math: bool) {
    let v = u8::from(fts5) | (u8::from(rtree) << 1) | (u8::from(dbstat) << 2) | (u8::from(math) << 3);
    // (the other bits keep their value)
    let _ = EXT_OPTIONS.try_update(std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed, |old| {
        Some((old & !15) | v)
    });
}

/// Sets the `ENABLE_GEOPOLY` option of this build (the Tcl test binaries switch it on at
/// start, as testfixture has it; it is only effective together with `ENABLE_RTREE`).
pub fn set_geopoly_option(geopoly: bool) {
    let _ = EXT_OPTIONS.try_update(std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed, |old| {
        Some((old & !16) | (u8::from(geopoly) << 4))
    });
}

/// Sets the `ENABLE_DBPAGE_VTAB` option of this build (the Tcl test binaries switch it on at
/// start, as testfixture has it).
pub fn set_dbpage_option(on: bool) {
    let _ = EXT_OPTIONS.try_update(std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed, |old| {
        Some((old & !128) | (u8::from(on) << 7))
    });
}

/// `SQLITE_ENABLE_DBPAGE_VTAB`
pub fn dbpage_enabled() -> bool {
    EXT_OPTIONS.load(std::sync::atomic::Ordering::Relaxed) & 128 != 0
}

/// `SQLITE_ENABLE_FTS5`
pub fn fts5_enabled() -> bool {
    EXT_OPTIONS.load(std::sync::atomic::Ordering::Relaxed) & 1 != 0
}

/// `SQLITE_ENABLE_RTREE`
pub fn rtree_enabled() -> bool {
    EXT_OPTIONS.load(std::sync::atomic::Ordering::Relaxed) & 2 != 0
}

/// Sets the `ENABLE_CARRAY` option of this build (the Tcl test binaries switch it on at start,
/// as testfixture has it).
pub fn set_carray_option(carray: bool) {
    let _ = EXT_OPTIONS.try_update(std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed, |old| {
        Some((old & !32) | (u8::from(carray) << 5))
    });
}

/// Sets `SQLITE_SERIES_CONSTRAINT_VERIFY=1` (main.mk:1848, testfixture only): series.c then
/// leaves the start=, stop= and step= constraints to the core to verify.
pub fn set_series_constraint_verify(v: bool) {
    let _ = EXT_OPTIONS.try_update(std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed, |old| {
        Some((old & !64) | (u8::from(v) << 6))
    });
}

/// `SQLITE_SERIES_CONSTRAINT_VERIFY`
pub fn series_constraint_verify() -> bool {
    EXT_OPTIONS.load(std::sync::atomic::Ordering::Relaxed) & 64 != 0
}

/// `SQLITE_ENABLE_CARRAY`
pub fn carray_enabled() -> bool {
    EXT_OPTIONS.load(std::sync::atomic::Ordering::Relaxed) & 32 != 0
}

/// `SQLITE_ENABLE_GEOPOLY` (rtree.c:4436: `sqlite3_geopoly_init()` runs inside the R-Tree
/// initialisation, so it needs `SQLITE_ENABLE_RTREE` too)
pub fn geopoly_enabled() -> bool {
    EXT_OPTIONS.load(std::sync::atomic::Ordering::Relaxed) & 18 == 18
}

/// `SQLITE_ENABLE_DBSTAT_VTAB`
pub fn dbstat_vtab_enabled() -> bool {
    EXT_OPTIONS.load(std::sync::atomic::Ordering::Relaxed) & 4 != 0
}

/// `SQLITE_ENABLE_MATH_FUNCTIONS`
pub fn math_functions_enabled() -> bool {
    EXT_OPTIONS.load(std::sync::atomic::Ordering::Relaxed) & 8 != 0
}

// SQLITE_ENABLE_PREUPDATE_HOOK / SQLITE_ENABLE_SESSION: compile-time options of C (the
// `preupdate-hook` and `session` features; testfixture has both, the reference shells
// neither). The Tcl test binaries switch them on at start, as the options above.
const SESSION_BITS: [(&str, u8); 2] = [("ENABLE_PREUPDATE_HOOK", 1), ("ENABLE_SESSION", 2)];
static SESSION_OPTIONS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(
    (cfg!(feature = "preupdate-hook") as u8) | ((cfg!(feature = "session") as u8) << 1),
);

/// Sets the `ENABLE_PREUPDATE_HOOK` and `ENABLE_SESSION` options of this build.
pub fn set_session_options(preupdate_hook: bool, session: bool) {
    SESSION_OPTIONS.store(u8::from(preupdate_hook) | (u8::from(session) << 1), std::sync::atomic::Ordering::Relaxed);
}

/// `SQLITE_ENABLE_PREUPDATE_HOOK`
pub fn preupdate_hook_enabled() -> bool {
    SESSION_OPTIONS.load(std::sync::atomic::Ordering::Relaxed) & 1 != 0
}

/// `SQLITE_ENABLE_SESSION`
pub fn session_enabled() -> bool {
    SESSION_OPTIONS.load(std::sync::atomic::Ordering::Relaxed) & 2 != 0
}


// SQLITE_DEBUG and SQLITE_ENABLE_STMT_SCANSTATUS: compile-time options of C (the `debug` and
// `stmt-scanstatus` features). testfixture is built with SQLITE_DEBUG (`--debug`), the reference
// shell is not; the Tcl test binaries switch the option on at start, as the options above.
// SQLITE_DEBUG changes the program the code generator emits (OP_Explain always, OP_Abortable,
// OP_ReleaseReg, the OPFLAG_NOCHNG_MAGIC p5 flag).
const BUILD_BITS: [(&str, u8); 2] = [("DEBUG", 1), ("ENABLE_STMT_SCANSTATUS", 2)];
static BUILD_OPTIONS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(
    (cfg!(feature = "debug") as u8) | ((cfg!(feature = "stmt-scanstatus") as u8) << 1),
);

/// Sets the `DEBUG` (SQLITE_DEBUG) option of this build.
pub fn set_debug_option(on: bool) {
    let _ = BUILD_OPTIONS.try_update(std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed, |old| {
        Some((old & !1) | u8::from(on))
    });
}

/// `SQLITE_DEBUG`
pub fn debug_enabled() -> bool {
    BUILD_OPTIONS.load(std::sync::atomic::Ordering::Relaxed) & 1 != 0
}

/// `SQLITE_ENABLE_STMT_SCANSTATUS`
pub fn stmt_scanstatus_enabled() -> bool {
    BUILD_OPTIONS.load(std::sync::atomic::Ordering::Relaxed) & 2 != 0
}

// SQLITE_ENABLE_TREETRACE / SQLITE_ENABLE_WHERETRACE runtime masks
// (`sqlite3TreeTrace` / `sqlite3WhereTrace`, `SQLITE_TESTCTRL_TRACEFLAGS`).
static TREE_TRACE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static WHERE_TRACE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Sets `sqlite3TreeTrace` (`SQLITE_TESTCTRL_TRACEFLAGS` kind 1) and returns the previous mask.
pub fn set_tree_trace(mask: u32) -> u32 {
    TREE_TRACE.swap(mask, std::sync::atomic::Ordering::Relaxed)
}

/// Returns the active `sqlite3TreeTrace` mask.
pub fn tree_trace() -> u32 {
    TREE_TRACE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Sets `sqlite3WhereTrace` (`SQLITE_TESTCTRL_TRACEFLAGS` kind 3) and returns the previous mask.
pub fn set_where_trace(mask: u32) -> u32 {
    WHERE_TRACE.swap(mask, std::sync::atomic::Ordering::Relaxed)
}

/// Returns the active `sqlite3WhereTrace` mask.
pub fn where_trace() -> u32 {
    WHERE_TRACE.load(std::sync::atomic::Ordering::Relaxed)
}

// SQLITE_ENABLE_STMTVTAB (ext/misc/stmt.c, main.c:58): enabled in testfixture builds.
static STMTVTAB_OPTION: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Sets `SQLITE_ENABLE_STMTVTAB` (`ext/misc/stmt.c`).
pub fn set_stmtvtab_option(on: bool) {
    STMTVTAB_OPTION.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// `SQLITE_ENABLE_STMTVTAB`
pub fn stmtvtab_enabled() -> bool {
    STMTVTAB_OPTION.load(std::sync::atomic::Ordering::Relaxed)
}

// SQLITE_ENABLE_BYTECODE_VTAB (`src/vdbevtab.c`): `bytecode` and `tables_used` virtual tables.
static BYTECODE_VTAB_OPTION: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(cfg!(feature = "bytecode-vtab"));

/// Sets `SQLITE_ENABLE_BYTECODE_VTAB` (`src/vdbevtab.c`).
pub fn set_bytecode_vtab_option(on: bool) {
    BYTECODE_VTAB_OPTION.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// `SQLITE_ENABLE_BYTECODE_VTAB`
pub fn bytecode_vtab_enabled() -> bool {
    BYTECODE_VTAB_OPTION.load(std::sync::atomic::Ordering::Relaxed)
}

// SQLITE_ENABLE_EXPLAIN_COMMENTS (`vdbeaux.c:1762`): EXPLAIN / bytecode() comment column.
static EXPLAIN_COMMENTS_OPTION: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(cfg!(feature = "explain-comments"));

/// Sets `SQLITE_ENABLE_EXPLAIN_COMMENTS` (`vdbeaux.c:1762`).
pub fn set_explain_comments_option(on: bool) {
    EXPLAIN_COMMENTS_OPTION.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// `SQLITE_ENABLE_EXPLAIN_COMMENTS`
#[inline]
pub fn explain_comments_enabled() -> bool {
    EXPLAIN_COMMENTS_OPTION.load(std::sync::atomic::Ordering::Relaxed)
}

// SQLITE_ENABLE_SNAPSHOT (`wal.c`/`main.c`): off by default in cli-ref, enabled at runtime
// by `sqlite3_rsync` or at compile time by the `snapshot` feature.
static SNAPSHOT_OPTION: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(cfg!(feature = "snapshot"));

/// Sets `SQLITE_ENABLE_SNAPSHOT` for this process (`sqlite3_rsync` enables it at start).
pub fn set_snapshot_option(on: bool) {
    SNAPSHOT_OPTION.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// `SQLITE_ENABLE_SNAPSHOT`
#[inline]
pub fn snapshot_enabled() -> bool {
    SNAPSHOT_OPTION.load(std::sync::atomic::Ordering::Relaxed)
}

// SQLITE_ENABLE_RBU (`ext/rbu/sqlite3rbu.c`): off by default in cli-ref, enabled at runtime
// by the standalone `rbu` binary or at compile time by the `rbu` feature.
static RBU_OPTION: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(cfg!(feature = "rbu"));

/// Sets `SQLITE_ENABLE_RBU` for this process (`rbu` binary enables it at start).
pub fn set_rbu_option(on: bool) {
    RBU_OPTION.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// `SQLITE_ENABLE_RBU`
#[inline]
pub fn rbu_enabled() -> bool {
    RBU_OPTION.load(std::sync::atomic::Ordering::Relaxed)
}

/// `SQLITE_ENABLE_UNKNOWN_SQL_FUNCTION` (`func.c`/`resolve.c`/`expr.c`).
pub const fn unknown_sql_function_enabled() -> bool {
    cfg!(feature = "unknown-sql-function")
}

/// `SQLITE_ENABLE_OFFSET_SQL_FUNC` (`func.c`/`expr.c`/`where.c`/`vdbe.c`).
pub const fn offset_sql_func_enabled() -> bool {
    cfg!(feature = "offset-sql-func")
}

/// `SQLITE_ENABLE_FILESTAT` (`func.c:3274`, `os_unix.c:4300`).
pub const fn filestat_enabled() -> bool {
    cfg!(feature = "filestat")
}

/// `SQLITE_ENABLE_WALSTAT` (`func.c:3327`, `wal.c:4774`).
pub const fn walstat_enabled() -> bool {
    cfg!(feature = "walstat")
}

/// `SQLITE_DEFAULT_SORTERREF_SIZE` (`sqliteInt.h:806`): default `0x7fffffff` until configured
/// via `SQLITE_CONFIG_SORTERREF_SIZE` (`main.c:739-748`).
pub const SQLITE_DEFAULT_SORTERREF_SIZE: u32 = 0x7fff_ffff;

static SORTERREF_SIZE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(SQLITE_DEFAULT_SORTERREF_SIZE);

/// `sqlite3GlobalConfig.szSorterRef` (`global.c:297`, `SQLITE_ENABLE_SORTER_REFERENCES`).
#[inline]
pub fn sorterref_size() -> u32 {
    SORTERREF_SIZE.load(std::sync::atomic::Ordering::Relaxed)
}

/// `sqlite3_config(SQLITE_CONFIG_SORTERREF_SIZE, iVal)` (`main.c:739-748`).
pub fn set_sorterref_size(val: i32) {
    let sz = if val < 0 {
        SQLITE_DEFAULT_SORTERREF_SIZE
    } else {
        val as u32
    };
    SORTERREF_SIZE.store(sz, std::sync::atomic::Ordering::Relaxed);
}

/// `sqlite3Tuning[28]` (`global.c:350-379`, `SQLITE_DEBUG || SQLITE_ENABLE_TUNING`):
/// index 0 holds the parameter count (`27`), indices `1..=27` hold the query planner tuning
/// defaults synchronized with `Tuning(D, ID)` in `select.c` and `where.c`.
pub const SQLITE_TUNING_DEFAULTS: [i32; 28] = [
    27, // 0: Number of tuning parameters
    30, // 1: select.c:8860
    20, // 2: where.c:2300
    20, // 3: where.c:2333
    46, // 4: where.c:3441
    10, // 5: where.c:3493
    10, // 6: where.c:3613
    10, // 7: where.c:3642
    42, // 8: where.c:3733
    5,  // 9: where.c:3747
    16, // 10: where.c:4332
    3,  // 11: where.c:4215
    28, // 12: where.c:4260
    25, // 13: where.c:4262
    43, // 14: where.c:4272
    1,  // 15: where.c:5111
    10, // 16: where.c:5775
    6,  // 17: where.c:5777
    10, // 18: where.c:5785-5786
    5,  // 19: where.c:6082
    3,  // 20: where.c:6199
    2,  // 21: where.c:6207
    33, // 22: where.c:6603
    39, // 23: where.c:6629
    30, // 24: where.c:7343
    18, // 25: where.c:6005
    12, // 26: where.c:6007
    48, // 27: where.c:6131
];

static SQLITE_TUNING: [std::sync::atomic::AtomicI32; 28] = [
    std::sync::atomic::AtomicI32::new(27),
    std::sync::atomic::AtomicI32::new(30),
    std::sync::atomic::AtomicI32::new(20),
    std::sync::atomic::AtomicI32::new(20),
    std::sync::atomic::AtomicI32::new(46),
    std::sync::atomic::AtomicI32::new(10),
    std::sync::atomic::AtomicI32::new(10),
    std::sync::atomic::AtomicI32::new(10),
    std::sync::atomic::AtomicI32::new(42),
    std::sync::atomic::AtomicI32::new(5),
    std::sync::atomic::AtomicI32::new(16),
    std::sync::atomic::AtomicI32::new(3),
    std::sync::atomic::AtomicI32::new(28),
    std::sync::atomic::AtomicI32::new(25),
    std::sync::atomic::AtomicI32::new(43),
    std::sync::atomic::AtomicI32::new(1),
    std::sync::atomic::AtomicI32::new(10),
    std::sync::atomic::AtomicI32::new(6),
    std::sync::atomic::AtomicI32::new(10),
    std::sync::atomic::AtomicI32::new(5),
    std::sync::atomic::AtomicI32::new(3),
    std::sync::atomic::AtomicI32::new(2),
    std::sync::atomic::AtomicI32::new(33),
    std::sync::atomic::AtomicI32::new(39),
    std::sync::atomic::AtomicI32::new(30),
    std::sync::atomic::AtomicI32::new(18),
    std::sync::atomic::AtomicI32::new(12),
    std::sync::atomic::AtomicI32::new(48),
];

/// Whether runtime query planner tuning is active (`SQLITE_DEBUG || SQLITE_ENABLE_TUNING`).
#[inline]
pub fn tuning_enabled() -> bool {
    cfg!(feature = "tuning") || debug_enabled()
}

/// `Tuning(D, ID)` (`sqliteInt.h:4425-4435`): read parameter `id` (`1..=27`) when tuning is
/// enabled, or return the compile-time default `default` directly otherwise.
#[inline]
pub fn tuning(default: i32, id: usize) -> i32 {
    if tuning_enabled() {
        SQLITE_TUNING[id].load(std::sync::atomic::Ordering::Relaxed)
    } else {
        default
    }
}

/// `sqlite3_test_control(SQLITE_TESTCTRL_TUNE, id, piValue)` (`main.c:4899-4912`):
/// returns `true` (`SQLITE_OK`) or `false` (`SQLITE_NOTFOUND` / disabled).
pub fn test_control_tune(id: i32, value: &mut i32) -> bool {
    if !tuning_enabled() {
        return false;
    }
    let n = SQLITE_TUNING[0].load(std::sync::atomic::Ordering::Relaxed);
    if id > n || id < -n {
        return false;
    }
    if id > 0 {
        SQLITE_TUNING[id as usize].store(*value, std::sync::atomic::Ordering::Relaxed);
    } else {
        *value = SQLITE_TUNING[(-id) as usize].load(std::sync::atomic::Ordering::Relaxed);
    }
    true
}

// Testfixture-only compile-time options present in C's `testfixture` (`main.mk` TESTFIXTURE_FLAGS
// + `ctime.c`) but not in the bare reference CLI `sqlite3`. Switched on at start only by the
// Tcl test binaries (`tclsuite` / `testfixture`), matching `set_debug_option` / `set_dbpage_option`.
const TESTFIXTURE_EXTRA_OPTIONS: &[&str] = &[
    "ENABLE_MEMSYS5",
    "ENABLE_PERCENTILE",
    "ENABLE_WHERETRACE",
    "HAVE_ISNAN",
    "NEED_ERR_NAME",
    "NO_SYNC",
    "STRICT_SUBTYPE",
    "TEST",
];
static TESTFIXTURE_OPTIONS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Enables the C `testfixture`-specific `PRAGMA compile_options` entries (`main.mk` / `ctime.c`).
pub fn set_testfixture_options(on: bool) {
    TESTFIXTURE_OPTIONS.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// ctime.c: the options in the sorted order of `sqlite3azCompileOpt`.
pub fn compile_options() -> Vec<&'static str> {
    let sess = SESSION_OPTIONS.load(std::sync::atomic::Ordering::Relaxed);
    let fts3 = FTS3_OPTIONS.load(std::sync::atomic::Ordering::Relaxed);
    let ext = EXT_OPTIONS.load(std::sync::atomic::Ordering::Relaxed);
    let mut v: Vec<&'static str> = SQLITE_REFERENCE_COMPILE_OPTIONS.to_vec();
    for (name, bit) in FTS3_BITS {
        if fts3 & bit != 0 {
            let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
            v.insert(at, name);
        }
    }
    for (name, bit) in EXT_BITS {
        if ext & bit != 0 {
            let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
            v.insert(at, name);
        }
    }
    let build = BUILD_OPTIONS.load(std::sync::atomic::Ordering::Relaxed);
    for (name, bit) in BUILD_BITS {
        if build & bit != 0 {
            let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
            v.insert(at, name);
        }
    }
    for (name, bit) in SESSION_BITS {
        if sess & bit != 0 {
            let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
            v.insert(at, name);
        }
    }
    if STMTVTAB_OPTION.load(std::sync::atomic::Ordering::Relaxed) {
        let name = "ENABLE_STMTVTAB";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if BYTECODE_VTAB_OPTION.load(std::sync::atomic::Ordering::Relaxed) {
        let name = "ENABLE_BYTECODE_VTAB";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if EXPLAIN_COMMENTS_OPTION.load(std::sync::atomic::Ordering::Relaxed) {
        let name = "ENABLE_EXPLAIN_COMMENTS";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "sandbox-function") {
        let name = "ENABLE_SANDBOX_FUNCTION";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "unknown-sql-function") {
        let name = "ENABLE_UNKNOWN_SQL_FUNCTION";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "ordered-set-aggregates") {
        let name = "ENABLE_ORDERED_SET_AGGREGATES";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "hidden-columns") {
        let name = "ENABLE_HIDDEN_COLUMNS";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "offset-sql-func") {
        let name = "ENABLE_OFFSET_SQL_FUNC";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "update-delete-limit") {
        let name = "ENABLE_UPDATE_DELETE_LIMIT";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "normalize") {
        let name = "ENABLE_NORMALIZE";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "cursor-hints") {
        let name = "ENABLE_CURSOR_HINTS";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "null-trim") {
        let name = "ENABLE_NULL_TRIM";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "qpsg") {
        let name = "ENABLE_QPSG";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "costmult") {
        let name = "ENABLE_COSTMULT";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "column-used-mask") {
        let name = "ENABLE_COLUMN_USED_MASK";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "column-metadata") {
        let name = "ENABLE_COLUMN_METADATA";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "stat4") {
        let name = "ENABLE_STAT4";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "sorter-references") {
        let name = "ENABLE_SORTER_REFERENCES";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "tuning") {
        let name = "ENABLE_TUNING";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if SNAPSHOT_OPTION.load(std::sync::atomic::Ordering::Relaxed) {
        let name = "ENABLE_SNAPSHOT";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if RBU_OPTION.load(std::sync::atomic::Ordering::Relaxed) {
        // mkctimec.tcl:170: SQLITE_ENABLE_RBU -> "ENABLE_RBU"
        let name = "ENABLE_RBU";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "unlock-notify") {
        let name = "ENABLE_UNLOCK_NOTIFY";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "memory-management") {
        let name = "ENABLE_MEMORY_MANAGEMENT";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "8-3-names") {
        // ctime.c:202: "ENABLE_8_3_NAMES=" CTIMEOPT_VAL(SQLITE_ENABLE_8_3_NAMES)
        let name = "ENABLE_8_3_NAMES=1";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "oversize-cell-check") {
        let name = "ENABLE_OVERSIZE_CELL_CHECK";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "uri-00-error") {
        let name = "ENABLE_URI_00_ERROR";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "corrupt-pgno") {
        let name = "ENABLE_CORRUPT_PGNO";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "sorter-mmap") {
        let name = "ENABLE_SORTER_MMAP";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "atomic-write") {
        // ctime.c:208-209
        let name = "ENABLE_ATOMIC_WRITE";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "batch-atomic-write") {
        // ctime.c:211-212
        let name = "ENABLE_BATCH_ATOMIC_WRITE";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "multiplex") {
        // ctime.c:292-293
        let name = "ENABLE_MULTIPLEX";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "vfstrace") {
        // ctime.c:367-368
        let name = "ENABLE_VFSTRACE";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "memstatvtab") {
        // ext/misc/memstat.c: SQLITE_ENABLE_MEMSTATVTAB
        let name = "ENABLE_MEMSTATVTAB";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "treetrace") {
        // ctime.c: SQLITE_ENABLE_TREETRACE
        let name = "ENABLE_TREETRACE";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "wheretrace") {
        // ctime.c: SQLITE_ENABLE_WHERETRACE
        let name = "ENABLE_WHERETRACE";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "iotrace") {
        // ctime.c: SQLITE_ENABLE_IOTRACE
        let name = "ENABLE_IOTRACE";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "sqllog") {
        // ctime.c: SQLITE_ENABLE_SQLLOG
        let name = "ENABLE_SQLLOG";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if cfg!(feature = "api-armor") {
        // ctime.c: SQLITE_ENABLE_API_ARMOR
        let name = "ENABLE_API_ARMOR";
        let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
        v.insert(at, name);
    }
    if TESTFIXTURE_OPTIONS.load(std::sync::atomic::Ordering::Relaxed) {
        for &name in TESTFIXTURE_EXTRA_OPTIONS {
            let at = v.iter().position(|&o| o > name).unwrap_or(v.len());
            v.insert(at, name);
        }
    }
    v
}

/// main.c:5264: NULL outside the compiled option array.
pub fn sqlite_compileoption_get(index: i32) -> Option<&'static str> {
    usize::try_from(index).ok().and_then(|i| compile_options().get(i).copied())
}

/// main.c:5231: ASCII case-insensitive prefix, optional SQLITE_, identifier boundary.
pub fn sqlite_compileoption_used(name: &[u8]) -> bool {
    let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    let mut name = &name[..end];
    if name.len() >= 7 && name[..7].eq_ignore_ascii_case(b"SQLITE_") {
        name = &name[7..];
    }
    // sqlite3Strlen30 masks the length after removing the optional prefix.
    name = &name[..name.len() & 0x3fff_ffff];
    compile_options().iter().any(|s| {
        let b = s.as_bytes();
        b.len() >= name.len()
            && b[..name.len()].eq_ignore_ascii_case(name)
            && b.get(name.len()).is_none_or(|&c| {
                !(c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80)
            })
    })
}
