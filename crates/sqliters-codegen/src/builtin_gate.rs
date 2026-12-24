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

/// json.c (`!SQLITE_OMIT_JSON`): built-in JSON scalar and aggregate functions.
const JSON_FUNCTIONS: [&str; 29] = [
    "json",
    "jsonb",
    "json_array",
    "jsonb_array",
    "json_array_length",
    "json_error_position",
    "json_extract",
    "jsonb_extract",
    "json_insert",
    "jsonb_insert",
    "json_object",
    "jsonb_object",
    "json_patch",
    "jsonb_patch",
    "json_pretty",
    "json_remove",
    "jsonb_remove",
    "json_replace",
    "jsonb_replace",
    "json_set",
    "jsonb_set",
    "json_type",
    "json_valid",
    "json_quote",
    "json_group_array",
    "jsonb_group_array",
    "json_group_object",
    "jsonb_group_object",
    "->>",
];

/// date.c (`!SQLITE_OMIT_DATETIME_FUNCS && !SQLITE_OMIT_FLOATING_POINT`).
const DATETIME_FUNCTIONS: [&str; 7] = [
    "date",
    "time",
    "datetime",
    "julianday",
    "unixepoch",
    "strftime",
    "timediff",
];

/// window.c (`!SQLITE_OMIT_WINDOWFUNC`): built-in window-only functions.
const WINDOW_FUNCTIONS: [&str; 11] = [
    "row_number",
    "rank",
    "dense_rank",
    "percent_rank",
    "cume_dist",
    "ntile",
    "lag",
    "lead",
    "first_value",
    "last_value",
    "nth_value",
];

/// Whether the function of `BUILTIN_FUNCS` called `name` is in this build.
pub fn builtin_func_enabled(name: &str) -> bool {
    use sqliters_types::omit;
    // func.c:3521 `#ifdef SQLITE_DEBUG`: fpdecode()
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
    // SQLITE_OMIT_JSON (json.c)
    if !omit::has_json()
        && (name == "->" || JSON_FUNCTIONS.iter().any(|f| f.eq_ignore_ascii_case(name)))
    {
        return false;
    }
    // SQLITE_OMIT_DATETIME_FUNCS / SQLITE_OMIT_FLOATING_POINT (date.c)
    if !omit::has_datetime_funcs() && DATETIME_FUNCTIONS.iter().any(|f| f.eq_ignore_ascii_case(name))
    {
        return false;
    }
    // SQLITE_OMIT_FLOATING_POINT (func.c)
    if !omit::has_floating_point() && name.eq_ignore_ascii_case("round") {
        return false;
    }
    // SQLITE_OMIT_WINDOWFUNC (window.c)
    if !omit::has_window_func() && WINDOW_FUNCTIONS.iter().any(|f| f.eq_ignore_ascii_case(name)) {
        return false;
    }
    // SQLITE_OMIT_COMPILEOPTION_DIAGS (func.c)
    if !omit::has_compileoption_diags()
        && (name.eq_ignore_ascii_case("sqlite_compileoption_get")
            || name.eq_ignore_ascii_case("sqlite_compileoption_used"))
    {
        return false;
    }
    // SQLITE_OMIT_LOAD_EXTENSION (loadext.c)
    if !omit::has_load_extension() && name.eq_ignore_ascii_case("load_extension") {
        return false;
    }
    // SQLITE_OMIT_RANDOMNESS (func.c)
    if !omit::has_randomness()
        && (name.eq_ignore_ascii_case("random") || name.eq_ignore_ascii_case("randomblob"))
    {
        return false;
    }
    sqliters_types::math_functions_enabled()
        || !MATH_FUNCTIONS.iter().any(|m| m.eq_ignore_ascii_case(name))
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
