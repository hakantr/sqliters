//! Port of `sqlite/tool/mkctimec.tcl` / `ctime.c` (`sqlite3CompileOptions`,
//! `sqlite3_compileoption_get`, `sqlite3_compileoption_used`).
//!
//! Valued compile-time options (`SQLITE_DEFAULT_*`, `SQLITE_MAX_*`, `SQLITE_TEMP_STORE`,
//! `SQLITE_THREADSAFE`, `SQLITE_COMPILER`, etc.) are read at compile time via `option_env!`,
//! falling back to the C reference defaults when unset. Boolean `ENABLE_*`, `DEBUG`, and
//! `OMIT_*` options are emitted from `cfg!(feature = ...)` and runtime testfixture switches
//! in alphabetical `ctime.c` order (`lsort [array names options]`).

/// Emits `"<NAME>=<VALUE>"` as `&'static str`, reading `option_env!($env)` at compile time
/// and falling back to `$default` when unset (zero `unsafe`, zero heap allocation when unset).
macro_rules! ctime_valued_opt {
    ($name:literal, $env:literal, $default:literal) => {{
        static CACHE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        match option_env!($env) {
            Some(val) if !val.is_empty() => CACHE.get_or_init(|| format!("{}={}", $name, val)).as_str(),
            _ => concat!($name, "=", $default),
        }
    }};
}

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

// SQLITE_ENABLE_STMTVTAB (ext/misc/stmt.c, main.c:58): enabled by `stmtvtab` feature or testfixture.
static STMTVTAB_OPTION: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(cfg!(feature = "stmtvtab"));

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

/// `sqlite3CompileOptions()` (`ctime.c` / `mkctimec.tcl`): dynamically generates the
/// alphabetically sorted list of active compile-time options.
pub fn compile_options() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = Vec::with_capacity(80);

    // Valued compile-time options (`mkctimec.tcl` `value_options` + `COMPILER` + `THREADSAFE`).
    v.push(ctime_valued_opt!("ATOMIC_INTRINSICS", "SQLITE_ATOMIC_INTRINSICS", "1"));
    v.push(ctime_valued_opt!("COMPILER", "SQLITE_COMPILER", "gcc-15.2.0"));
    v.push("DEFAULT_AUTOVACUUM");
    v.push(ctime_valued_opt!("DEFAULT_CACHE_SIZE", "SQLITE_DEFAULT_CACHE_SIZE", "-2000"));
    v.push(ctime_valued_opt!("DEFAULT_FILE_FORMAT", "SQLITE_DEFAULT_FILE_FORMAT", "4"));
    v.push(ctime_valued_opt!("DEFAULT_JOURNAL_SIZE_LIMIT", "SQLITE_DEFAULT_JOURNAL_SIZE_LIMIT", "-1"));
    v.push(ctime_valued_opt!("DEFAULT_MMAP_SIZE", "SQLITE_DEFAULT_MMAP_SIZE", "0"));
    v.push(ctime_valued_opt!("DEFAULT_PAGE_SIZE", "SQLITE_DEFAULT_PAGE_SIZE", "4096"));
    v.push(ctime_valued_opt!("DEFAULT_PCACHE_INITSZ", "SQLITE_DEFAULT_PCACHE_INITSZ", "20"));
    v.push("DEFAULT_RECURSIVE_TRIGGERS");
    v.push(ctime_valued_opt!("DEFAULT_SECTOR_SIZE", "SQLITE_DEFAULT_SECTOR_SIZE", "4096"));
    v.push(ctime_valued_opt!("DEFAULT_SYNCHRONOUS", "SQLITE_DEFAULT_SYNCHRONOUS", "2"));
    v.push(ctime_valued_opt!("DEFAULT_WAL_AUTOCHECKPOINT", "SQLITE_DEFAULT_WAL_AUTOCHECKPOINT", "1000"));
    v.push(ctime_valued_opt!("DEFAULT_WAL_SYNCHRONOUS", "SQLITE_DEFAULT_WAL_SYNCHRONOUS", "2"));
    v.push(ctime_valued_opt!("DEFAULT_WORKER_THREADS", "SQLITE_DEFAULT_WORKER_THREADS", "0"));
    v.push("DIRECT_OVERFLOW_READ");
    v.push(ctime_valued_opt!("MALLOC_SOFT_LIMIT", "SQLITE_MALLOC_SOFT_LIMIT", "1024"));
    v.push(ctime_valued_opt!("MAX_ATTACHED", "SQLITE_MAX_ATTACHED", "10"));
    v.push(ctime_valued_opt!("MAX_COLUMN", "SQLITE_MAX_COLUMN", "2000"));
    v.push(ctime_valued_opt!("MAX_COMPOUND_SELECT", "SQLITE_MAX_COMPOUND_SELECT", "500"));
    v.push(ctime_valued_opt!("MAX_DEFAULT_PAGE_SIZE", "SQLITE_MAX_DEFAULT_PAGE_SIZE", "8192"));
    v.push(ctime_valued_opt!("MAX_EXPR_DEPTH", "SQLITE_MAX_EXPR_DEPTH", "1000"));
    v.push(ctime_valued_opt!("MAX_FUNCTION_ARG", "SQLITE_MAX_FUNCTION_ARG", "1000"));
    v.push(ctime_valued_opt!("MAX_LENGTH", "SQLITE_MAX_LENGTH", "1000000000"));
    v.push(ctime_valued_opt!("MAX_LIKE_PATTERN_LENGTH", "SQLITE_MAX_LIKE_PATTERN_LENGTH", "50000"));
    v.push(ctime_valued_opt!("MAX_MMAP_SIZE", "SQLITE_MAX_MMAP_SIZE", "0x1000000000"));
    v.push(ctime_valued_opt!("MAX_PAGE_COUNT", "SQLITE_MAX_PAGE_COUNT", "0xfffffffe"));
    v.push(ctime_valued_opt!("MAX_PAGE_SIZE", "SQLITE_MAX_PAGE_SIZE", "65536"));
    v.push(ctime_valued_opt!("MAX_RECURSION", "SQLITE_MAX_RECURSION", "1000"));
    v.push(ctime_valued_opt!("MAX_SCHEMA", "SQLITE_MAX_SCHEMA", "10000000"));
    v.push(ctime_valued_opt!("MAX_SQL_LENGTH", "SQLITE_MAX_SQL_LENGTH", "1000000000"));
    v.push(ctime_valued_opt!("MAX_TRIGGER_DEPTH", "SQLITE_MAX_TRIGGER_DEPTH", "1000"));
    v.push(ctime_valued_opt!("MAX_VARIABLE_NUMBER", "SQLITE_MAX_VARIABLE_NUMBER", "32766"));
    v.push(ctime_valued_opt!("MAX_VDBE_OP", "SQLITE_MAX_VDBE_OP", "250000000"));
    v.push(ctime_valued_opt!("MAX_WORKER_THREADS", "SQLITE_MAX_WORKER_THREADS", "8"));
    #[cfg(unix)]
    v.push("MUTEX_PTHREADS");
    #[cfg(windows)]
    v.push("MUTEX_W32");
    v.push("SYSTEM_MALLOC");
    v.push(ctime_valued_opt!("TEMP_STORE", "SQLITE_TEMP_STORE", "1"));
    v.push(ctime_valued_opt!("THREADSAFE", "SQLITE_THREADSAFE", "1"));

    // Runtime-toggled + feature-gated ENABLE_* / DEBUG options.
    let sess = SESSION_OPTIONS.load(std::sync::atomic::Ordering::Relaxed);
    let fts3 = FTS3_OPTIONS.load(std::sync::atomic::Ordering::Relaxed);
    let ext = EXT_OPTIONS.load(std::sync::atomic::Ordering::Relaxed);
    let build = BUILD_OPTIONS.load(std::sync::atomic::Ordering::Relaxed);

    for (name, bit) in FTS3_BITS {
        if fts3 & bit != 0 {
            v.push(name);
        }
    }
    for (name, bit) in EXT_BITS {
        if ext & bit != 0 {
            v.push(name);
        }
    }
    for (name, bit) in BUILD_BITS {
        if build & bit != 0 {
            v.push(name);
        }
    }
    for (name, bit) in SESSION_BITS {
        if sess & bit != 0 {
            v.push(name);
        }
    }
    if STMTVTAB_OPTION.load(std::sync::atomic::Ordering::Relaxed) {
        v.push("ENABLE_STMTVTAB");
    }
    if BYTECODE_VTAB_OPTION.load(std::sync::atomic::Ordering::Relaxed) {
        v.push("ENABLE_BYTECODE_VTAB");
    }
    if EXPLAIN_COMMENTS_OPTION.load(std::sync::atomic::Ordering::Relaxed) {
        v.push("ENABLE_EXPLAIN_COMMENTS");
    }
    if SNAPSHOT_OPTION.load(std::sync::atomic::Ordering::Relaxed) {
        v.push("ENABLE_SNAPSHOT");
    }
    if RBU_OPTION.load(std::sync::atomic::Ordering::Relaxed) {
        v.push("ENABLE_RBU");
    }

    // Opt-in Cargo feature flags (`SQLITE_ENABLE_*`).
    const FEATURE_OPTS: &[(&str, bool)] = &[
        ("ENABLE_8_3_NAMES=1", cfg!(feature = "8-3-names")),
        ("ENABLE_API_ARMOR", cfg!(feature = "api-armor")),
        ("ENABLE_ATOMIC_WRITE", cfg!(feature = "atomic-write")),
        ("ENABLE_BATCH_ATOMIC_WRITE", cfg!(feature = "batch-atomic-write")),
        ("ENABLE_COLUMN_METADATA", cfg!(feature = "column-metadata")),
        ("ENABLE_COLUMN_USED_MASK", cfg!(feature = "column-used-mask")),
        ("ENABLE_CORRUPT_PGNO", cfg!(feature = "corrupt-pgno")),
        ("ENABLE_COSTMULT", cfg!(feature = "costmult")),
        ("ENABLE_CURSOR_HINTS", cfg!(feature = "cursor-hints")),
        ("ENABLE_EXPENSIVE_ASSERT", cfg!(feature = "expensive-assert")),
        ("ENABLE_HIDDEN_COLUMNS", cfg!(feature = "hidden-columns")),
        ("ENABLE_IOTRACE", cfg!(feature = "iotrace")),
        ("ENABLE_MEMORY_MANAGEMENT", cfg!(feature = "memory-management")),
        ("ENABLE_MEMSTATVTAB", cfg!(feature = "memstatvtab")),
        ("ENABLE_MEMSYS3", cfg!(feature = "memsys3")),
        ("ENABLE_MEMSYS5", cfg!(feature = "memsys5")),
        ("ENABLE_MULTIPLEX", cfg!(feature = "multiplex")),
        ("ENABLE_NORMALIZE", cfg!(feature = "normalize")),
        ("ENABLE_NULL_TRIM", cfg!(feature = "null-trim")),
        ("ENABLE_OFFSET_SQL_FUNC", cfg!(feature = "offset-sql-func")),
        ("ENABLE_ORDERED_SET_AGGREGATES", cfg!(feature = "ordered-set-aggregates")),
        ("ENABLE_OVERSIZE_CELL_CHECK", cfg!(feature = "oversize-cell-check")),
        ("ENABLE_PERCENTILE", cfg!(feature = "percentile")),
        ("ENABLE_QPSG", cfg!(feature = "qpsg")),
        ("ENABLE_SANDBOX_FUNCTION", cfg!(feature = "sandbox-function")),
        ("ENABLE_SETLK_TIMEOUT", cfg!(feature = "setlk-timeout")),
        ("ENABLE_SORTER_MMAP", cfg!(feature = "sorter-mmap")),
        ("ENABLE_SORTER_REFERENCES", cfg!(feature = "sorter-references")),
        ("ENABLE_SQLLOG", cfg!(feature = "sqllog")),
        ("ENABLE_STAT4", cfg!(feature = "stat4")),
        ("ENABLE_TREETRACE", cfg!(feature = "treetrace")),
        ("ENABLE_TUNING", cfg!(feature = "tuning")),
        ("ENABLE_UNKNOWN_SQL_FUNCTION", cfg!(feature = "unknown-sql-function")),
        ("ENABLE_UNLOCK_NOTIFY", cfg!(feature = "unlock-notify")),
        ("ENABLE_UPDATE_DELETE_LIMIT", cfg!(feature = "update-delete-limit")),
        ("ENABLE_URI_00_ERROR", cfg!(feature = "uri-00-error")),
        ("ENABLE_VFSTRACE", cfg!(feature = "vfstrace")),
        ("ENABLE_WHERETRACE", cfg!(feature = "wheretrace")),
    ];
    for &(name, enabled) in FEATURE_OPTS {
        if enabled {
            v.push(name);
        }
    }

    // Default-ON standard features (`!SQLITE_OMIT_*`, docs/OZELLIKLER.md §3).
    // When turned off via `--no-default-features`, emit `OMIT_<NAME>` matching `mkctimec.tcl`.
    const OMIT_OPTS: &[(&str, bool)] = &[
        ("OMIT_ALTERTABLE", !cfg!(feature = "altertable")),
        ("OMIT_ANALYZE", !cfg!(feature = "analyze")),
        ("OMIT_ATTACH", !cfg!(feature = "attach")),
        ("OMIT_AUTHORIZATION", !cfg!(feature = "authorization")),
        ("OMIT_AUTOINCREMENT", !cfg!(feature = "autoincrement")),
        ("OMIT_AUTOMATIC_INDEX", !cfg!(feature = "automatic-index")),
        ("OMIT_AUTORESET", !cfg!(feature = "autoreset")),
        ("OMIT_AUTOVACUUM", !cfg!(feature = "autovacuum")),
        ("OMIT_BETWEEN_OPTIMIZATION", !cfg!(feature = "between-optimization")),
        ("OMIT_BLOB_LITERAL", !cfg!(feature = "blob-literal")),
        ("OMIT_CASE_SENSITIVE_LIKE_PRAGMA", !cfg!(feature = "case-sensitive-like-pragma")),
        ("OMIT_CAST", !cfg!(feature = "cast")),
        ("OMIT_CHECK", !cfg!(feature = "check")),
        ("OMIT_COMPILEOPTION_DIAGS", !cfg!(feature = "compileoption-diags")),
        ("OMIT_COMPLETE", !cfg!(feature = "complete")),
        ("OMIT_COMPOUND_SELECT", !cfg!(feature = "compound-select")),
        ("OMIT_CTE", !cfg!(feature = "cte")),
        // mkctimec.tcl:375: `SQLITE_OMIT_DATETIME_FUNCS || SQLITE_OMIT_FLOATING_POINT`
        (
            "OMIT_DATETIME_FUNCS",
            !cfg!(feature = "datetime-funcs") || !cfg!(feature = "floating-point"),
        ),
        ("OMIT_DECLTYPE", !cfg!(feature = "decltype")),
        ("OMIT_DEPRECATED", !cfg!(feature = "deprecated")),
        ("OMIT_DESERIALIZE", !cfg!(feature = "deserialize")),
        ("OMIT_DISKIO", !cfg!(feature = "diskio")),
        ("OMIT_EXPLAIN", !cfg!(feature = "explain")),
        ("OMIT_FLAG_PRAGMAS", !cfg!(feature = "flag-pragmas")),
        ("OMIT_FLOATING_POINT", !cfg!(feature = "floating-point")),
        ("OMIT_FOREIGN_KEY", !cfg!(feature = "foreign-key")),
        ("OMIT_GENERATED_COLUMNS", !cfg!(feature = "generated-columns")),
        ("OMIT_GET_TABLE", !cfg!(feature = "get-table")),
        ("OMIT_HEX_INTEGER", !cfg!(feature = "hex-integer")),
        ("OMIT_INCRBLOB", !cfg!(feature = "incrblob")),
        ("OMIT_INTEGRITY_CHECK", !cfg!(feature = "integrity-check")),
        ("OMIT_INTROSPECTION_PRAGMAS", !cfg!(feature = "introspection-pragmas")),
        ("OMIT_JSON", !cfg!(feature = "json")),
        ("OMIT_LIKE_OPTIMIZATION", !cfg!(feature = "like-optimization")),
        ("OMIT_LOAD_EXTENSION", !cfg!(feature = "load-extension")),
        ("OMIT_LOCALTIME", !cfg!(feature = "localtime")),
        ("OMIT_MEMORYDB", !cfg!(feature = "memorydb")),
        ("OMIT_OR_OPTIMIZATION", !cfg!(feature = "or-optimization")),
        ("OMIT_PAGER_PRAGMAS", !cfg!(feature = "pager-pragmas")),
        ("OMIT_PRAGMA", !cfg!(feature = "pragma")),
        ("OMIT_PROGRESS_CALLBACK", !cfg!(feature = "progress-callback")),
        ("OMIT_QUICKBALANCE", !cfg!(feature = "quickbalance")),
        ("OMIT_RANDOMNESS", !cfg!(feature = "randomness")),
        ("OMIT_REINDEX", !cfg!(feature = "reindex")),
        ("OMIT_SCHEMA_PRAGMAS", !cfg!(feature = "schema-pragmas")),
        ("OMIT_SCHEMA_VERSION_PRAGMAS", !cfg!(feature = "schema-version-pragmas")),
        ("OMIT_SHARED_CACHE", !cfg!(feature = "shared-cache")),
        ("OMIT_SUBQUERY", !cfg!(feature = "subquery")),
        ("OMIT_TCL_VARIABLE", !cfg!(feature = "tcl-variable")),
        ("OMIT_TEMPDB", !cfg!(feature = "tempdb")),
        // mkctimec.tcl:99 (`boolean_defnnz_options`): `SQLITE_OMIT_TRACE` has default 1, so
        // `-DSQLITE_OMIT_TRACE` (=1) is NOT emitted in C's `sqlite3azCompileOpt`.
        ("OMIT_TRIGGER", !cfg!(feature = "trigger")),
        ("OMIT_TRUNCATE_OPTIMIZATION", !cfg!(feature = "truncate-optimization")),
        ("OMIT_UPSERT", !cfg!(feature = "upsert")),
        ("OMIT_UTF16", !cfg!(feature = "utf16")),
        ("OMIT_VACUUM", !cfg!(feature = "vacuum")),
        ("OMIT_VIEW", !cfg!(feature = "view")),
        ("OMIT_VIRTUALTABLE", !cfg!(feature = "virtual-table")),
        ("OMIT_WAL", !cfg!(feature = "wal")),
        ("OMIT_WINDOWFUNC", !cfg!(feature = "window-func")),
        ("OMIT_XFER_OPT", !cfg!(feature = "xfer-opt")),
    ];
    for &(name, omitted) in OMIT_OPTS {
        if omitted {
            v.push(name);
        }
    }

    if TESTFIXTURE_OPTIONS.load(std::sync::atomic::Ordering::Relaxed) {
        v.extend_from_slice(TESTFIXTURE_EXTRA_OPTIONS);
    }

    // `mkctimec.tcl`: `lsort [array names options]`
    v.sort_unstable();
    v.dedup();
    v
}

/// main.c:5264: NULL outside the compiled option array.
pub fn sqlite_compileoption_get(index: i32) -> Option<&'static str> {
    usize::try_from(index)
        .ok()
        .and_then(|i| compile_options().get(i).copied())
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

/// `SQLITE_FCNTL_LOCK_TIMEOUT` (`sqlite.h.in:1276`).
pub const SQLITE_FCNTL_LOCK_TIMEOUT: i32 = 34;

/// `SQLITE_FCNTL_BLOCK_ON_CONNECT` (`sqlite.h.in:1286`).
pub const SQLITE_FCNTL_BLOCK_ON_CONNECT: i32 = 44;

/// `SQLITE_SETLK_BLOCK_ON_CONNECT` (`sqlite.h.in:3159`).
pub const SQLITE_SETLK_BLOCK_ON_CONNECT: i32 = 0x01;

/// Compile-time gates for all 61 default-ON `SQLITE_OMIT_*` features (`docs/OZELLIKLER.md` §3).
/// Each function returns `true` when the feature is compiled in (`!SQLITE_OMIT_*`).
pub mod omit {
    pub const fn has_virtual_table() -> bool { cfg!(feature = "virtual-table") }
    pub const fn has_window_func() -> bool { cfg!(feature = "window-func") }
    pub const fn has_wal() -> bool { cfg!(feature = "wal") }
    pub const fn has_utf16() -> bool { cfg!(feature = "utf16") }
    pub const fn has_authorization() -> bool { cfg!(feature = "authorization") }
    pub const fn has_subquery() -> bool { cfg!(feature = "subquery") }
    pub const fn has_autovacuum() -> bool { cfg!(feature = "autovacuum") }
    pub const fn has_shared_cache() -> bool { cfg!(feature = "shared-cache") }
    pub const fn has_trigger() -> bool { cfg!(feature = "trigger") }
    pub const fn has_view() -> bool { cfg!(feature = "view") }
    pub const fn has_deprecated() -> bool { cfg!(feature = "deprecated") }
    pub const fn has_floating_point() -> bool { cfg!(feature = "floating-point") }
    pub const fn has_generated_columns() -> bool { cfg!(feature = "generated-columns") }
    pub const fn has_load_extension() -> bool { cfg!(feature = "load-extension") }
    pub const fn has_trace() -> bool { cfg!(feature = "trace") }
    pub const fn has_explain() -> bool { cfg!(feature = "explain") }
    pub const fn has_incrblob() -> bool { cfg!(feature = "incrblob") }
    pub const fn has_foreign_key() -> bool { cfg!(feature = "foreign-key") }
    pub const fn has_cte() -> bool { cfg!(feature = "cte") }
    pub const fn has_progress_callback() -> bool { cfg!(feature = "progress-callback") }
    pub const fn has_pager_pragmas() -> bool { cfg!(feature = "pager-pragmas") }
    pub const fn has_diskio() -> bool { cfg!(feature = "diskio") }
    pub const fn has_deserialize() -> bool { cfg!(feature = "deserialize") }
    pub const fn has_autoincrement() -> bool { cfg!(feature = "autoincrement") }
    pub const fn has_cast() -> bool { cfg!(feature = "cast") }
    pub const fn has_altertable() -> bool { cfg!(feature = "altertable") }
    pub const fn has_upsert() -> bool { cfg!(feature = "upsert") }
    pub const fn has_decltype() -> bool { cfg!(feature = "decltype") }
    pub const fn has_compileoption_diags() -> bool { cfg!(feature = "compileoption-diags") }
    pub const fn has_integrity_check() -> bool { cfg!(feature = "integrity-check") }
    pub const fn has_datetime_funcs() -> bool {
        cfg!(feature = "datetime-funcs") && cfg!(feature = "floating-point")
    }
    pub const fn has_blob_literal() -> bool { cfg!(feature = "blob-literal") }
    pub const fn has_localtime() -> bool { cfg!(feature = "localtime") }
    pub const fn has_json() -> bool { cfg!(feature = "json") }
    pub const fn has_complete() -> bool { cfg!(feature = "complete") }
    pub const fn has_check() -> bool { cfg!(feature = "check") }
    pub const fn has_automatic_index() -> bool { cfg!(feature = "automatic-index") }
    pub const fn has_analyze() -> bool { cfg!(feature = "analyze") }
    pub const fn has_vacuum() -> bool { cfg!(feature = "vacuum") }
    pub const fn has_get_table() -> bool { cfg!(feature = "get-table") }
    pub const fn has_compound_select() -> bool { cfg!(feature = "compound-select") }
    pub const fn has_attach() -> bool { cfg!(feature = "attach") }
    pub const fn has_or_optimization() -> bool { cfg!(feature = "or-optimization") }
    pub const fn has_memorydb() -> bool { cfg!(feature = "memorydb") }
    pub const fn has_like_optimization() -> bool { cfg!(feature = "like-optimization") }
    pub const fn has_hex_integer() -> bool { cfg!(feature = "hex-integer") }
    pub const fn has_xfer_opt() -> bool { cfg!(feature = "xfer-opt") }
    pub const fn has_tempdb() -> bool { cfg!(feature = "tempdb") }
    pub const fn has_reindex() -> bool { cfg!(feature = "reindex") }
    pub const fn has_randomness() -> bool { cfg!(feature = "randomness") }
    pub const fn has_pragma() -> bool { cfg!(feature = "pragma") }
    pub const fn has_truncate_optimization() -> bool { cfg!(feature = "truncate-optimization") }
    pub const fn has_tcl_variable() -> bool { cfg!(feature = "tcl-variable") }
    pub const fn has_schema_version_pragmas() -> bool { cfg!(feature = "schema-version-pragmas") }
    pub const fn has_schema_pragmas() -> bool { cfg!(feature = "schema-pragmas") }
    pub const fn has_quickbalance() -> bool { cfg!(feature = "quickbalance") }
    pub const fn has_flag_pragmas() -> bool { cfg!(feature = "flag-pragmas") }
    pub const fn has_between_optimization() -> bool { cfg!(feature = "between-optimization") }
    pub const fn has_autoreset() -> bool { cfg!(feature = "autoreset") }
    pub const fn has_introspection_pragmas() -> bool { cfg!(feature = "introspection-pragmas") }
    pub const fn has_case_sensitive_like_pragma() -> bool {
        cfg!(feature = "case-sensitive-like-pragma")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compile_options_sorted_unique_and_lookup_rules() {
        let opts = compile_options();
        assert!(!opts.is_empty());
        for w in opts.windows(2) {
            assert!(w[0] < w[1], "compile_options not strictly sorted: {:?}", w);
        }
        assert_eq!(sqlite_compileoption_get(-1), None);
        assert_eq!(sqlite_compileoption_get(opts.len() as i32), None);
        assert_eq!(sqlite_compileoption_get(0), Some(opts[0]));
        assert!(sqlite_compileoption_used(b"THREADSAFE"));
        assert!(sqlite_compileoption_used(b"SQLITE_THREADSAFE=1"));
        assert!(sqlite_compileoption_used(b"sqlite_max_attached"));
        assert!(!sqlite_compileoption_used(b"THREADSAFE$"));
        assert!(!sqlite_compileoption_used(b"NONEXISTENT_OPTION"));
    }
}
