//! Which entries of the generated function tables (`builtin_funcs.rs`, dumped from a reference
//! build that has every option) exist in this build. C registers these functions only when the
//! option is compiled in: the math functions of func.c under `SQLITE_ENABLE_MATH_FUNCTIONS`, the
//! per-connection functions of FTS5 and R-Tree from their init functions
//! (`sqlite3BuiltinExtensions`, main.c:50).

/// func.c:3587, `SQLITE_ENABLE_MATH_FUNCTIONS`: the `MFUNCTION()` entries and the `ln`/`log`
/// family.
const MATH_FUNCTIONS: [&str; 29] = [
    "ceil", "ceiling", "floor", "trunc", "ln", "log", "log10", "log2", "exp", "pow", "power", "mod",
    "acos", "asin", "atan", "atan2", "cos", "sin", "tan", "cosh", "sinh", "tanh", "acosh", "asinh",
    "atanh", "sqrt", "radians", "degrees", "pi",
];

/// Whether the function of `BUILTIN_FUNCS` called `name` is in this build.
pub fn builtin_func_enabled(name: &str) -> bool {
    // func.c:3521 `#ifdef SQLITE_DEBUG`: fpdecode() (the other DEBUG-only functions, parseuri,
    // oom, sqlite_filestat, sqlite_walstat, datedebug and json_parse, are not ported and are not in the table)
    if name.eq_ignore_ascii_case("fpdecode") {
        return sqliters_types::debug_enabled();
    }
    // func.c:3630 `#ifdef SQLITE_ENABLE_UNKNOWN_SQL_FUNCTION`: unknown(...)
    if name.eq_ignore_ascii_case("unknown") {
        return sqliters_types::unknown_sql_function_enabled();
    }
    // func.c:3525 `#ifdef SQLITE_ENABLE_OFFSET_SQL_FUNC`: sqlite_offset(X)
    if name.eq_ignore_ascii_case("sqlite_offset") {
        return sqliters_types::offset_sql_func_enabled();
    }
    // func.c:3528-3530 (`SQLITE_ENABLE_FILESTAT` / `SQLITE_ENABLE_WALSTAT`)
    if name.eq_ignore_ascii_case("sqlite_filestat") {
        return sqliters_types::filestat_enabled();
    }
    if name.eq_ignore_ascii_case("sqlite_walstat") {
        return sqliters_types::walstat_enabled();
    }
    sqliters_types::math_functions_enabled() || !MATH_FUNCTIONS.iter().any(|m| m.eq_ignore_ascii_case(name))
}

/// Whether the function of `CONNECTION_FUNCS` called `name` is registered on every connection of
/// this build. `match` (func.c:2422) is always; `snippet` is also an FTS3 overload.
pub fn connection_func_enabled(name: &str) -> bool {
    const FTS5_ONLY: [&str; 7] = [
        "fts5_locale", "fts5_source_id", "fts5_insttoken", "fts5", "fts5_get_locale", "highlight", "bm25",
    ];
    const RTREE: [&str; 3] = ["rtreecheck", "rtreenode", "rtreedepth"];
    let is = |list: &[&str]| list.iter().any(|f| f.eq_ignore_ascii_case(name));
    if name.len() > 8 && name[..8].eq_ignore_ascii_case("geopoly_") {
        // sqlite3_geopoly_init() (SQLITE_ENABLE_GEOPOLY) runs inside sqlite3RtreeInit
        sqliters_types::geopoly_enabled()
    } else if is(&FTS5_ONLY) {
        sqliters_types::fts5_enabled()
    } else if name.eq_ignore_ascii_case("snippet") {
        sqliters_types::fts5_enabled() || sqliters_types::fts3_enabled()
    } else if is(&RTREE) {
        sqliters_types::rtree_enabled()
    } else {
        true
    }
}

/// `BUILTIN_FUNCS` without the entries this build does not have.
pub fn enabled_builtin_funcs() -> impl Iterator<Item = &'static crate::builtin_funcs::BuiltinFunc> {
    crate::builtin_funcs::BUILTIN_FUNCS.iter().filter(|f| builtin_func_enabled(f.0))
}

/// `CONNECTION_FUNCS` without the entries this build does not register.
pub fn enabled_connection_funcs() -> impl Iterator<Item = &'static crate::builtin_funcs::BuiltinFunc> {
    crate::builtin_funcs::CONNECTION_FUNCS.iter().filter(|f| connection_func_enabled(f.0))
}
